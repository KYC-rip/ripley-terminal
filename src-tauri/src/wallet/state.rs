use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tauri::AppHandle;
use tokio::sync::RwLock;

use zeroize::Zeroizing;

use monero_address::{MoneroAddress, Network};
use monero_oxide::ed25519::{CompressedPoint, Point, Scalar};
use monero_wallet::{Scanner, ViewPair, WalletOutput};

use curve25519_dalek::constants::ED25519_BASEPOINT_POINT;

use super::keys;
use super::offline;
use super::storage::{self, AccountLabel, WalletFileData};
use super::types::*;

/// A scanned output we own, tagged with the block height it was received at
/// (monero-wallet's WalletOutput doesn't carry block height).
#[derive(Clone)]
pub struct OwnedOutput {
    pub output: WalletOutput,
    pub height: u64,
    /// Real block header timestamp (Unix seconds); 0 if unknown (pre-timestamp cache).
    pub timestamp: u64,
}

/// Stable per-output identifier: "hextxid:index_in_transaction". Unique because
/// (txid, output index) is unique on-chain. Used for JSON cache serialization and
/// as the synthetic key image surfaced to the UI (a real key image needs output
/// private-key derivation, which monero-oxide doesn't expose).
pub fn output_id(o: &WalletOutput) -> String {
    format!(
        "{}:{}",
        hex::encode(o.transaction()),
        o.index_in_transaction()
    )
}

/// Fixed-size, zero-allocation output key `(tx_hash, index_in_transaction)` for hot-path
/// `spent` / `frozen` membership checks in `balances()` / `compute_balance()`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct OutputKey(pub [u8; 32], pub u64);

impl OutputKey {
    #[inline]
    pub(crate) fn from_output(o: &WalletOutput) -> Self {
        Self(o.transaction(), o.index_in_transaction() as u64)
    }

    pub(crate) fn parse(id: &str) -> Option<Self> {
        let (hex_tx, idx_str) = id.split_once(':')?;
        if hex_tx.len() != 64 {
            return None;
        }
        let mut tx = [0u8; 32];
        hex::decode_to_slice(hex_tx, &mut tx).ok()?;
        let idx = idx_str.parse::<u64>().ok()?;
        Some(Self(tx, idx))
    }

    pub(crate) fn to_id_string(self) -> String {
        format!("{}:{}", hex::encode(self.0), self.1)
    }
}

/// Set of output identifiers indexed by fixed-size `OutputKey` so hot-path checks
/// (`contains_output`) perform zero heap allocations and zero hex encoding, while
/// preserving 100% serialized JSON compatibility (including non-canonical test IDs).
#[derive(Default, Clone, Debug)]
struct OutputIdSet {
    keys: HashSet<OutputKey>,
    fallback_raw: HashSet<String>,
}

impl OutputIdSet {
    fn new() -> Self {
        Self::default()
    }

    #[inline]
    fn contains_output(&self, o: &WalletOutput) -> bool {
        self.keys.contains(&OutputKey::from_output(o))
    }

    fn contains(&self, id: &str) -> bool {
        if let Some(k) = OutputKey::parse(id) {
            self.keys.contains(&k)
        } else {
            self.fallback_raw.contains(id)
        }
    }

    fn insert(&mut self, id: String) -> bool {
        if let Some(k) = OutputKey::parse(&id) {
            self.keys.insert(k)
        } else {
            self.fallback_raw.insert(id)
        }
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.fallback_raw.clear();
    }

    fn len(&self) -> usize {
        self.keys.len() + self.fallback_raw.len()
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.fallback_raw.is_empty()
    }

    fn to_vec(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.len());
        out.extend(self.keys.iter().copied().map(OutputKey::to_id_string));
        out.extend(self.fallback_raw.iter().cloned());
        out
    }
}

impl FromIterator<String> for OutputIdSet {
    fn from_iter<I: IntoIterator<Item = String>>(iter: I) -> Self {
        let mut set = Self::new();
        for id in iter {
            set.insert(id);
        }
        set
    }
}

/// wallet2's defaults (Monero GUI/CLI, Feather, Cake, Monerujo): watch this many
/// accounts beyond the highest used one, and this many subaddresses beyond the highest
/// used index of each. A restored seed whose funds sit in account 1 or at subaddress
/// #120 was invisible when Ripley watched account 0, indices 1–50 only.
pub(crate) const ACCOUNT_LOOKAHEAD: u32 = 50;
pub(crate) const SUBADDRESS_LOOKAHEAD: u32 = 200;
/// The window grows in steps: the highest used index is rounded UP to a multiple of
/// this before adding the lookahead (so it always reaches ≥ 200 past the highest used,
/// as wallet2 does). Every widening makes the scan loop revisit earlier blocks of its
/// batch, so growing once per 50 new indices instead of once per index keeps a wallet
/// that pays to ever-new subaddresses from rescanning its batch after each output.
pub(crate) const WINDOW_STEP: u32 = 50;

/// What one `add_outputs` call changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AddedOutputs {
    /// Outputs not seen before (re-scans of a block add none).
    pub count: u64,
    pub amount: u64,
    /// The watched window grew — the caller must re-scan its current batch.
    pub grew: bool,
}

/// Every (account, index) the scanner should watch, given `next` = per-account next
/// minor index to hand out (so `next - 1` is the highest in use). Account 0's index 0
/// is the primary address, scanned without registration.
pub(crate) fn lookahead_indices(next: &HashMap<u32, u32>) -> Vec<(u32, u32)> {
    let max_account = next.keys().copied().max().unwrap_or(0);
    let mut out = Vec::new();
    for account in 0..=max_account.saturating_add(ACCOUNT_LOOKAHEAD) {
        let highest_used = next.get(&account).copied().unwrap_or(1).saturating_sub(1);
        let stepped = highest_used.div_ceil(WINDOW_STEP).saturating_mul(WINDOW_STEP);
        let start = if account == 0 { 1 } else { 0 };
        for index in start..=stepped.saturating_add(SUBADDRESS_LOOKAHEAD) {
            out.push((account, index));
        }
    }
    out
}

/// The indices `lookahead_indices(after)` watches that `lookahead_indices(before)` did not.
pub(crate) fn window_growth(before: &HashMap<u32, u32>, after: &HashMap<u32, u32>) -> Vec<(u32, u32)> {
    if before == after {
        return Vec::new();
    }
    let old: HashSet<(u32, u32)> = lookahead_indices(before).into_iter().collect();
    lookahead_indices(after).into_iter().filter(|i| !old.contains(i)).collect()
}

/// Raise `next[major]` past `minor`. Returns true if the map changed — a higher index,
/// or an account seen for the first time (which can move the account window).
pub(crate) fn bump_next(next: &mut HashMap<u32, u32>, major: u32, minor: u32) -> bool {
    let wanted = minor.saturating_add(1).max(1);
    match next.get_mut(&major) {
        Some(e) if wanted > *e => {
            *e = wanted;
            true
        }
        Some(_) => false,
        None => {
            next.insert(major, wanted);
            true
        }
    }
}

/// An output was seen at (major, minor): raise that account's high-water mark and, if
/// the account itself is new to this wallet, list it ("Account #N") so its balance
/// shows per account. In memory only — rebuilt from cached outputs at every unlock;
/// persisted the usual way if the user renames it.
fn note_used_index(inner: &mut WalletInner, major: u32, minor: u32) {
    bump_next(&mut inner.subaddress_next, major, minor);
    if inner.accounts.iter().any(|a| a.index == major) {
        return;
    }
    let base_address = match (inner.view_pair.as_ref(), monero_address::SubaddressIndex::new(major, 0)) {
        (Some(vp), Some(idx)) if major > 0 => vp.subaddress(inner.network, idx).to_string(),
        (Some(vp), _) => vp.legacy_address(inner.network).to_string(),
        _ => String::new(),
    };
    inner.accounts.push(MoneroAccount {
        index: major,
        label: format!("Account #{major}"),
        balance: "0".to_string(),
        unlocked_balance: "0".to_string(),
        base_address,
    });
    inner.accounts.sort_by_key(|a| a.index);
}

fn register_indices(scanner: &mut Scanner, indices: &[(u32, u32)]) {
    for &(account, index) in indices {
        if let Some(idx) = monero_address::SubaddressIndex::new(account, index) {
            scanner.register_subaddress(idx);
        }
    }
}

/// Where an unlocked wallet resumes. The output cache is authoritative whenever it
/// has a height: it is saved after every scanned batch, at lock, and at a rescan —
/// so it is the latest word, including a rescan to a LOWER height. The wallet file's
/// height (written only at create and lock) is the fallback when there is no cache.
/// A failed per-batch save leaves the cache behind — that only rescans more. A
/// failed save AT a rescan to a lower height leaves the old, higher height in
/// place, so the rescan would not survive a restart: `reset_scan` reports that and
/// the rescan command warns. A cache height of 0 means "no cache"; u64::MAX is the
/// new-wallet sentinel and never comes from a cache.
fn resume_height(file_height: u64, cache_height: u64) -> u64 {
    if cache_height == 0 || cache_height == u64::MAX {
        file_height
    } else {
        cache_height
    }
}

/// Where a spend-capable wallet resumes: the spend marker when it lags the scan
/// (catch-up), else the scan height. A legacy cache (None) or a sentinel/0 height means
/// unknown → no catch-up.
fn resume_with_spends(scan: u64, spends_checked: Option<u64>) -> u64 {
    match spends_checked {
        Some(c) if scan != 0 && scan != u64::MAX && c >= RINGCT_FORK_HEIGHT && c < scan => c,
        _ => scan,
    }
}

/// The scan's RingCT floor (scanner::RINGCT_FORK_HEIGHT): no catch-up below it.
const RINGCT_FORK_HEIGHT: u64 = 1_220_516;

/// Advance the spend marker over a batch [from, to] scanned with the spend key —
/// contiguously only: a batch past a gap (or from a stale scanner) leaves it.
fn advance_spends_checked(cur: Option<u64>, from: u64, to: u64) -> Option<u64> {
    match cur {
        Some(c) if c >= from => Some(c.max(to.saturating_add(1))),
        other => other,
    }
}

/// Apply a scanner's progress only if `generation` is still the current scanner.
/// The caller holds the inner write lock, and `reset_scan` bumps the generation
/// under that same lock, so a superseded scanner can never overwrite a rescan.
fn apply_sync_status_if_current(
    current: &AtomicU64,
    generation: u64,
    inner: &mut WalletInner,
    height: u64,
    daemon_height: u64,
) -> bool {
    if current.load(Ordering::SeqCst) != generation {
        return false;
    }
    apply_sync_status(inner, height, daemon_height);
    true
}

fn apply_sync_status(inner: &mut WalletInner, height: u64, daemon_height: u64) {
    inner.scan_height = height;
    inner.sync_status.height = height;
    inner.sync_status.daemon_height = daemon_height;
    if daemon_height > 0 {
        inner.sync_status.sync_percent = (height as f64 / daemon_height as f64) * 100.0;
        inner.sync_status.status = if daemon_height.saturating_sub(height) <= 5 {
            "SYNCED".to_string()
        } else {
            "SYNCING".to_string()
        };
    }
}

/// Max length (chars) for an account / subaddress label — bounds wallet-file bloat.
const MAX_LABEL_CHARS: usize = 64;

/// Persist the current in-memory accounts + subaddress labels to the encrypted wallet
/// file, preserving seed / scan_height. Returns Err on failure so callers of IRREVERSIBLE
/// create operations can roll back their in-memory mutation rather than let disk fall out
/// of sync (a desync would leave funds sent to a not-yet-persisted subaddress undetected
/// after restart). Load → update → save so unrelated fields stay untouched.
fn persist_meta(inner: &WalletInner) -> Result<(), String> {
    let (id, pw) = match (inner.active_identity.clone(), inner.password.clone()) {
        (Some(id), Some(pw)) => (id, pw),
        _ => return Err("wallet is locked (no retained password)".to_string()),
    };
    let mut wd = storage::load_wallet(&inner.data_dir, &id, &pw)
        .map_err(|e| format!("load wallet: {}", e))?;
    wd.accounts = inner
        .accounts
        .iter()
        .map(|a| storage::AccountLabel {
            index: a.index,
            label: a.label.clone(),
        })
        .collect();
    wd.subaddress_labels = inner
        .subaddress_labels
        .iter()
        .map(|(a, i, l)| storage::SubaddressLabel {
            account: *a,
            index: *i,
            label: l.clone(),
        })
        .collect();
    storage::save_wallet(&inner.data_dir, &id, &wd, &pw).map_err(|e| format!("save wallet: {}", e))
}

/// Every address this wallet controls, as strings: the legacy main address plus every
/// registered subaddress across ALL accounts (minor 0 for account>0 is that account's
/// base address). Used to recognize sends/sweeps that return funds to ourselves. Empty
/// while locked (no view pair).
fn own_address_strings(inner: &WalletInner) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    if let Some(vp) = inner.view_pair.as_ref() {
        let net = inner.network;
        set.insert(vp.legacy_address(net).to_string());
        for (&account, &next) in &inner.subaddress_next {
            // Account 0's minor 0 IS the legacy address (added above); account>0's minor
            // 0 is its base subaddress, so start there.
            let start = if account == 0 { 1 } else { 0 };
            for i in start..next {
                if let Some(idx) = monero_address::SubaddressIndex::new(account, i) {
                    set.insert(vp.subaddress(net, idx).to_string());
                }
            }
        }
    }
    set
}

/// Compute the key image (linking tag) for an owned output:
///   KI = (spend_key + key_offset) · Hp(P)
/// where P is the output's one-time public key and Hp is Monero's key-image
/// generator. Mirrors monero-wallet's own signing derivation. Requires the
/// private spend key, so it's only computable for an unlocked (active) wallet —
/// view-only/background wallets can't detect spends. Returns the compressed
/// 32-byte key image. A wrong result simply never matches a chain input (the
/// output stays counted), so this can't hide spendable funds.
pub fn output_key_image(spend_key: &Scalar, o: &WalletOutput) -> [u8; 32] {
    let spend_dalek: curve25519_dalek::Scalar = (*spend_key).into();
    let offset_dalek: curve25519_dalek::Scalar = o.key_offset().into();
    let input_key = spend_dalek + offset_dalek;
    let hp: curve25519_dalek::EdwardsPoint =
        Point::biased_hash(o.key().compress().to_bytes()).into();
    Point::from(input_key * hp).compress().to_bytes()
}

/// Sanity check for spend-key correctness: returns true iff (spend_key + key_offset)·G
/// equals the output's one-time public key. If this is false, the private spend key
/// (or its conversion) is wrong, so the computed key image can't match the chain.
pub fn output_key_image_sane(spend_key: &Scalar, o: &WalletOutput) -> bool {
    let spend_dalek: curve25519_dalek::Scalar = (*spend_key).into();
    let offset_dalek: curve25519_dalek::Scalar = o.key_offset().into();
    let x = spend_dalek + offset_dalek;
    let xg = Point::from(&x * ED25519_BASEPOINT_POINT);
    xg.compress().to_bytes() == o.key().compress().to_bytes()
}

/// Stable key linking a prepared tx to its relay step. The tx metadata bytes are
/// identical at prepare (serialized) and relay (passed back), so their keccak256
/// is a reliable join key for the staged spend.
pub fn tx_meta_key(meta: &[u8]) -> String {
    use tiny_keccak::{Hasher, Keccak};
    let mut k = Keccak::v256();
    let mut out = [0u8; 32];
    k.update(meta);
    k.finalize(&mut out);
    hex::encode(out)
}

/// Fence-state primitives, free of `WalletState`/`AppHandle` so the lock→unlock
/// state machine is unit-testable on the host (finding #843).
///
/// `bump_and_fence`: background lock — bump the generation so the scan loop exits
/// at its next checkpoint, and record that the loop is fenced.
/// `note_scanner_started`: a new scan is (re)starting — bump the generation and
/// clear the fence, because EVERY caller (BlockScanner::start, the rescan paths)
/// spawns the replacement loop immediately after.
fn bump_and_fence(generation: &AtomicU64, fenced: &AtomicBool) {
    generation.fetch_add(1, Ordering::SeqCst);
    fenced.store(true, Ordering::SeqCst);
}

fn note_scanner_started(generation: &AtomicU64, fenced: &AtomicBool) -> u64 {
    fenced.store(false, Ordering::SeqCst);
    generation.fetch_add(1, Ordering::SeqCst)
}

/// Staged `pending_spends` / `offline_staged` / in-flight prepare reservations
/// expire after 10 minutes (`600_000` ms) so abandoned prepared transactions
/// automatically release their UTXOs back to `get_spendable_outputs`.
pub const PENDING_SPEND_TTL: std::time::Duration = std::time::Duration::from_millis(600_000);

#[derive(Clone)]
pub(crate) struct StagedPendingSpend {
    pub ids: Vec<String>,
    pub sent: storage::SentTx,
    pub staged_at: std::time::Instant,
}

#[derive(Clone)]
pub(crate) struct StagedOfflineEntry {
    pub meta: offline::StagedTransferMeta,
    /// Compressed one-time public keys (`o.key()`) of the unsigned tx's real inputs,
    /// extracted on stage so `get_spendable_outputs` excludes offline-staged UTXOs
    /// even if `offline_staged` is populated independently of `pending_spends`.
    pub input_otks: Vec<[u8; 32]>,
    pub staged_at: std::time::Instant,
}

fn extract_signable_input_otks(unsigned_tx_hex: &str) -> Vec<[u8; 32]> {
    let Ok(raw) = hex::decode(unsigned_tx_hex) else {
        return Vec::new();
    };
    let Ok(signable) = monero_wallet::send::SignableTransaction::read(&mut raw.as_slice()) else {
        return Vec::new();
    };
    signable
        .real_inputs()
        .iter()
        .map(|inp| inp.key().compress().to_bytes())
        .collect()
}

/// Core wallet state — holds keys, scanned outputs, accounts, sync progress.
pub struct WalletState {
    app: AppHandle,
    inner: Arc<RwLock<WalletInner>>,
    /// Monotonic id generator for in-flight prepare UTXO reservations.
    next_reservation_id: AtomicU64,
    /// Incremented each time a new scanner is started. Old scanners check this
    /// and stop if it doesn't match their generation.
    pub scanner_generation: AtomicU64,
    /// Set when `lock()` fenced the scan loop (Android background lock bumps the
    /// generation, so the loop exits at its next checkpoint while the resident
    /// `Scanner` — and thus `has_scanner()` — stays alive). The light re-unlock
    /// path in `open_wallet` consults this to restart the loop instead of
    /// wrongly logging "background sync continued" over a dead loop (finding #843).
    /// Cleared by `next_scanner_generation()` — every caller of it restarts the loop.
    pub scan_fenced: AtomicBool,
    /// When true (an EJECT vigil is armed), a UI lock retains the Monero spend
    /// key so the order can dispatch unattended. Mirrors the renderer's
    /// vigilHotWallet flag via the set_vigil_hot command. Default false: lock
    /// zeroes the spend key as usual.
    pub vigil_hot: AtomicBool,
    /// Native transfer-grant ledger — the authoritative, race-safe barrier for
    /// autonomous EJECT sells. A SECOND, independent spend-key retention source
    /// alongside `vigil_hot` (the effective retain-flag is their OR), so the two
    /// features can't clobber each other. See wallet::transfer_ledger.
    pub transfer_grants: tokio::sync::Mutex<super::transfer_ledger::GrantLedger>,
}

/// Native key material of an unlocked wallet, hex-encoded (32 bytes → 64 chars).
/// `private_spend_key` and `mnemonic` are None for watch-only vaults.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletKeys {
    /// Primary (legacy) address — the one whose base58 body IS the two public keys.
    pub address: String,
    pub network: String,
    pub view_only: bool,
    pub restore_height: u64,
    pub public_spend_key: String,
    pub public_view_key: String,
    pub private_view_key: String,
    pub private_spend_key: Option<String>,
    pub mnemonic: Option<String>,
}

/// English 25-word phrase for a spend key (legacy Monero seeds: entropy IS the spend key).
pub fn mnemonic_from_spend_key(spend_key: &Zeroizing<Scalar>) -> Result<String, String> {
    let entropy: [u8; 32] = <[u8; 32]>::from(**spend_key);
    let seed = monero_seed::Seed::from_entropy(
        monero_seed::Language::English,
        Zeroizing::new(entropy),
    )
    .ok_or("Failed to convert key to mnemonic")?;
    Ok((*seed.to_string()).clone())
}

/// Pure assembly of `WalletKeys` from the resident key parts (testable without a
/// `WalletState`). `spend_key` must be Some for a full vault and None for watch-only.
pub fn keys_from_parts(
    view_pair: &ViewPair,
    view_key: &Zeroizing<Scalar>,
    spend_key: Option<&Zeroizing<Scalar>>,
    view_only: bool,
    network: Network,
    restore_height: u64,
) -> Result<WalletKeys, String> {
    let (private_spend_key, mnemonic) = match spend_key {
        Some(sk) if !view_only => (
            Some(hex::encode(<[u8; 32]>::from(**sk))),
            Some(mnemonic_from_spend_key(sk)?),
        ),
        _ => (None, None),
    };
    Ok(WalletKeys {
        address: view_pair.legacy_address(network).to_string(),
        network: format!("{:?}", network).to_lowercase(),
        view_only,
        // u64::MAX means "scan from the tip" (fresh wallet, no restore height yet).
        restore_height: if restore_height == u64::MAX { 0 } else { restore_height },
        public_spend_key: hex::encode(view_pair.spend().compress().to_bytes()),
        public_view_key: hex::encode(view_pair.view().compress().to_bytes()),
        private_view_key: hex::encode(<[u8; 32]>::from(**view_key)),
        private_spend_key,
        mnemonic,
    })
}

struct WalletInner {
    is_locked: bool,
    active_identity: Option<String>,
    password: Option<String>,
    accounts: Vec<MoneroAccount>,
    sync_status: SyncStatus,
    network: Network,

    // Cryptographic material (cleared on lock)
    spend_key: Option<Zeroizing<Scalar>>,
    view_key: Option<Zeroizing<Scalar>>,
    view_pair: Option<ViewPair>,
    mnemonic: Option<Zeroizing<String>>,
    scanner: Option<Scanner>,
    /// True for watch-only vaults (no spend key exists; signing is impossible).
    view_only: bool,
    /// Cached Argon2id-derived RIPA2 cache key on Android (zeroized on lock/duress/drop).
    #[cfg(target_os = "android")]
    ripa2_key: Option<storage::Ripa2Key>,

    // Subaddress tracking
    // Next unused subaddress MINOR index per account (major account index → next minor).
    // Minor 0 is the account's base address; created subaddresses start at 1. Account 0
    // always present. Replaces the old single account-0 counter.
    subaddress_next: std::collections::HashMap<u32, u32>,
    subaddress_labels: Vec<(u32, u32, String)>, // (account, index, label)

    // Tracked state from scanning
    scanned_outputs: Vec<OwnedOutput>,
    #[cfg(target_os="android")]
    android_chain:Option<storage::AndroidChain>,
    #[cfg(target_os="android")]
    android_chain_verified:bool,
    /// Output ids spent by a broadcast tx (excluded from balance/coin-control/
    /// input-selection until a rescan reconfirms). Fixes the balance over-count
    /// where spent outputs lingered in scanned_outputs.
    spent: OutputIdSet,
    /// Frozen output ids (coin control), persisted.
    frozen: OutputIdSet,
    /// Broadcast transactions, for outgoing history.
    sent: Vec<storage::SentTx>,
    /// First block not yet scanned WITH the spend key (see OutputCache). Moved only by
    /// unlock, `detect_and_record_spends` and `reset_scan_in_memory`; saves just read it.
    spends_checked: Option<u64>,
    /// Spend staged at prepare time (spent ids + partial sent-log entry + stage timestamp),
    /// keyed by a hash of the tx metadata; committed only after the broadcast succeeds,
    /// and auto-pruned after `PENDING_SPEND_TTL` (10 min) or when superseded.
    pending_spends: HashMap<String, StagedPendingSpend>,
    /// Offline-flow shape of the staged spend (input/output counts, change flag + stage timestamp),
    /// keyed by the same tx-metadata hash. Kept separate so the hot relay path
    /// stays untouched; the signed envelope is verified against this.
    offline_staged: HashMap<String, StagedOfflineEntry>,
    /// Short-lived UTXO reservations held while `prepare_with_failover` is fetching
    /// decoys over the network (before `tx_meta_key` exists), preventing two truly
    /// simultaneous `prepare_transfer` calls from selecting the same UTXOs.
    inflight_spends: HashMap<u64, (Vec<String>, std::time::Instant)>,
    /// Optimistic change credit per outgoing txid `(source_account, atomic_amount)`.
    /// After a send, the change returns to `source_account` but isn't scanned until the
    /// tx is mined, so we credit it here (counted in that account's TOTAL, as locked)
    /// until the real output is scanned — at which point add_outputs prunes the entry.
    /// In-memory only (not persisted).
    pending_change: HashMap<String, (u32, u64)>,
    scan_height: u64,

    // Active daemon URL (set by scanner after connecting)
    daemon_url: Option<String>,

    // Data dir for wallet files
    data_dir: PathBuf,
}

impl WalletInner {
    /// A locked, empty wallet rooted at `data_dir` (no AppHandle needed — tests use it).
    fn empty(data_dir: PathBuf) -> Self {
        WalletInner {
            is_locked: true,
            active_identity: None,
            password: None,
            accounts: vec![],
            sync_status: SyncStatus {
                status: "OFFLINE".to_string(),
                height: 0,
                daemon_height: 0,
                sync_percent: 0.0,
                node_label: String::new(),
                node_url: String::new(),
            },
            network: Network::Mainnet,
            spend_key: None,
            view_key: None,
            view_pair: None,
            mnemonic: None,
            scanner: None,
            view_only: false,
            #[cfg(target_os = "android")]
            ripa2_key: None,
            subaddress_next: std::collections::HashMap::from([(0u32, 1u32)]),
            subaddress_labels: vec![],
            scanned_outputs: vec![],
            #[cfg(target_os="android")] android_chain:None,
            #[cfg(target_os="android")] android_chain_verified:false,
            spent: OutputIdSet::new(),
            frozen: OutputIdSet::new(),
            sent: vec![],
            spends_checked: None,
            pending_spends: HashMap::new(),
            pending_change: HashMap::new(),
            offline_staged: HashMap::new(),
            inflight_spends: HashMap::new(),
            scan_height: 0,
            daemon_url: None,
            data_dir,
        }
    }
}

impl WalletInner {
    /// Start spend detection for a scanned batch [from, to]: the spend key, or None
    /// (soft lock / view-only, or a scanner superseded by a rescan — its spends must not
    /// land in the reset state) — in which case the spend marker stays put. Otherwise the
    /// batch advances the marker (contiguously), whether or not it turns out to hold a
    /// spend of ours. The caller records under the same write lock without awaiting; a
    /// panic in between kills the scan task before any save, so the advance is lost too.
    fn begin_spend_batch(&mut self, from: u64, to: u64, current: bool) -> Option<Zeroizing<Scalar>> {
        if !current {
            return None;
        }
        let sk = self.spend_key.clone()?;
        self.spends_checked = advance_spends_checked(self.spends_checked, from, to);
        Some(sk)
    }

    /// What `save_output_cache` persists. Reads the spend marker; never moves it.
    fn cache_snapshot(&self) -> storage::OutputCache {
        let cached_outputs: Vec<storage::CachedOutput> = self
            .scanned_outputs
            .iter()
            .map(|o| storage::CachedOutput {
                data: o.output.serialize(),
                amount: o.output.commitment().amount,
                tx_hash: hex::encode(o.output.transaction()),
                tx_index: o.output.index_in_transaction(),
                subaddress: o.output.subaddress().map(|s| s.address()),
                height: o.height,
                timestamp: o.timestamp,
            })
            .collect();
        storage::OutputCache {
            #[cfg(target_os = "android")]
            android_chain: self.android_chain.clone(),
            #[cfg(not(target_os = "android"))]
            android_chain: None,
            scan_height: self.scan_height,
            outputs: cached_outputs,
            spent: self.spent.to_vec(),
            frozen: self.frozen.to_vec(),
            sent: self.sent.clone(),
            spends_checked_height: self.spends_checked,
        }
    }

    /// A rescan from `from` re-checks spends from there (higher or lower than before).
    /// View-only wallets keep their loaded marker: they never detect spends.
    fn reset_spends_checked(&mut self, from: u64) {
        if !self.view_only {
            self.spends_checked = Some(from);
        }
    }

    /// Prune staged `pending_spends`, `offline_staged`, and `inflight_spends` entries
    /// whose 10-minute `PENDING_SPEND_TTL` has elapsed OR whose inputs have already been
    /// superseded by a committed/chain-detected spend in `self.spent`.
    fn prune_staged_at(&mut self, now_inst: std::time::Instant) {
        let spent_otks: HashSet<[u8; 32]> = self
            .scanned_outputs
            .iter()
            .filter(|o| self.spent.contains_output(&o.output))
            .map(|o| o.output.key().compress().to_bytes())
            .collect();

        self.pending_spends.retain(|_, entry| {
            now_inst.saturating_duration_since(entry.staged_at) < PENDING_SPEND_TTL
                && !entry.ids.iter().any(|id| self.spent.contains(id))
        });
        self.offline_staged.retain(|_, entry| {
            now_inst.saturating_duration_since(entry.staged_at) < PENDING_SPEND_TTL
                && !entry.input_otks.iter().any(|k| spent_otks.contains(k))
        });
        self.inflight_spends.retain(|_, (ids, staged_at)| {
            now_inst.saturating_duration_since(*staged_at) < PENDING_SPEND_TTL
                && !ids.iter().any(|id| self.spent.contains(id))
        });
    }

    /// True if any staged/in-flight reservation has expired or been superseded and
    /// needs write-lock pruning.
    fn has_stale_staged(&self, now_inst: std::time::Instant) -> bool {
        if self.pending_spends.values().any(|e| {
            now_inst.saturating_duration_since(e.staged_at) >= PENDING_SPEND_TTL
                || e.ids.iter().any(|id| self.spent.contains(id))
        }) {
            return true;
        }
        if self.inflight_spends.values().any(|(ids, ts)| {
            now_inst.saturating_duration_since(*ts) >= PENDING_SPEND_TTL
                || ids.iter().any(|id| self.spent.contains(id))
        }) {
            return true;
        }
        if !self.offline_staged.is_empty() {
            let spent_otks: HashSet<[u8; 32]> = self
                .scanned_outputs
                .iter()
                .filter(|o| self.spent.contains_output(&o.output))
                .map(|o| o.output.key().compress().to_bytes())
                .collect();
            if self.offline_staged.values().any(|e| {
                now_inst.saturating_duration_since(e.staged_at) >= PENDING_SPEND_TTL
                    || e.input_otks.iter().any(|k| spent_otks.contains(k))
            }) {
                return true;
            }
        }
        false
    }

    /// Collect all active (non-expired, non-superseded) UTXO reservations across
    /// `pending_spends`, `offline_staged`, and `inflight_spends` as:
    /// `(reserved_outpoint_ids, reserved_one_time_keys, reserved_key_images)`.
    fn active_reserved_sets(
        &self,
        now_inst: std::time::Instant,
    ) -> (HashSet<String>, HashSet<[u8; 32]>, HashSet<[u8; 32]>) {
        let mut ids = HashSet::new();
        let mut otks = HashSet::new();
        let mut kis = HashSet::new();

        for entry in self.pending_spends.values() {
            if now_inst.saturating_duration_since(entry.staged_at) < PENDING_SPEND_TTL
                && !entry.ids.iter().any(|id| self.spent.contains(id))
            {
                ids.extend(entry.ids.iter().cloned());
            }
        }
        for (res_ids, ts) in self.inflight_spends.values() {
            if now_inst.saturating_duration_since(*ts) < PENDING_SPEND_TTL
                && !res_ids.iter().any(|id| self.spent.contains(id))
            {
                ids.extend(res_ids.iter().cloned());
            }
        }
        for entry in self.offline_staged.values() {
            if now_inst.saturating_duration_since(entry.staged_at) < PENDING_SPEND_TTL {
                otks.extend(entry.input_otks.iter().copied());
            }
        }
        if !ids.is_empty() || !otks.is_empty() {
            for o in &self.scanned_outputs {
                let id = output_id(&o.output);
                let otk = o.output.key().compress().to_bytes();
                if ids.contains(&id) || otks.contains(&otk) {
                    ids.insert(id);
                    otks.insert(otk);
                    if let Some(sk) = self.spend_key.as_ref() {
                        kis.insert(output_key_image(sk, &o.output));
                    }
                }
            }
        }
        (ids, otks, kis)
    }

    /// Filter spendable outputs at `(tip, now_unix, now_inst)`, auto-pruning expired
    /// or superseded staged reservations and excluding any UTXO currently reserved by
    /// outpoint (`output_id`), one-time public key, or derived key image.
    fn spendable_outputs_at(
        &mut self,
        tip: u64,
        now_unix: u64,
        now_inst: std::time::Instant,
    ) -> Vec<WalletOutput> {
        self.prune_staged_at(now_inst);
        let (reserved_ids, reserved_otks, reserved_kis) = self.active_reserved_sets(now_inst);
        self.scanned_outputs
            .iter()
            .filter(|o| {
                if self.spent.contains_output(&o.output)
                    || self.frozen.contains_output(&o.output)
                {
                    return false;
                }
                if !reserved_ids.is_empty() && reserved_ids.contains(&output_id(&o.output)) {
                    return false;
                }
                if reserved_otks.contains(&o.output.key().compress().to_bytes()) {
                    return false;
                }
                if !reserved_kis.is_empty() {
                    if let Some(sk) = self.spend_key.as_ref() {
                        if reserved_kis.contains(&output_key_image(sk, &o.output)) {
                            return false;
                        }
                    }
                }
                let mature = tip >= o.height.saturating_add(10);
                let timelock_ok = match o.output.additional_timelock() {
                    monero_oxide::transaction::Timelock::None => true,
                    monero_oxide::transaction::Timelock::Block(b) => (tip as usize) >= b,
                    monero_oxide::transaction::Timelock::Time(t) => now_unix >= t,
                };
                mature && timelock_ok
            })
            .map(|o| o.output.clone())
            .collect()
    }

    /// Commit a staged spend in memory: mark its inputs spent, clear any paired
    /// `offline_staged` record, prune any superseded overlapping reservations, credit
    /// optimistic pending change to `sent.account`, and append the finalized `SentTx`.
    fn commit_pending_spend(
        &mut self,
        meta_key: &str,
        tx_hash: String,
        height: u64,
        timestamp: u64,
    ) {
        self.offline_staged.remove(meta_key);
        if let Some(StagedPendingSpend {
            ids,
            mut sent,
            staged_at: _,
        }) = self.pending_spends.remove(meta_key)
        {
            let id_set: HashSet<String> = ids.iter().cloned().collect();
            let spent_sum: u64 = self
                .scanned_outputs
                .iter()
                .filter(|o| id_set.contains(&output_id(&o.output)))
                .map(|o| o.output.commitment().amount)
                .sum();
            let already_scanned = self
                .scanned_outputs
                .iter()
                .any(|o| hex::encode(o.output.transaction()) == tx_hash);
            let change = spent_sum
                .saturating_sub(sent.amount)
                .saturating_sub(sent.fee);

            let own = own_address_strings(self);
            let self_dest_total: u64 = sent
                .destinations
                .iter()
                .filter(|(addr, _)| own.contains(addr))
                .map(|(_, amt)| *amt)
                .sum();
            let credit = change.saturating_add(self_dest_total);

            for id in ids {
                self.spent.insert(id);
            }
            if credit > 0 && !already_scanned {
                self.pending_change
                    .insert(tx_hash.clone(), (sent.account, credit));
            }
            sent.tx_hash = tx_hash;
            sent.height = height;
            sent.timestamp = timestamp;
            self.sent.push(sent);
            self.prune_staged_at(std::time::Instant::now());
        }
    }

    /// Mark explicit output ids spent in memory, optionally crediting self-swept
    /// funds to `sent.account`, and append `sent`.
    fn mark_outputs_spent(&mut self, ids: Vec<String>, sent: storage::SentTx, credit_self: bool) {
        for id in ids {
            self.spent.insert(id);
        }
        if credit_self && sent.amount > 0 {
            let already_scanned = self
                .scanned_outputs
                .iter()
                .any(|o| hex::encode(o.output.transaction()) == sent.tx_hash);
            if !already_scanned {
                self.pending_change
                    .insert(sent.tx_hash.clone(), (sent.account, sent.amount));
            }
        }
        self.sent.push(sent);
        self.prune_staged_at(std::time::Instant::now());
    }

    /// `(total, unlocked)` atomic balances for `account_index` at `(tip, now)`.
    fn balances_for_account_at(&self, account_index: u32, tip: u64, now: u64) -> (u64, u64) {
        let mut total = 0u64;
        let mut unlocked = 0u64;
        for o in &self.scanned_outputs {
            let acct = o
                .output
                .subaddress()
                .map(|s| s.account() as u32)
                .unwrap_or(0);
            if acct != account_index {
                continue;
            }
            if self.spent.contains_output(&o.output) {
                continue;
            }
            let amt = o.output.commitment().amount;
            total = total.saturating_add(amt);
            if self.frozen.contains_output(&o.output) {
                continue;
            }
            let mature = tip >= o.height.saturating_add(10);
            let timelock_ok = match o.output.additional_timelock() {
                monero_oxide::transaction::Timelock::None => true,
                monero_oxide::transaction::Timelock::Block(b) => (tip as usize) >= b,
                monero_oxide::transaction::Timelock::Time(t) => now >= t,
            };
            if mature && timelock_ok {
                unlocked = unlocked.saturating_add(amt);
            }
        }
        let pending: u64 = self
            .pending_change
            .values()
            .filter(|(acct, _)| *acct == account_index)
            .map(|(_, amt)| *amt)
            .sum();
        (total.saturating_add(pending), unlocked)
    }
}

/// Upgrade a Desktop-imported `OutputCache` (`android_chain == None`) for Android's
/// checkpointed scanner WITHOUT blocking unlock (`CHECKPOINT_UPGRADE_RESCAN_REQUIRED`).
/// Clears unverified desktop `outputs` and `spent`, resets `scan_height` to a safe restore
/// floor (`min(vault_scan_height, earliest_output_or_sent_height)` or `0`), **preserves
/// `sent` (`tx_key` payment proofs!) and `frozen`**, and initializes a fresh v2 `AndroidChain`.
pub(crate) fn upgrade_desktop_cache_for_android(
    cache: &mut storage::OutputCache,
    vault_scan_height: u64,
) -> bool {
    if cache.android_chain.is_some() {
        return false;
    }
    let mut floor = if vault_scan_height == u64::MAX {
        0
    } else {
        vault_scan_height
    };
    if let Some(min_out) = cache.outputs.iter().map(|o| o.height).min() {
        floor = floor.min(min_out);
    }
    if let Some(min_sent) = cache
        .sent
        .iter()
        .filter(|s| s.height > 0)
        .map(|s| s.height)
        .min()
    {
        floor = floor.min(min_sent);
    }
    if cache.outputs.is_empty() && !cache.spent.is_empty() {
        floor = 0;
    }
    cache.outputs.clear();
    cache.spent.clear();
    cache.scan_height = floor;
    cache.spends_checked_height = Some(floor);
    cache.android_chain = Some(storage::AndroidChain {
        version: 2,
        floor,
        retained_from: Some(floor),
        anchors: vec![],
        spent_at: Default::default(),
        spends_verified_to: Some(floor),
    });
    true
}

impl WalletState {

    #[cfg(target_os="android")]
    pub async fn android_chain_prepare(&self,start:u64,generation:u64)->Result<storage::AndroidChain,String>{
      let mut w=self.inner.write().await;
      if self.current_scanner_generation()!=generation||w.is_locked{return Err("Wallet locked/stale checkpoint preparation".into())}
      w.android_chain_verified=false;
      if w.android_chain.is_none(){
        let floor = if !w.scanned_outputs.is_empty() || !w.spent.is_empty() {
            let min_out = w.scanned_outputs.iter().map(|o| o.height).min();
            min_out.map(|h| h.min(start)).unwrap_or(0)
        } else {
            start
        };
        w.scanned_outputs.clear();
        w.spent.clear();
        w.pending_spends.clear();
        w.offline_staged.clear();
        w.inflight_spends.clear();
        w.pending_change.clear();
        w.android_chain=Some(storage::AndroidChain{version:2,floor,retained_from:Some(floor),anchors:vec![],spent_at:Default::default(),spends_verified_to:Some(floor)});
        w.scan_height=floor;
        if let (Some(id), Some(pw)) = (w.active_identity.clone(), w.password.clone()) {
            let snap = w.cache_snapshot();
            let _ = storage::android_save_cache_for_network(&w.data_dir, &id, w.network, &snap, &pw);
        }
      }
      let cursor=w.scan_height;
      let chain=w.android_chain.as_mut().unwrap();
      if chain.version==1{crate::android_chain::validate(cursor,chain.floor,&chain.anchors)?;chain.retained_from=Some(chain.anchors.first().map(|a|a.0).unwrap_or(chain.floor));chain.version=2;}
      if chain.version!=2{return Err("Unsupported checkpoint version".into())}
      crate::android_chain::validate_retained(cursor,chain.floor,chain.retained_from.ok_or("Missing retained checkpoint floor")?,&chain.anchors)?;
      Ok(chain.clone())
    }
    #[cfg(target_os="android")]
    pub async fn android_invalidate_verification(&self){self.inner.write().await.android_chain_verified=false;}
    #[cfg(target_os="android")]
    pub async fn android_verification(&self)->serde_json::Value{
      let w=self.inner.read().await;
      serde_json::json!({"chainVerified":w.android_chain_verified,"cursor":w.scan_height,"restoreFloor":w.android_chain.as_ref().map(|c|c.floor),"spentVerifiedTo":w.android_chain.as_ref().and_then(|c|c.spends_verified_to),"spentOutputCount":w.spent.len(),"spentVerification":if w.android_chain_verified&&w.android_chain.as_ref().and_then(|c|c.spends_verified_to)==Some(w.scan_height){"verified-from-restore-floor"}else{"unverified"},"spendingEnabled":false})
    }
    #[cfg(target_os="android")]
    pub async fn android_reconcile(&self,from:u64,generation:u64)->Result<u64,String>{
      let mut w=self.inner.write().await;
      if self.current_scanner_generation()!=generation||w.is_locked{return Err("Wallet locked/stale scanner".into())}
      let old=w.scan_height;
      if from>old{return Err("Cannot roll forward during rollback".into())}
      let mut cache=w.cache_snapshot();
      let chain=cache.android_chain.as_mut().ok_or("Missing journal")?;
      chain.anchors.retain(|(h,_)|*h<from);
      if chain.anchors.is_empty(){chain.retained_from=Some(chain.floor);}
      chain.spent_at.retain(|_,h|*h<from);
      chain.spends_verified_to=chain.spends_verified_to.map(|h|h.min(from));
      cache.outputs.retain(|o|o.height<from);
      cache.spent=chain.spent_at.keys().cloned().collect();
      // Preserve irrecoverable outgoing `tx_key` payment proofs across rollbacks/rescans!
      cache.sent.retain(|s|s.height<from || !s.tx_key.is_empty());
      cache.scan_height=from;
      crate::android_chain::validate_retained(from,chain.floor,chain.retained_from.ok_or("Missing retained floor")?,&chain.anchors)?;
      let key=w.ripa2_key.clone().or_else(||w.password.as_deref().map(storage::Ripa2Key::derive_new)).ok_or("Locked")?;
      storage::android_save_cache_for_network_with_key(&w.data_dir,w.active_identity.as_deref().ok_or("No wallet")?,w.network,&cache,&key)?;
      if w.ripa2_key.is_none(){w.ripa2_key=Some(key);}
      // Disk first, under exclusive lock: no saver can commit an older snapshot.
      w.scanned_outputs.retain(|o|o.height<from);w.spent=cache.spent.into_iter().collect();w.sent=cache.sent;
      w.android_chain=cache.android_chain;w.scan_height=from;w.android_chain_verified=true;
      w.pending_spends.clear();w.pending_change.clear();w.offline_staged.clear();w.inflight_spends.clear();
      if from<old{self.scanner_generation.fetch_add(1,Ordering::SeqCst);}
      Ok(self.current_scanner_generation())
    }
    #[cfg(target_os="android")]
    pub async fn android_commit_block(&self,outputs:Vec<WalletOutput>,height:u64,timestamp:u64,hash:String,previous:String,inputs:HashMap<[u8;32],([u8;32],u64,u64)>,generation:u64)->Result<(),String>{
      let mut w=self.inner.write().await;
      if self.current_scanner_generation()!=generation||w.is_locked{return Err("Wallet locked/stale scanner".into())}
      if w.scan_height!=height{return Err("Noncontiguous block commit".into())}
      let mut cache=w.cache_snapshot();
      let chain=cache.android_chain.as_mut().ok_or("Missing checkpoint journal")?;
      if let Some((_,last))=chain.anchors.last(){if last!=&previous{return Err("CHAIN_CHANGED: previous hash mismatch".into())}}
      let mut ids:HashSet<String>=w.scanned_outputs.iter().map(|o|output_id(&o.output)).collect();
      let fresh:Vec<_>=outputs.into_iter().filter(|o|ids.insert(output_id(o))).collect();
      let mut newly_spent=Vec::new();let mut outgoing:HashMap<String,(u64,u64,u64,Option<u32>)>=HashMap::new();
      chain.spends_verified_to=crate::android_chain::advance_spend_verification(chain.spends_verified_to,height,height+1,w.spend_key.is_some());
      if let Some(sk)=w.spend_key.as_ref(){
       for (o,_) in w.scanned_outputs.iter().map(|o|(&o.output,o.height)).chain(fresh.iter().map(|o|(o,height))){
        if let Some((txid,h,t))=inputs.get(&output_key_image(sk,o)){
         let id=output_id(o);chain.spent_at.insert(id.clone(),*h);newly_spent.push(id);
         let acct=o.subaddress().map(|s|s.account()).unwrap_or(0);
         let e=outgoing.entry(hex::encode(txid)).or_insert((0,*h,*t,Some(acct)));
         e.0=e.0.saturating_add(o.commitment().amount);
         if e.3!=Some(acct){e.3=None;}
        }
       }
      }
      for o in &fresh{cache.outputs.push(storage::CachedOutput{data:o.serialize(),amount:o.commitment().amount,tx_hash:hex::encode(o.transaction()),tx_index:o.index_in_transaction(),subaddress:o.subaddress().map(|s|s.address()),height,timestamp});}
      for (txid,(gross,h,t,acct_opt)) in outgoing{
       if !cache.sent.iter().any(|s|s.tx_hash==txid){
        let change:u64=cache.outputs.iter().filter(|o|o.tx_hash==txid).map(|o|o.amount).sum();
        cache.sent.push(storage::SentTx{tx_hash:txid,amount:gross.saturating_sub(change),fee:0,destinations:vec![],height:h,timestamp:t,tx_key:String::new(),account:acct_opt.unwrap_or(0)});
       }
      }
      cache.spent=chain.spent_at.keys().cloned().collect();
      chain.anchors.push((height,hash));if chain.anchors.len()>crate::android_chain::RETAIN{chain.anchors.remove(0);}
      chain.retained_from=Some(chain.anchors.first().unwrap().0);
      cache.scan_height=height.checked_add(1).ok_or("Height overflow")?;
      crate::android_chain::validate_retained(cache.scan_height,chain.floor,chain.retained_from.ok_or("Missing retained floor")?,&chain.anchors)?;
      let key=w.ripa2_key.clone().or_else(||w.password.as_deref().map(storage::Ripa2Key::derive_new)).ok_or("Locked")?;
      storage::android_save_cache_for_network_with_key(&w.data_dir,w.active_identity.as_deref().ok_or("No wallet")?,w.network,&cache,&key)?;
      if w.ripa2_key.is_none(){w.ripa2_key=Some(key);}
      let before=w.subaddress_next.clone();
      for output in fresh{if let Some(s)=output.subaddress(){note_used_index(&mut w,s.account(),s.address());}w.scanned_outputs.push(OwnedOutput{output,height,timestamp});}
      let growth=window_growth(&before,&w.subaddress_next);if let Some(s)=w.scanner.as_mut(){register_indices(s,&growth);}
      w.spent=cache.spent.into_iter().collect();w.sent=cache.sent;w.android_chain=cache.android_chain;w.scan_height=cache.scan_height;w.android_chain_verified=true;
      Ok(())
    }
    pub fn new(app: AppHandle) -> Result<Self, String> {
        let data_dir = crate::paths::data_dir(&app)?;

        let transfer_grants = tokio::sync::Mutex::new(super::transfer_ledger::GrantLedger::load(
            data_dir.join("transfer_grants.json"),
        ));

        Ok(Self {
            app,
            next_reservation_id: AtomicU64::new(1),
            scanner_generation: AtomicU64::new(0),
            scan_fenced: AtomicBool::new(false),
            vigil_hot: AtomicBool::new(false),
            transfer_grants,
            inner: Arc::new(RwLock::new(WalletInner::empty(data_dir))),
        })
    }

    /// Isolated DEBUG test host. Read-only-mainnet tests have a separate app-private root; no desktop wallet access.
    #[cfg(target_os = "android")]
    pub fn new_android_debug_test(app: AppHandle, data_dir: PathBuf) -> Self {
        let mut inner=WalletInner::empty(data_dir.clone());
        inner.network=if cfg!(any(android_mainnet_readonly,android_offline_regtest)){Network::Mainnet}else{Network::Stagenet};
        Self {app,next_reservation_id:AtomicU64::new(1),scanner_generation:AtomicU64::new(0),scan_fenced:AtomicBool::new(false),vigil_hot:AtomicBool::new(false),
            transfer_grants:tokio::sync::Mutex::new(super::transfer_ledger::GrantLedger::load(data_dir.join("transfer_grants.json"))),
            inner:Arc::new(RwLock::new(inner))}
    }

    /// True if the resident wallet is a watch-only vault (no spend key exists).
    pub async fn is_view_only(&self) -> bool {
        self.inner.read().await.view_only
    }

    pub async fn is_locked(&self) -> bool {
        self.inner.read().await.is_locked
    }

    /// Verify a vault password WITHOUT unlocking or touching the scanner —
    /// just attempt to decrypt the wallet file. Used by the vigil strike-wallet
    /// password gate so it doesn't restart the running sync (open_wallet would).
    pub async fn verify_password(&self, identity_id: &str, password: &str) -> Result<(), String> {
        let data_dir = self.inner.read().await.data_dir.clone();
        storage::load_wallet(&data_dir, identity_id, password).map(|_| ())
    }

    /// Create a new wallet from scratch or restore from mnemonic.
    pub async fn create_wallet(
        &self,
        identity_id: &str,
        password: &str,
        seed_phrase: Option<&str>,
        restore_height: Option<u64>,
    ) -> Result<String, String> {
        let (mnemonic, spend_key, view_key) = if let Some(seed) = seed_phrase {
            // Restore from an existing phrase. What we hand back (and what Show seed shows
            // later) is the wallet's canonical 25-word seed — for a Polyseed, or a legacy seed
            // whose bytes needed reducing, that differs from the words typed, and it is the
            // form every Monero wallet restores.
            let (sk, vk) = keys::keys_from_mnemonic(seed)?;
            (mnemonic_from_spend_key(&sk)?, sk, vk)
        } else {
            // Generate new wallet
            keys::generate_mnemonic()
        };

        // Save encrypted wallet file
        let inner = self.inner.read().await;
        let entropy_hex = hex::encode(<[u8; 32]>::from(*spend_key));
        let wallet_data = WalletFileData {
            seed_entropy: entropy_hex,
            // For new wallets, use u64::MAX as sentinel — scanner auto-adjusts to daemon tip.
            // For restores, use provided height (or 0 for full scan).
            scan_height: restore_height.unwrap_or(if seed_phrase.is_some() { 0 } else { u64::MAX }),
            accounts: vec![AccountLabel {
                index: 0,
                label: "Primary".into(),
            }],
            subaddress_labels: vec![],
            view_only: None,
        };
        storage::save_wallet(&inner.data_dir, identity_id, &wallet_data, password)?;
        drop(inner);

        log::info!("Wallet created for identity: {}", identity_id);
        Ok(mnemonic)
    }

    /// Open an existing wallet with password.
    pub async fn unlock(&self, identity_id: &str, password: &str) -> Result<(), String> {
        // Chain-network selection must be resident BEFORE keys/scanner go live,
        // so every address this session derives lands on the configured chain.
        self.apply_config_network().await;
        let mut inner = self.inner.write().await;

        // Load and decrypt wallet file
        let wallet_data = storage::load_wallet(&inner.data_dir, identity_id, password)?;
        #[cfg(target_os = "android")]
        let (mut android_cache, android_ripa2_key) =
            storage::android_load_cache_for_network_with_key(
                &inner.data_dir,
                identity_id,
                inner.network,
                password,
            )?;
        #[cfg(target_os = "android")]
        if let Some(cache) = android_cache.as_mut() {
            if upgrade_desktop_cache_for_android(cache, wallet_data.scan_height) {
                storage::android_save_cache_for_network_with_key(
                    &inner.data_dir,
                    identity_id,
                    inner.network,
                    cache,
                    &android_ripa2_key,
                )?;
            }
        }
        #[cfg(target_os="android")]
        if let Some(cache)=android_cache.as_ref(){
         if let Some(chain)=&cache.android_chain{
          match chain.version {
           1=>crate::android_chain::validate(cache.scan_height,chain.floor,&chain.anchors)?,
           2=>crate::android_chain::validate_retained(cache.scan_height,chain.floor,chain.retained_from.ok_or("Missing retained checkpoint floor")?,&chain.anchors)?,
           _=>return Err("Unsupported Android checkpoint version".into())
          }
          let mut ids=HashSet::new();
          for o in &cache.outputs{
           let output=monero_wallet::WalletOutput::read(&mut o.data.as_slice()).map_err(|_|"Invalid cached WalletOutput")?;
           if o.height>=cache.scan_height||hex::encode(output.transaction())!=o.tx_hash||output.commitment().amount!=o.amount||output.index_in_transaction()!=o.tx_index||!ids.insert(output_id(&output)){return Err("Invalid/duplicate checkpoint output".into())}
          }
          let spent:HashSet<_>=cache.spent.iter().cloned().collect();
          if spent!=chain.spent_at.keys().cloned().collect()||chain.spent_at.iter().any(|(id,h)|!ids.contains(id)||*h>=cache.scan_height)||chain.spends_verified_to.is_some_and(|h|h<chain.floor||h>cache.scan_height){return Err("Invalid checkpoint spent state".into())}
         }
        }


        // Android may unlock/switch while an old native network fetch is in
        // flight. Invalidate it under the same exclusive lock BEFORE replacing
        // identity/keys, so old-wallet outputs cannot enter a new-wallet cache.
        #[cfg(target_os="android")]
        self.scanner_generation.fetch_add(1,Ordering::SeqCst);

        // Derive keys from stored entropy — or, for a watch-only vault, from the
        // stored view key + PUBLIC spend point. Watch-only unlocks with NO spend
        // key resident, so it can scan/prepare but every signing path fails cleanly
        // (get_spend_key() → None → "Wallet is locked"-class errors).
        let (spend_key, view_pair, view_key, mut scanner, view_only) =
            if let Some(vo) = &wallet_data.view_only {
                let spend_bytes: [u8; 32] = hex::decode(&vo.spend_public_hex)
                    .map_err(|e| format!("Invalid public spend point: {}", e))?
                    .try_into()
                    .map_err(|_| "Public spend point must be 32 bytes".to_string())?;
                let spend_point = CompressedPoint::from(spend_bytes)
                    .decompress()
                    .ok_or("Invalid public spend point")?;
                let view_bytes: [u8; 32] = hex::decode(&vo.view_key_hex)
                    .map_err(|e| format!("Invalid view key: {}", e))?
                    .try_into()
                    .map_err(|_| "View key must be 32 bytes".to_string())?;
                let view_key = Zeroizing::new(Scalar::from(
                    curve25519_dalek::Scalar::from_bytes_mod_order(view_bytes),
                ));
                let view_pair = ViewPair::new(spend_point, view_key.clone())
                    .map_err(|e| format!("Failed to create ViewPair: {:?}", e))?;
                let scanner = Scanner::new(view_pair.clone());
                (None, view_pair, Some(view_key), scanner, true)
            } else {
                let entropy_bytes: [u8; 32] = hex::decode(&wallet_data.seed_entropy)
                    .map_err(|e| format!("Invalid seed entropy: {}", e))?
                    .try_into()
                    .map_err(|_| "Seed entropy must be 32 bytes".to_string())?;

                let (spend_key, view_key) = keys::keys_from_entropy(&entropy_bytes)?;

                // Derive public spend key: G * spend_key
                let dalek_scalar: curve25519_dalek::Scalar = (*spend_key).into();
                let spend_point = Point::from(&dalek_scalar * ED25519_BASEPOINT_POINT);

                // Create ViewPair and Scanner
                let view_pair = ViewPair::new(spend_point, view_key.clone())
                    .map_err(|e| format!("Failed to create ViewPair: {:?}", e))?;
                let scanner = Scanner::new(view_pair.clone());
                (Some(spend_key), view_pair, Some(view_key), scanner, false)
            };

        // Derive primary address for display
        let network = inner.network;
        let primary_address = view_pair.legacy_address(network);

        let addr_str = primary_address.to_string();
        log::info!("Primary address derived: {}", addr_str);

        // Per-account next-minor counters, seeded from persisted accounts + labels.
        // Every account starts at minor 1 (minor 0 is the base address); persisted
        // subaddress labels raise the counter for their account.
        let mut subaddress_next: std::collections::HashMap<u32, u32> =
            std::collections::HashMap::from([(0u32, 1u32)]);
        for a in &wallet_data.accounts {
            subaddress_next.entry(a.index).or_insert(1);
        }
        for s in &wallet_data.subaddress_labels {
            let e = subaddress_next.entry(s.account).or_insert(1);
            if s.index + 1 > *e {
                *e = s.index + 1;
            }
        }

        // Subaddresses are registered after the output cache loads (below), so the
        // lookahead window also covers indices that cached outputs show are in use.

        // Set up accounts from saved labels; account 0 = legacy main address, account>0
        // base = subaddress (N,0). Guarantee account 0 is always present.
        let mut accounts: Vec<MoneroAccount> = wallet_data
            .accounts
            .iter()
            .map(|a| {
                let base_address = if a.index == 0 {
                    addr_str.clone()
                } else {
                    monero_address::SubaddressIndex::new(a.index, 0)
                        .map(|idx| view_pair.subaddress(network, idx).to_string())
                        .unwrap_or_default()
                };
                MoneroAccount {
                    index: a.index,
                    label: a.label.clone(),
                    balance: "0".to_string(),
                    unlocked_balance: "0".to_string(),
                    base_address,
                }
            })
            .collect();
        if !accounts.iter().any(|a| a.index == 0) {
            accounts.insert(
                0,
                MoneroAccount {
                    index: 0,
                    label: "Primary".to_string(),
                    balance: "0".to_string(),
                    unlocked_balance: "0".to_string(),
                    base_address: addr_str.clone(),
                },
            );
        }

        // Restore subaddress labels as (account, index, label).
        let subaddress_labels: Vec<(u32, u32, String)> = wallet_data
            .subaddress_labels
            .iter()
            .map(|s| (s.account, s.index, s.label.clone()))
            .collect();

        inner.spend_key = spend_key;
        inner.view_key = view_key;
        inner.view_pair = Some(view_pair);
        inner.scanner = Some(scanner);
        inner.view_only = view_only;
        inner.is_locked = false;
        inner.active_identity = Some(identity_id.to_string());
        inner.password = Some(password.to_string());
        #[cfg(target_os = "android")]
        {
            inner.ripa2_key = Some(android_ripa2_key);
        }
        inner.scan_height = wallet_data.scan_height;
        inner.accounts = accounts;
        inner.subaddress_next = subaddress_next;
        inner.subaddress_labels = subaddress_labels;
        inner.sync_status.status = "SYNCING".to_string();

        // Start from a clean slate: a soft lock leaves scanned_outputs
        // resident for background sync, so clear before reloading the cache —
        // otherwise re-unlock (or an identity switch) would append on top and
        // double-count the balance.
        inner.scanned_outputs.clear();
        inner.spent.clear();
        inner.frozen.clear();
        inner.sent.clear();
        inner.pending_spends.clear();
        inner.offline_staged.clear();
        inner.inflight_spends.clear();
        inner.pending_change.clear();

        // Load cached outputs (network-scoped so mainnet & stagenet never collide)
        #[cfg(not(target_os = "android"))]
        let cache = storage::load_output_cache_for_network_with_password(
            &inner.data_dir,
            identity_id,
            inner.network,
            Some(password),
        );
        #[cfg(target_os = "android")]
        let cache_present = android_cache.is_some();
        #[cfg(target_os = "android")]
        let cache = android_cache.unwrap_or_default();
        #[cfg(target_os="android")] { inner.android_chain=cache.android_chain.clone(); inner.android_chain_verified=false; }
        if !cache.outputs.is_empty() {
            log::info!("Loaded {} cached outputs from disk", cache.outputs.len());
            // Restore WalletOutputs (+ their block height) from serialized cache
            for cached in &cache.outputs {
                if let Ok(output) = monero_wallet::WalletOutput::read(&mut cached.data.as_slice()) {
                    inner.scanned_outputs.push(OwnedOutput {
                        output,
                        height: cached.height,
                        timestamp: cached.timestamp,
                    });
                }
            }
        }
        // The cache is saved after every scanned batch, so its height is the real
        // progress — with or without outputs. (It used to count only when the cache
        // held outputs, so a rescan that found none resumed from the wallet file's
        // stale height after a restart — ticket #8175618389.)
        #[cfg(not(target_os = "android"))]
        { inner.scan_height = resume_height(inner.scan_height, cache.scan_height); }
        // A committed encrypted cache (including cursor 0) is authoritative;
        // a vault may be ahead if the last checkpoint write failed at lock.
        #[cfg(target_os = "android")]
        { if cache_present { inner.scan_height = cache.scan_height; } }
        // Blocks the background pool / a soft-locked session scanned without the spend
        // key may hold sends of ours: resume the scan at the spend marker so they're
        // re-scanned with it (outputs dedupe by id, sends by txid).
        // Android currently implements receive-only bounded scanning. Rewinding
        // to the desktop spend-check marker would replay every mainnet batch on
        // unlock, without actually implementing spent detection. Preserve the
        // honest (possibly old) spend marker but resume the authenticated cursor.
        #[cfg(target_os = "android")]
        { inner.spends_checked = cache.spends_checked_height; }
        #[cfg(not(target_os = "android"))]
        if view_only {
            inner.spends_checked = cache.spends_checked_height;
        } else {
            let start = resume_with_spends(inner.scan_height, cache.spends_checked_height);
            if start < inner.scan_height {
                log::info!(
                    "Checking {} blocks scanned without the spend key for sends",
                    inner.scan_height - start
                );
            }
            inner.scan_height = start;
            inner.spends_checked = Some(start);
        }
        inner.spent = cache.spent.into_iter().collect();
        inner.frozen = cache.frozen.into_iter().collect();
        inner.sent = cache.sent;

        // Cached outputs say which accounts / subaddress indices are really in use —
        // including ones found by lookahead in an earlier session and never labelled.
        // Raise the per-account high-water marks and surface their accounts, then
        // register the whole wallet2-sized window (see lookahead_indices).
        let used: Vec<(u32, u32)> = inner
            .scanned_outputs
            .iter()
            .filter_map(|o| o.output.subaddress().map(|s| (s.account(), s.address())))
            .collect();
        for (major, minor) in used {
            note_used_index(&mut inner, major, minor);
        }
        let window = lookahead_indices(&inner.subaddress_next);
        if let Some(scanner) = inner.scanner.as_mut() {
            // ~10k key derivations (~0.4 s): off the async worker, still under the
            // unlock lock (nothing can use a wallet mid-unlock).
            tokio::task::block_in_place(|| register_indices(scanner, &window));
        }

        log::info!("Wallet unlocked for identity: {} (resume from height {}, {} accounts, {} cached outputs)",
            identity_id, inner.scan_height, inner.accounts.len(), inner.scanned_outputs.len());
        Ok(())
    }

    /// Get mnemonic seed (for backup).
    pub async fn get_mnemonic(&self) -> Result<String, String> {
        let inner = self.inner.read().await;
        let spend_key = inner.spend_key.as_ref().ok_or("Wallet is locked")?;
        mnemonic_from_spend_key(spend_key)
    }

    /// The wallet's native key material (seed reveal superset). Requires the wallet to
    /// be unlocked: a view pair for every vault, plus the resident spend key for a full
    /// vault (soft-lock zeroes it, so a soft-locked wallet can't reveal — same rule as
    /// `get_mnemonic`). Watch-only vaults reveal their view keys + public spend point
    /// only; `private_spend_key`/`mnemonic` are None (there is no seed to show).
    pub async fn get_keys(&self) -> Result<WalletKeys, String> {
        let inner = self.inner.read().await;
        let view_pair = inner.view_pair.as_ref().ok_or("Wallet is locked")?;
        let view_key = inner.view_key.as_ref().ok_or("Wallet is locked")?;
        let spend_key = if inner.view_only {
            None
        } else {
            Some(inner.spend_key.as_ref().ok_or("Wallet is locked")?)
        };
        keys_from_parts(
            view_pair,
            view_key,
            spend_key,
            inner.view_only,
            inner.network,
            inner.scan_height,
        )
    }

    /// True if `identity_id` is the wallet currently resident in this state
    /// (whether unlocked or soft-locked).
    pub async fn is_active_identity(&self, identity_id: &str) -> bool {
        self.inner.read().await.active_identity.as_deref() == Some(identity_id)
    }

    /// True if a scanner is resident — i.e. the background scan loop is alive
    /// (soft-lock keeps it). Used to detect "same wallet, still syncing".
    pub async fn has_scanner(&self) -> bool {
        self.inner.read().await.scanner.is_some()
    }

    /// Light re-unlock for an already-resident, soft-locked wallet: restore only
    /// the spend key (and password) the soft-lock zeroed, WITHOUT clearing
    /// scanned outputs or touching the scan height. Lets the running background
    /// scan keep its progress instead of being reset by a full unlock. Verifies
    /// the password via decrypt and fails on mismatch.
    pub async fn restore_spend_key(&self, identity_id: &str, password: &str) -> Result<(), String> {
        let data_dir = self.inner.read().await.data_dir.clone();
        let wallet_data = storage::load_wallet(&data_dir, identity_id, password)?;
        if wallet_data.view_only.is_some() {
            return Err("Watch-only wallet has no spend key".into());
        }
        let entropy: [u8; 32] = hex::decode(&wallet_data.seed_entropy)
            .map_err(|e| format!("Invalid seed entropy: {}", e))?
            .try_into()
            .map_err(|_| "Seed entropy must be 32 bytes".to_string())?;
        let (spend_key, _view_key) = keys::keys_from_entropy(&entropy)?;
        #[cfg(target_os = "android")]
        let ripa2_key = {
            let pw = password.to_string();
            tokio::task::spawn_blocking(move || storage::Ripa2Key::derive_new(&pw))
                .await
                .map_err(|_| "Android cache key derivation failed".to_string())?
        };
        let mut inner = self.inner.write().await;
        inner.spend_key = Some(spend_key);
        inner.is_locked = false;
        inner.password = Some(password.to_string());
        #[cfg(target_os = "android")]
        {
            inner.ripa2_key = Some(ripa2_key);
        }
        Ok(())
    }

    /// True if ≥1 transfer grant is currently armed.
    pub async fn grants_armed(&self) -> bool {
        self.transfer_grants.lock().await.any_armed()
    }

    /// Make the spend key resident WITHOUT unlocking the UI. Decrypts the wallet
    /// file (like `restore_spend_key`) and sets ONLY `inner.spend_key` — it does NOT
    /// clear `is_locked` and does NOT retain the password. This is the vigil-hot
    /// model: arming a transfer grant keeps the key in memory behind a still-locked
    /// UI so autonomous relays can sign, while a full unlock (open_wallet) — which
    /// also restarts the scanner and retains the password for a user session — remains
    /// a separate, user-facing operation.
    pub async fn make_hot(&self, identity_id: &str, password: &str) -> Result<(), String> {
        let data_dir = self.inner.read().await.data_dir.clone();
        let wallet_data = storage::load_wallet(&data_dir, identity_id, password)?;
        if wallet_data.view_only.is_some() {
            return Err("Watch-only wallet has no spend key".into());
        }
        let entropy: [u8; 32] = hex::decode(&wallet_data.seed_entropy)
            .map_err(|e| format!("Invalid seed entropy: {}", e))?
            .try_into()
            .map_err(|_| "Seed entropy must be 32 bytes".to_string())?;
        let (spend_key, _view_key) = keys::keys_from_entropy(&entropy)?;
        let mut inner = self.inner.write().await;
        inner.spend_key = Some(spend_key);
        Ok(())
    }

    /// The active (resident) identity id, whether unlocked or soft-locked. Works
    /// while locked, unlike `active_session()` which also needs the retained password.
    pub async fn get_active_identity_id(&self) -> Option<String> {
        self.inner.read().await.active_identity.clone()
    }

    /// Change a wallet's vault password: decrypt the file with `old_password`, then
    /// re-encrypt the SAME wallet data under `new_password` (encrypt_wallet regenerates
    /// a fresh Argon2 salt + ChaCha20 nonce, so the new blob is independent of the old).
    /// The seed is never displayed or changed — only the encrypting password rotates.
    ///
    /// The inner write lock is held across the load→save so a concurrent `lock()` /
    /// `persist_meta` can't interleave and re-encrypt under the OLD password. And if this
    /// identity is the one currently resident, the retained in-memory `password` is
    /// updated to match — otherwise the next auto-lock would save under the old password
    /// and silently revert the change. On-disk `scan_height`/labels re-persist under the
    /// new password on the next lock, so a wallet unlocked with in-memory progress ahead
    /// of disk loses nothing but (at most) a little resync if the app dies in between.
    pub async fn change_password(
        &self,
        identity_id: &str,
        old_password: &str,
        new_password: &str,
    ) -> Result<(), String> {
        let mut inner = self.inner.write().await;
        let data_dir = inner.data_dir.clone();
        // Decrypt with the old password (this is the authorization check) …
        let wallet_data = storage::load_wallet(&data_dir, identity_id, old_password)?;
        // … then re-encrypt the same data under the new password.
        storage::save_wallet(&data_dir, identity_id, &wallet_data, new_password)?;
        if inner.active_identity.as_deref() == Some(identity_id) && inner.password.is_some() {
            inner.password = Some(new_password.to_string());
            #[cfg(target_os = "android")]
            {
                let new_key = storage::Ripa2Key::derive_new(new_password);
                let cache = inner.cache_snapshot();
                storage::android_save_cache_for_network_with_key(
                    &data_dir,
                    identity_id,
                    inner.network,
                    &cache,
                    &new_key,
                )?;
                inner.ripa2_key = Some(new_key);
            }
        }
        Ok(())
    }

    /// Zero the spend key IFF the UI is currently locked. Called after a grant revoke
    /// so a disarm while locked drops the hot key immediately instead of waiting for
    /// the next `lock()`. A no-op while unlocked (the key is legitimately in use).
    pub async fn clear_spend_key_if_locked(&self) {
        let mut inner = self.inner.write().await;
        if inner.is_locked {
            inner.spend_key = None;
        }
    }

    pub async fn lock(&self) {
        // Android: the background lock is meant to stop the scan loop (battery/data
        // while backgrounded), so fence it — the generation bump makes the loop exit
        // at its next checkpoint and `scan_fenced` lets the next light re-unlock
        // restart it from the saved height (finding #843). Desktop keeps the loop
        // alive across a soft lock, as before.
        #[cfg(target_os="android")]
        self.fence_scan_loop();
        // Save output cache before taking exclusive lock
        self.save_output_cache().await;

        // Read the grant ledger BEFORE the inner write lock so the lock order is
        // always (transfer_grants → inner) and can't deadlock. The spend key is
        // retained if EITHER retention source is active (see below).
        let grants_armed = self.transfer_grants.lock().await.any_armed();

        let mut inner = self.inner.write().await;

        // Save scan progress before locking. Only overwrite the shared `.vault`
        // file's `scan_height` on Mainnet so opening a wallet on Stagenet never
        // downgrades its persisted Mainnet cursor (Stagenet progress lives in
        // `<id>.stagenet.cache`).
        if inner.network == Network::Mainnet {
            if let (Some(identity_id), Some(password)) = (&inner.active_identity, &inner.password) {
                if let Some(spend_key) = &inner.spend_key {
                    let entropy_hex = hex::encode(<[u8; 32]>::from(**spend_key));
                    let wallet_data = WalletFileData {
                        seed_entropy: entropy_hex,
                        scan_height: inner.scan_height,
                        accounts: inner
                            .accounts
                            .iter()
                            .map(|a| AccountLabel {
                                index: a.index,
                                label: a.label.clone(),
                            })
                            .collect(),
                        subaddress_labels: inner
                            .subaddress_labels
                            .iter()
                            .map(|(account, idx, label)| storage::SubaddressLabel {
                                account: *account,
                                index: *idx,
                                label: label.clone(),
                            })
                            .collect(),
                        view_only: None,
                    };
                    let _ = storage::save_wallet(&inner.data_dir, identity_id, &wallet_data, password);
                }
            }
        }

        // Soft lock: zero ONLY the spend-capable secrets. Keep the view key,
        // scanner, and scanned outputs alive so the background sync keeps
        // progressing while the UI is locked — otherwise a long restore dies
        // on the auto-lock timer and can never finish unattended. Syncing only
        // needs the view key; spending requires re-unlock (which restores the
        // spend key). View-only data (balance/address) stays resident — the
        // same lock-survival tradeoff used on the desktop build.
        inner.is_locked = true;
        // Retain the spend key while EITHER the legacy vigil flag is set (via
        // set_vigil_hot) OR ≥1 transfer grant is armed, so an autonomous order can
        // dispatch unattended behind the lock. The two are independent retention
        // sources; the effective flag is their OR. mnemonic + password are always
        // zeroed regardless.
        if !self.vigil_hot.load(Ordering::SeqCst) && !grants_armed {
            inner.spend_key = None;
        }
        inner.mnemonic = None;
        inner.password = None;
        #[cfg(target_os = "android")]
        {
            inner.ripa2_key = None;
        }
        log::info!("Wallet soft-locked — spend key zeroed; view-only background sync continues");
    }

    /// Emergency duress zeroization: immediately fences any running scanner, clears
    /// `vigil_hot` and all `transfer_grants`, and unconditionally zeroes/drops ALL
    /// resident spend & view keys, passwords, mnemonics, outputs, and history in RAM
    /// WITHOUT flushing caches or vault metadata back to disk.
    pub async fn duress_zeroize(&self) {
        use zeroize::Zeroize;
        self.vigil_hot.store(false, Ordering::SeqCst);
        self.scanner_generation.fetch_add(1, Ordering::SeqCst);
        self.scan_fenced.store(true, Ordering::SeqCst);
        {
            let mut grants = self.transfer_grants.lock().await;
            grants.wipe_all();
        }
        let mut inner = self.inner.write().await;
        inner.is_locked = true;
        inner.view_only = false;
        inner.spend_key = None;
        inner.view_key = None;
        inner.view_pair = None;
        inner.scanner = None;
        if let Some(mut pw) = inner.password.take() {
            pw.zeroize();
        }
        if let Some(mut mn) = inner.mnemonic.take() {
            mn.zeroize();
        }
        inner.active_identity = None;
        inner.scan_height = 0;
        inner.spends_checked = None;
        inner.scanned_outputs.clear();
        inner.spent.clear();
        inner.frozen.clear();
        inner.sent.clear();
        inner.accounts.clear();
        inner.subaddress_next.clear();
        inner.subaddress_labels.clear();
        inner.pending_spends.clear();
        inner.pending_change.clear();
        inner.offline_staged.clear();
        inner.inflight_spends.clear();
        #[cfg(target_os = "android")]
        {
            inner.ripa2_key = None;
            inner.android_chain = None;
            inner.android_chain_verified = false;
        }
    }

    pub async fn get_accounts(&self) -> Vec<MoneroAccount> {
        self.inner.read().await.accounts.clone()
    }

    pub async fn get_sync_status(&self) -> SyncStatus {
        self.inner.read().await.sync_status.clone()
    }

    /// `update_sync_status` for a scanner of `generation`: applied only while that
    /// scanner is still current, checked under the write lock a rescan resets in —
    /// so a superseded scanner can never overwrite a rescan's height. False = stop.
    /// This is the ONLY way a scanner writes its height — there is deliberately no
    /// unchecked variant.
    pub async fn update_sync_status_for(&self, generation: u64, height: u64, daemon_height: u64) -> bool {
        let mut inner = self.inner.write().await;
        apply_sync_status_if_current(&self.scanner_generation, generation, &mut inner, height, daemon_height)
    }

    pub async fn get_scanner(&self) -> Option<Scanner> {
        self.inner.read().await.scanner.clone()
    }

    pub async fn get_scan_height(&self) -> u64 {
        self.inner.read().await.scan_height
    }

    /// Append scanned outputs, but only if `generation` is still the active
    /// scanner. Checking under the write lock makes the add atomic with
    /// rescan's reset: if a newer scanner (e.g. a rescan that just cleared
    /// scanned_outputs) has taken over, a stale scanner's outputs are dropped
    /// rather than re-appended on top of the fresh state (which would
    /// double-count the balance).
    pub async fn add_outputs(
        &self,
        outputs: Vec<WalletOutput>,
        height: u64,
        timestamp: u64,
        generation: u64,
    ) -> AddedOutputs {
        let mut inner = self.inner.write().await;
        let mut added = AddedOutputs::default();
        if self.scanner_generation.load(Ordering::SeqCst) != generation {
            return added;
        }
        let before = inner.subaddress_next.clone();
        // Dedupe by output id (txid:index). Re-scanning a block (e.g. a re-race or a
        // restart overlapping the same range) would otherwise add the same output
        // twice and inflate the balance. output_id is unique per real output.
        let mut existing: HashSet<OutputKey> = inner
            .scanned_outputs
            .iter()
            .map(|o| OutputKey::from_output(&o.output))
            .collect();
        for output in outputs {
            if existing.insert(OutputKey::from_output(&output)) {
                // The real change output just arrived — drop its optimistic credit
                // so the balance isn't double-counted (now counted via this output).
                inner
                    .pending_change
                    .remove(&hex::encode(output.transaction()));
                added.count += 1;
                added.amount = added.amount.saturating_add(output.commitment().amount);
                if let Some(s) = output.subaddress() {
                    note_used_index(&mut inner, s.account(), s.address());
                }
                inner.scanned_outputs.push(OwnedOutput {
                    output,
                    height,
                    timestamp,
                });
            }
        }
        // A newly used index moves its account's window (and possibly the account
        // window) further out: register just the new part on the shared scanner. The
        // scan loop re-scans the current batch when this happens (see scanner.rs).
        let growth = window_growth(&before, &inner.subaddress_next);
        if !growth.is_empty() {
            if let Some(scanner) = inner.scanner.as_mut() {
                register_indices(scanner, &growth);
            }
            added.grew = true;
        }
        added
    }

    pub async fn get_spend_key(&self) -> Option<Zeroizing<Scalar>> {
        self.inner.read().await.spend_key.clone()
    }

    pub async fn get_view_pair(&self) -> Option<ViewPair> {
        self.inner.read().await.view_pair.clone()
    }

    /// Return the private/public spend key pair that corresponds exactly to `target`.
    /// Supports the primary address and registered subaddresses; integrated/payment-ID
    /// addresses are refused because SIWR challenges bind to one exact profile address.
    pub async fn message_signing_key_for_address(
        &self,
        target: &MoneroAddress,
    ) -> Result<(curve25519_dalek::Scalar, curve25519_dalek::EdwardsPoint), String> {
        if target.payment_id().is_some() {
            return Err("Integrated addresses are not supported for message signing; use a primary address or subaddress".into());
        }

        let inner = self.inner.read().await;
        let spend_key = inner
            .spend_key
            .as_ref()
            .ok_or("Wallet is locked — unlock it to sign")?;
        let view_key = inner
            .view_key
            .as_ref()
            .ok_or("Wallet is locked — unlock it to sign")?;
        let view_pair = inner
            .view_pair
            .as_ref()
            .ok_or("Wallet is locked — unlock it to sign")?;

        let spend_sec: curve25519_dalek::Scalar = (**spend_key).into();
        let spend_pub = spend_sec * ED25519_BASEPOINT_POINT;

        if !target.is_subaddress() {
            if target.to_string() == view_pair.legacy_address(inner.network).to_string() {
                return Ok((spend_sec, spend_pub));
            }
            return Err("This wallet does not control the requested primary address".into());
        }

        let view_sec: curve25519_dalek::Scalar = (**view_key).into();
        for (&account, &next) in &inner.subaddress_next {
            let start = if account == 0 { 1 } else { 0 };
            for address in start..next {
                let Some(idx) = monero_address::SubaddressIndex::new(account, address) else {
                    continue;
                };
                if target.to_string() == view_pair.subaddress(inner.network, idx).to_string() {
                    let sub_sec = super::msg_sign::subaddress_spend_key(
                        &spend_sec, &view_sec, account, address,
                    );
                    let sub_pub = sub_sec * ED25519_BASEPOINT_POINT;
                    let target_spend: curve25519_dalek::EdwardsPoint = target.spend().into();
                    if sub_pub != target_spend {
                        return Err(
                            "Derived subaddress key did not match the requested address".into()
                        );
                    }
                    return Ok((sub_sec, sub_pub));
                }
            }
        }

        Err("This wallet does not control the requested subaddress; use an address from this wallet's Addresses tab".into())
    }

    pub async fn set_daemon_url(&self, url: &str) {
        self.inner.write().await.daemon_url = Some(url.to_string());
    }

    pub async fn get_daemon_url(&self) -> Option<String> {
        self.inner.read().await.daemon_url.clone()
    }

    /// Outputs that can be used as transaction inputs RIGHT NOW: unspent, unfrozen,
    /// NOT currently reserved in active non-expired `pending_spends` / `offline_staged`
    /// / `inflight_spends` (10-minute TTL), AND unlocked (past the 10-block
    /// coinbase/standard lock + any explicit timelock). `tip` is the current chain
    /// height. Auto-prunes expired or superseded staged entries when present.
    pub async fn get_spendable_outputs(&self, tip: u64) -> Vec<WalletOutput> {
        let now_unix = chrono::Utc::now().timestamp().max(0) as u64;
        let now_inst = std::time::Instant::now();
        if self.inner.read().await.has_stale_staged(now_inst) {
            return self
                .inner
                .write()
                .await
                .spendable_outputs_at(tip, now_unix, now_inst);
        }
        let inner = self.inner.read().await;
        let (reserved_ids, reserved_otks, reserved_kis) = inner.active_reserved_sets(now_inst);
        inner
            .scanned_outputs
            .iter()
            .filter(|o| {
                if inner.spent.contains_output(&o.output)
                    || inner.frozen.contains_output(&o.output)
                {
                    return false;
                }
                if !reserved_ids.is_empty() && reserved_ids.contains(&output_id(&o.output)) {
                    return false;
                }
                if reserved_otks.contains(&o.output.key().compress().to_bytes()) {
                    return false;
                }
                if !reserved_kis.is_empty() {
                    if let Some(sk) = inner.spend_key.as_ref() {
                        if reserved_kis.contains(&output_key_image(sk, &o.output)) {
                            return false;
                        }
                    }
                }
                let mature = tip >= o.height.saturating_add(10);
                let timelock_ok = match o.output.additional_timelock() {
                    monero_oxide::transaction::Timelock::None => true,
                    monero_oxide::transaction::Timelock::Block(b) => (tip as usize) >= b,
                    monero_oxide::transaction::Timelock::Time(t) => now_unix >= t,
                };
                mature && timelock_ok
            })
            .map(|o| o.output.clone())
            .collect()
    }

    /// Atomically reserve `ids` before an async `prepare_with_failover` call so two
    /// concurrent prepares cannot select overlapping inputs while decoy selection is in
    /// flight. Returns `Some(reservation_id)` if all `ids` were still unspent,
    /// unfrozen, and unreserved, or `None` if a concurrent prepare claimed one first.
    pub async fn try_reserve_inflight_outputs(&self, ids: &[String]) -> Option<u64> {
        let now_inst = std::time::Instant::now();
        let mut inner = self.inner.write().await;
        inner.prune_staged_at(now_inst);
        let (reserved_ids, _, _) = inner.active_reserved_sets(now_inst);
        if ids
            .iter()
            .any(|id| inner.spent.contains(id) || inner.frozen.contains(id) || reserved_ids.contains(id))
        {
            return None;
        }
        let res_id = self.next_reservation_id.fetch_add(1, Ordering::SeqCst);
        inner.inflight_spends.insert(res_id, (ids.to_vec(), now_inst));
        Some(res_id)
    }

    /// Release an in-flight UTXO reservation when `prepare_with_failover` fails.
    pub async fn release_inflight_outputs(&self, reservation_id: u64) {
        self.inner.write().await.inflight_spends.remove(&reservation_id);
    }

    /// Atomically promote an in-flight UTXO reservation into `pending_spends` under a
    /// single write lock so there is zero unreserved gap between prepare and stage.
    pub async fn promote_inflight_to_pending_spend(
        &self,
        reservation_id: u64,
        meta_key: String,
        ids: Vec<String>,
        sent: storage::SentTx,
    ) {
        let now_inst = std::time::Instant::now();
        let mut inner = self.inner.write().await;
        inner.inflight_spends.remove(&reservation_id);
        inner.prune_staged_at(now_inst);
        inner.pending_spends.insert(
            meta_key,
            StagedPendingSpend {
                ids,
                sent,
                staged_at: now_inst,
            },
        );
    }

    /// All owned outputs with their height and spent/frozen flags — for the
    /// coin-control list and for reconstructing incoming history.
    pub async fn list_owned(&self) -> Vec<(OwnedOutput, bool, bool)> {
        let inner = self.inner.read().await;
        inner
            .scanned_outputs
            .iter()
            .map(|o| {
                (
                    o.clone(),
                    inner.spent.contains_output(&o.output),
                    inner.frozen.contains_output(&o.output),
                )
            })
            .collect()
    }

    /// Broadcast-transaction log, for outgoing history.
    pub async fn get_sent(&self) -> Vec<storage::SentTx> {
        self.inner.read().await.sent.clone()
    }

    /// The stored tx secret key (hex) for a broadcast tx, if we have it.
    pub async fn get_tx_key(&self, txid: &str) -> Option<String> {
        self.inner
            .read()
            .await
            .sent
            .iter()
            .find(|s| s.tx_hash == txid && !s.tx_key.is_empty())
            .map(|s| s.tx_key.clone())
    }

    /// Daemon tip height (best-known), for confirmations / unlock checks.
    pub async fn tip_height(&self) -> u64 {
        self.inner.read().await.sync_status.daemon_height
    }

    /// Stage the spend a prepared tx will perform, keyed by a hash of its tx
    /// metadata. `sent` carries amount/fee/destinations; tx_hash/height/timestamp
    /// are filled at commit. Applied to the spent set only once broadcast succeeds;
    /// auto-expires after `PENDING_SPEND_TTL` (10 min).
    pub async fn stage_pending_spend(
        &self,
        meta_key: String,
        ids: Vec<String>,
        sent: storage::SentTx,
    ) {
        let now_inst = std::time::Instant::now();
        let mut inner = self.inner.write().await;
        inner.prune_staged_at(now_inst);
        inner.pending_spends.insert(
            meta_key,
            StagedPendingSpend {
                ids,
                sent,
                staged_at: now_inst,
            },
        );
    }

    /// Drop a staged spend WITHOUT committing — e.g. the user cancelled at the native
    /// confirmation, or broadcast failed permanently. Its inputs (never broadcast)
    /// return to the spendable balance immediately. Also clears any paired offline record.
    pub async fn discard_pending_spend(&self, meta_key: &str) {
        let mut inner = self.inner.write().await;
        inner.pending_spends.remove(meta_key);
        inner.offline_staged.remove(meta_key);
    }

    /// Read-only peek at a staged spend's BACKEND-authoritative (destinations, amount, fee),
    /// keyed by the tx-metadata hash. Used to build the native spend-confirm dialog from the
    /// record `prepare_transfer` staged — NEVER from renderer-supplied text — so a hostile
    /// renderer can't display address A while the prepared tx (tx_metadata) actually pays B.
    /// Amounts are atomic units. Expired entries (> `PENDING_SPEND_TTL`) return `None`.
    pub async fn peek_pending_spend(
        &self,
        meta_key: &str,
    ) -> Option<(Vec<(String, u64)>, u64, u64)> {
        let now_inst = std::time::Instant::now();
        let inner = self.inner.read().await;
        inner.pending_spends.get(meta_key).and_then(|entry| {
            (now_inst.saturating_duration_since(entry.staged_at) < PENDING_SPEND_TTL).then(|| {
                (
                    entry.sent.destinations.clone(),
                    entry.sent.amount,
                    entry.sent.fee,
                )
            })
        })
    }

    /// Commit a staged spend after a successful broadcast: mark its inputs spent,
    /// finalize the sent-log entry (tx_hash/height/timestamp), and persist. If no
    /// staged spend is found (e.g. app restarted mid-flow), a rescan reconciles.
    pub async fn commit_spend(&self, meta_key: &str, tx_hash: String, height: u64, timestamp: u64) {
        {
            let mut inner = self.inner.write().await;
            inner.commit_pending_spend(meta_key, tx_hash, height, timestamp);
        }
        self.save_output_cache().await;
    }

    /// Retain the offline-flow shape (input/output counts, change flag) for a
    /// staged spend, keyed by its tx-metadata hash. Consumed by
    /// `import_signed_transfer` to verify a returned envelope matches the
    /// exact transaction the hot side prepared — no renderer input is trusted.
    pub async fn stage_offline_meta(
        &self,
        meta_key: &str,
        meta: offline::StagedTransferMeta,
    ) {
        let now_inst = std::time::Instant::now();
        let input_otks = extract_signable_input_otks(&meta.unsigned_tx_hex);
        let mut inner = self.inner.write().await;
        inner.prune_staged_at(now_inst);
        inner.offline_staged.insert(
            meta_key.to_string(),
            StagedOfflineEntry {
                meta,
                input_otks,
                staged_at: now_inst,
            },
        );
    }

    /// Read-only peek at the staged offline-flow shape (returns `None` once expired).
    pub async fn peek_offline_meta(&self, meta_key: &str) -> Option<offline::StagedTransferMeta> {
        let now_inst = std::time::Instant::now();
        let inner = self.inner.read().await;
        inner.offline_staged.get(meta_key).and_then(|entry| {
            (now_inst.saturating_duration_since(entry.staged_at) < PENDING_SPEND_TTL)
                .then(|| entry.meta.clone())
        })
    }

    /// Drop the offline-flow shape when its staged spend is discarded/committed.
    pub async fn clear_offline_meta(&self, meta_key: &str) {
        self.inner.write().await.offline_staged.remove(meta_key);
    }

    /// Mark a set of output ids spent directly (used by sweep_all, which knows
    /// its inputs up-front). Records the sent entry and persists. When `credit_self`
    /// (the sweep destination is one of OUR OWN addresses — churn / vanish), the swept
    /// `amount` is credited optimistically as locked balance, keyed by tx_hash and
    /// pruned in add_outputs once the real output is scanned. Without this a churn
    /// drops the balance to ~0 between broadcast and the next scan — which reads as
    /// "funds lost" to the user even though they're in-flight to their own address.
    pub async fn mark_spent(&self, ids: Vec<String>, sent: storage::SentTx, credit_self: bool) {
        {
            let mut inner = self.inner.write().await;
            inner.mark_outputs_spent(ids, sent, credit_self);
        }
        self.save_output_cache().await;
    }

    /// Whether `addr` is one of THIS wallet's addresses (primary or any derived
    /// subaddress of any account) — i.e. a sweep to it returns the funds to us, so the
    /// swept amount should be credited optimistically rather than shown as gone.
    pub async fn is_own_address(&self, addr: &MoneroAddress) -> bool {
        let inner = self.inner.read().await;
        own_address_strings(&inner).contains(&addr.to_string())
    }

    /// "Whose address": where the OPEN wallet holds `addr` (None = not this wallet) with its
    /// account + subaddress labels, plus the open identity id. None while locked.
    pub async fn locate_in_open(&self, addr: &MoneroAddress) -> Option<(String, Option<super::owner::Located>)> {
        let inner = self.inner.read().await;
        let id = inner.active_identity.clone()?;
        let vp = inner.view_pair.as_ref()?;
        let view = inner.view_key.clone()?;
        let keys = super::owner::OwnerKeys { spend: vp.spend(), view };
        let spot = super::owner::locate(addr, &keys, &inner.subaddress_next, inner.network);
        let located = spot.map(|spot| {
            let account = super::owner::spot_account(&spot);
            super::owner::Located {
                account_label: account.and_then(|a| inner.accounts.iter().find(|x| x.index == a).map(|x| x.label.clone())),
                label: match spot {
                    super::owner::Spot::Sub { account, index } => inner
                        .subaddress_labels
                        .iter()
                        .find(|(a, i, _)| *a == account && *i == index)
                        .map(|(_, _, l)| l.clone()),
                    _ => None,
                },
                labels_read: true,
                spot,
            }
        });
        Some((id, located))
    }

    /// The open wallet's unlock password, for trying it on the OTHER vaults in memory
    /// (as "Sync all wallets" does). Never stored or returned to the UI.
    pub(crate) async fn retained_password(&self) -> Option<Zeroizing<String>> {
        self.inner.read().await.password.clone().map(Zeroizing::new)
    }

    /// Detect spent outputs by matching their key images against a set of input
    /// key images observed on-chain (collected from scanned blocks' transaction
    /// inputs). Marks any owned output whose key image appears as spent. Requires
    /// the private spend key; a view-only wallet returns 0 (can't compute key
    /// images, so can't detect spends). Returns the number newly marked spent.
    pub async fn mark_spent_by_inputs(&self, input_key_images: &HashSet<[u8; 32]>) -> usize {
        if input_key_images.is_empty() {
            return 0;
        }
        let mut inner = self.inner.write().await;
        let Some(spend_key) = inner.spend_key.clone() else {
            return 0;
        };
        let mut newly_spent = Vec::new();
        for o in &inner.scanned_outputs {
            if inner.spent.contains_output(&o.output) {
                continue;
            }
            if input_key_images.contains(&output_key_image(&spend_key, &o.output)) {
                newly_spent.push(OutputKey::from_output(&o.output));
            }
        }
        let count = newly_spent.len();
        for key in newly_spent {
            inner.spent.keys.insert(key);
        }
        count
    }

    /// Whether spend detection is possible (the private spend key is loaded).
    /// View-only / locked wallets return false.
    pub async fn can_detect_spends(&self) -> bool {
        self.inner.read().await.spend_key.is_some()
    }

    /// Detect spends from a batch and record them as outgoing ledger entries.
    /// `ki_to_tx` maps each on-chain input key image to (spending txid, height, block time).
    /// For every owned output whose key image appears, the output is marked spent
    /// and — grouped by spending tx — an outgoing `SentTx` is recorded so the ledger
    /// shows withdrawals (incl. those made in other wallets). The recorded amount is
    /// net of change received in the same tx. Dedupes against existing sent entries
    /// (e.g. our own broadcasts). Returns the number of outputs newly marked spent.
    ///
    /// The batch [from, to] it covers advances the spend marker (`spends_checked`) —
    /// only with the spend key present, checked under the same write lock as the
    /// recording, and for every batch (also those with nothing to record).
    pub async fn detect_and_record_spends(
        &self,
        ki_to_tx: &HashMap<[u8; 32], ([u8; 32], u64, u64)>,
        tip: u64,
        from: u64,
        to: u64,
        generation: u64,
    ) -> usize {
        let now = chrono::Utc::now().timestamp().max(0) as u64;
        let mut inner = self.inner.write().await;
        let current = self.scanner_generation.load(Ordering::SeqCst) == generation;
        let Some(sk) = inner.begin_spend_batch(from, to, current) else {
            return 0; // soft lock / view-only: these blocks stay unchecked for spends
        };
        if ki_to_tx.is_empty() {
            return 0;
        }

        // Group spent owned outputs by their spending tx: txid -> (gross, ids, height, block time).
        // NOTE: we do NOT skip outputs already in `spent`. The tip reconcile
        // (is_key_image_spent) marks inputs spent as soon as a tx hits the mempool —
        // before its block is scanned — but it can't record an outgoing ledger entry
        // (it only learns spent/unspent, not the txid). So a spend made in ANOTHER
        // client would drop the balance but never show as DISPATCHED. Recording here
        // regardless (deduped by txid via `existing`) closes that gap.
        let mut by_tx: HashMap<[u8; 32], (u64, Vec<String>, u64, u64, Option<u32>)> =
            HashMap::new();
        for o in &inner.scanned_outputs {
            let id = output_id(&o.output);
            if let Some((txid, height, block_ts)) = ki_to_tx.get(&output_key_image(&sk, &o.output)) {
                let acct = o.output.subaddress().map(|s| s.account()).unwrap_or(0);
                let e = by_tx
                    .entry(*txid)
                    .or_insert((0, Vec::new(), *height, *block_ts, Some(acct)));
                e.0 = e.0.saturating_add(o.output.commitment().amount);
                e.1.push(id);
                if e.4 != Some(acct) {
                    e.4 = None;
                }
            }
        }
        if by_tx.is_empty() {
            return 0;
        }

        // Sum of our outputs received in each tx (change), to net the sent amount.
        let mut received_by_tx: HashMap<String, u64> = HashMap::new();
        for o in &inner.scanned_outputs {
            let txh = hex::encode(o.output.transaction());
            *received_by_tx.entry(txh).or_insert(0) += o.output.commitment().amount;
        }

        let existing: HashSet<String> = inner.sent.iter().map(|s| s.tx_hash.clone()).collect();
        let mut to_mark: Vec<String> = Vec::new();
        let mut to_record: Vec<storage::SentTx> = Vec::new();
        for (txid, (gross, ids, height, block_ts, acct_opt)) in by_tx {
            let txid_hex = hex::encode(txid);
            let change = received_by_tx.get(&txid_hex).copied().unwrap_or(0);
            let net = gross.saturating_sub(change);
            // The spending block's header time. The anchor estimate (2 min per block
            // since July) ran ~15 h early by 2026-10-25 — blocks come a little faster.
            let timestamp = crate::commands::wallet::sent_time(block_ts, height, now);
            to_mark.extend(ids);
            if !existing.contains(&txid_hex) {
                to_record.push(storage::SentTx {
                    tx_hash: txid_hex,
                    amount: net,
                    fee: 0,
                    destinations: Vec::new(),
                    height,
                    timestamp,
                    tx_key: String::new(),
                    account: acct_opt.unwrap_or(0),
                });
            }
        }

        let mut newly = 0;
        for id in to_mark {
            if inner.spent.insert(id) {
                newly += 1;
            }
        }
        let recorded = to_record.len();
        for s in to_record {
            inner.sent.push(s);
        }
        // Report nonzero when we recorded a new outgoing entry even if nothing was
        // newly-marked-spent (the reconcile-pre-marked case) — so the scanner still
        // emits the balance + persists the sent log.
        newly.max(recorded)
    }

    /// (output_id, key_image_hex) for every currently-unspent owned output.
    /// Empty if there's no spend key (view-only). Used to ask the daemon which
    /// outputs are spent via `is_key_image_spent`.
    pub async fn unspent_key_images(&self) -> Vec<(String, String)> {
        let inner = self.inner.read().await;
        let Some(sk) = inner.spend_key.as_ref() else {
            return Vec::new();
        };
        inner
            .scanned_outputs
            .iter()
            .filter(|o| !inner.spent.contains_output(&o.output))
            .map(|o| {
                (
                    output_id(&o.output),
                    hex::encode(output_key_image(sk, &o.output)),
                )
            })
            .collect()
    }

    /// Mark the given output ids spent (from daemon reconciliation). Returns how
    /// many were newly inserted.
    pub async fn mark_ids_spent(&self, ids: &[String]) -> usize {
        let mut inner = self.inner.write().await;
        let mut n = 0;
        for id in ids {
            if inner.spent.insert(id.clone()) {
                n += 1;
            }
        }
        n
    }

    /// Diagnostic: for the first owned output, report whether the spend key derives
    /// the output key (x·G == P) plus a sample key image. Returns None if there's no
    /// spend key or no owned outputs yet.
    pub async fn first_output_kidiag(&self) -> Option<String> {
        let inner = self.inner.read().await;
        let spend_key = inner.spend_key.as_ref()?;
        let o = inner.scanned_outputs.first()?;
        let ki = output_key_image(spend_key, &o.output);
        let sane = output_key_image_sane(spend_key, &o.output);
        Some(format!(
            "owned={} sanity(xG==P)={} sample_ki={} sample_P={}",
            inner.scanned_outputs.len(),
            sane,
            hex::encode(ki),
            hex::encode(o.output.key().compress().to_bytes()),
        ))
    }

    pub async fn get_network(&self) -> Network {
        self.inner.read().await.network
    }

    /// Apply the config.json "network" selection (mainnet|stagenet|testnet) to the
    /// resident wallet so address derivation (subaddress generation,
    /// android_net address parsing, OpenAlias validation) follows the
    /// configured chain. An absent/unknown key keeps the constructor default.
    pub async fn apply_config_network(&self) {
        if let Some(net) = crate::wallet::scanner::config_network(&self.app) {
            let mut inner = self.inner.write().await;
            inner.network = match net {
                "stagenet" => Network::Stagenet,
                "testnet" => Network::Testnet,
                _ => Network::Mainnet,
            };
        }
    }

    /// Detect a Mainnet ↔ Stagenet ↔ Testnet config switch. When the network actually
    /// changed: flush the OLD network's output cache first, stop any running
    /// scanner, clear in-memory outputs/keys/scanner so state from the old
    /// chain can NEVER mix into the new chain, and flip `inner.network`.
    /// Returns `Some((prev, next))` when a switch occurred, `None` otherwise.
    pub async fn switch_network_if_changed(&self) -> Option<(Network, Network)> {
        let next = match crate::wallet::scanner::config_network(&self.app)? {
            "stagenet" => Network::Stagenet,
            "testnet" => Network::Testnet,
            _ => Network::Mainnet,
        };
        let prev = self.inner.read().await.network;
        if prev == next {
            return None;
        }
        // Flush the old chain's cache BEFORE changing `inner.network` or clearing state.
        self.save_output_cache().await;
        // Supersede any running scanner on the old chain.
        self.scanner_generation.fetch_add(1, Ordering::SeqCst);
        let mut inner = self.inner.write().await;
        inner.network = next;
        inner.is_locked = true;
        inner.spend_key = None;
        inner.view_key = None;
        inner.view_pair = None;
        inner.scanner = None;
        inner.mnemonic = None;
        inner.password = None;
        #[cfg(target_os = "android")]
        {
            inner.ripa2_key = None;
        }
        inner.active_identity = None;
        inner.scanned_outputs.clear();
        inner.spent.clear();
        inner.frozen.clear();
        inner.sent.clear();
        inner.pending_spends.clear();
        inner.pending_change.clear();
        inner.offline_staged.clear();
        inner.inflight_spends.clear();
        inner.scan_height = 0;
        inner.sync_status.status = "LOCKED".to_string();
        Some((prev, next))
    }

    pub async fn data_dir(&self) -> PathBuf {
        self.inner.read().await.data_dir.clone()
    }

    /// (active_identity, password) if a wallet is currently unlocked — lets
    /// settings changes reconcile the background sync pool without re-prompting.
    pub async fn active_session(&self) -> Option<(String, String)> {
        let inner = self.inner.read().await;
        match (&inner.active_identity, &inner.password) {
            (Some(id), Some(pw)) => Some((id.clone(), pw.clone())),
            _ => None,
        }
    }

    /// Derive the VIEW pair for another identity by decrypting its vault with
    /// `password` (view-only — no spend key retained). Used to start background
    /// sync of other wallets. Fails on wrong password.
    pub async fn derive_view_pair_for(
        &self,
        identity_id: &str,
        password: &str,
    ) -> Result<ViewPair, String> {
        Ok(self
            .derive_view_pair_and_parts_for(identity_id, password)
            .await?
            .0)
    }

    /// Like `derive_view_pair_for`, but also returns the raw watch-store parts:
    /// the compressed spend PUBLIC point and the view SECRET scalar bytes —
    /// exactly the two fields the `.watch` file persists (never spend material).
    /// One call = one Argon2 decrypt, so paths needing both don't pay twice.
    pub async fn derive_view_pair_and_parts_for(
        &self,
        identity_id: &str,
        password: &str,
    ) -> Result<(ViewPair, [u8; 32], Zeroizing<[u8; 32]>), String> {
        let data_dir = self.inner.read().await.data_dir.clone();
        let wallet_data = storage::load_wallet(&data_dir, identity_id, password)?;
        let entropy: [u8; 32] = hex::decode(&wallet_data.seed_entropy)
            .map_err(|e| format!("Invalid seed entropy: {}", e))?
            .try_into()
            .map_err(|_| "Seed entropy must be 32 bytes".to_string())?;
        let (spend_key, view_key) = keys::keys_from_entropy(&entropy)?;
        let dalek_scalar: curve25519_dalek::Scalar = (*spend_key).into();
        let spend_point = Point::from(&dalek_scalar * ED25519_BASEPOINT_POINT);
        let spend_pub = spend_point.compress().to_bytes();
        let view_sec = Zeroizing::new(<[u8; 32]>::from(*view_key));
        let vp = ViewPair::new(spend_point, view_key)
            .map_err(|e| format!("Failed to create ViewPair: {:?}", e))?;
        Ok((vp, spend_pub, view_sec))
    }

    /// Watch-store parts for the CURRENTLY-UNLOCKED wallet, from in-memory keys
    /// (no password re-entry): (identity_id, compressed spend PUBLIC point, view
    /// SECRET scalar bytes). None while locked. Lets the in-app consent flow
    /// persist the watch pair the moment the user opts in.
    pub async fn watch_parts_from_memory(&self) -> Option<(String, [u8; 32], Zeroizing<[u8; 32]>)> {
        let inner = self.inner.read().await;
        let id = inner.active_identity.clone()?;
        let vp = inner.view_pair.as_ref()?;
        let view_key = inner.view_key.as_ref()?;
        let spend_pub = vp.spend().compress().to_bytes();
        let view_sec = Zeroizing::new(<[u8; 32]>::from(**view_key));
        Some((id, spend_pub, view_sec))
    }

    /// Increment scanner generation — any running scanner with an older generation will stop.
    pub fn next_scanner_generation(&self) -> u64 {
        let gen = note_scanner_started(&self.scanner_generation, &self.scan_fenced);
        gen + 1
    }

    pub fn current_scanner_generation(&self) -> u64 {
        self.scanner_generation.load(Ordering::SeqCst)
    }

    /// True when the background scan loop was fenced by a lock (Android background
    /// lock) and no scanner start has happened since — i.e. the light re-unlock
    /// path must restart the loop instead of assuming it is still running.
    pub fn scan_loop_fenced(&self) -> bool {
        self.scan_fenced.load(Ordering::SeqCst)
    }

    /// Fence the scan loop: bump the generation (the running loop sees the mismatch
    /// at its next checkpoint and exits) and record that the loop is dead. Used by
    /// the Android background lock, where stopping the loop on `lock()` is intended
    /// but the resident `Scanner` would otherwise make `has_scanner()` claim a live
    /// sync that no longer exists (finding #843).
    #[cfg(target_os = "android")]
    fn fence_scan_loop(&self) {
        bump_and_fence(&self.scanner_generation, &self.scan_fenced);
    }

    /// Reset scan progress for a rescan and persist it before returning. The output
    /// cache is what unlock resumes from (see `resume_height`), so once this returns
    /// Ok a restart still rescans; Err means the rescan runs now but will not survive
    /// a restart before its first batch is saved (the caller tells the user). The
    /// scanner generation is bumped INSIDE the same write lock, so a batch the old
    /// scanner has in flight can no longer write its pre-rescan height back (see
    /// `update_sync_status_for`). Height 0 is stored as 1 — 0 means "no cache" to
    /// `resume_height`, and every height below the RingCT fork is skipped anyway.
    pub async fn reset_scan(&self, from_height: u64) -> Result<(), String> {
        self.reset_scan_in_memory(from_height.max(1)).await;
        self.save_output_cache_checked().await
    }

    async fn reset_scan_in_memory(&self, from_height: u64) {
        let mut inner = self.inner.write().await;
        self.next_scanner_generation();
        inner.scan_height = from_height;
        inner.reset_spends_checked(from_height);
        inner.scanned_outputs.clear();
        // Spent/pending are rebuilt by the rescan; frozen + sent are user/history
        // state and survive. This also clears any stale spent over-count.
        inner.spent.clear();
        inner.pending_spends.clear();
        inner.offline_staged.clear();
        inner.inflight_spends.clear();
        inner.pending_change.clear();
        inner.sync_status.status = "SYNCING".to_string();
        inner.sync_status.height = from_height;
        inner.sync_status.sync_percent = 0.0;
    }

    /// Derive the primary (legacy) address.
    pub async fn get_primary_address(&self) -> Option<String> {
        let inner = self.inner.read().await;
        inner
            .view_pair
            .as_ref()
            .map(|vp| vp.legacy_address(inner.network).to_string())
    }

    /// Create a new subaddress under `account_index` and register it with the scanner.
    /// Persists so it survives relaunch (else funds sent to it would be untracked).
    pub async fn create_subaddress(
        &self,
        account_index: u32,
        label: &str,
    ) -> Result<SubaddressInfo, String> {
        if label.chars().count() > MAX_LABEL_CHARS {
            return Err("Label too long".to_string());
        }
        let mut inner = self.inner.write().await;
        let net = inner.network;

        let view_pair = inner.view_pair.as_ref().ok_or("Wallet is locked")?;
        let idx = *inner.subaddress_next.get(&account_index).unwrap_or(&1);

        let sub_idx = monero_address::SubaddressIndex::new(account_index, idx)
            .ok_or("Invalid subaddress index")?;
        let address = view_pair.subaddress(net, sub_idx);

        // Persist FIRST (with the new label staged), and only register with the scanner
        // once disk agrees — otherwise a persist failure would leave in-memory ahead of
        // disk and, after restart, funds to this subaddress could go undetected.
        inner
            .subaddress_labels
            .push((account_index, idx, label.to_string()));
        inner.subaddress_next.insert(account_index, idx + 1);
        if let Err(e) = persist_meta(&inner) {
            inner.subaddress_labels.pop();
            inner.subaddress_next.insert(account_index, idx);
            return Err(format!("Could not save subaddress: {}", e));
        }
        if let Some(scanner) = inner.scanner.as_mut() {
            scanner.register_subaddress(sub_idx);
        }

        Ok(SubaddressInfo {
            index: idx,
            address: address.to_string(),
            label: label.to_string(),
            balance: "0".to_string(),
            unlocked_balance: "0".to_string(),
            is_used: false,
        })
    }

    /// Create a new account (next major index) and register its base subaddress (N,0)
    /// with the scanner so funds to it are detected. Persists. Returns the new account.
    pub async fn create_account(&self, label: &str) -> Result<MoneroAccount, String> {
        if label.chars().count() > MAX_LABEL_CHARS {
            return Err("Label too long".to_string());
        }
        let mut inner = self.inner.write().await;
        let net = inner.network;

        let view_pair = inner.view_pair.as_ref().ok_or("Wallet is locked")?;
        // Accounts are append-only in Monero; the next index is one past the highest.
        // .max(1) so we can never collide with the always-present account 0.
        let new_index = inner
            .accounts
            .iter()
            .map(|a| a.index)
            .max()
            .map(|m| m + 1)
            .unwrap_or(1)
            .max(1);
        let base_idx =
            monero_address::SubaddressIndex::new(new_index, 0).ok_or("Invalid account index")?;
        let base_address = view_pair.subaddress(net, base_idx).to_string();

        let account = MoneroAccount {
            index: new_index,
            label: label.to_string(),
            balance: "0".to_string(),
            unlocked_balance: "0".to_string(),
            base_address,
        };
        // Persist FIRST; only register the account's base subaddress with the scanner once
        // disk agrees (else a persist failure could hide funds sent to it after restart).
        inner.accounts.push(account.clone());
        inner.subaddress_next.entry(new_index).or_insert(1);
        if let Err(e) = persist_meta(&inner) {
            inner.accounts.pop();
            inner.subaddress_next.remove(&new_index);
            return Err(format!("Could not save account: {}", e));
        }
        if let Some(scanner) = inner.scanner.as_mut() {
            scanner.register_subaddress(base_idx);
        }
        Ok(account)
    }

    /// Rename an existing account and persist (rolling back the rename if persist fails).
    pub async fn rename_account(&self, index: u32, label: &str) -> Result<(), String> {
        if label.chars().count() > MAX_LABEL_CHARS {
            return Err("Label too long".to_string());
        }
        let mut inner = self.inner.write().await;
        let pos = inner
            .accounts
            .iter()
            .position(|a| a.index == index)
            .ok_or("Account not found")?;
        let previous = inner.accounts[pos].label.clone();
        inner.accounts[pos].label = label.to_string();
        if let Err(e) = persist_meta(&inner) {
            inner.accounts[pos].label = previous;
            return Err(format!("Could not save account: {}", e));
        }
        Ok(())
    }

    /// Get all subaddresses of `account_index` (base address at minor 0 + derived),
    /// each with its unspent balance so the Addresses tab shows where funds live.
    pub async fn get_subaddresses(&self, account_index: u32, tip: u64) -> Vec<SubaddressInfo> {
        let now = chrono::Utc::now().timestamp().max(0) as u64;
        let inner = self.inner.read().await;
        let view_pair = match inner.view_pair.as_ref() {
            Some(vp) => vp,
            None => return vec![],
        };
        let net = inner.network;

        // Sum unspent outputs per minor index WITHIN this account. Mirrors balances() for
        // the unlocked figure (skip frozen, require the 10-block lock + any timelock).
        // Outputs with no subaddress attribute to account 0 / minor 0.
        let mut totals: std::collections::HashMap<u32, (u64, u64)> =
            std::collections::HashMap::new();
        for o in &inner.scanned_outputs {
            if inner.spent.contains_output(&o.output) {
                continue;
            }
            let (acct, minor) = match o.output.subaddress() {
                Some(s) => (s.account() as u32, s.address() as u32),
                None => (0, 0),
            };
            if acct != account_index {
                continue;
            }
            let amt = o.output.commitment().amount;
            let entry = totals.entry(minor).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(amt);
            let mature = tip >= o.height.saturating_add(10);
            let timelock_ok = match o.output.additional_timelock() {
                monero_oxide::transaction::Timelock::None => true,
                monero_oxide::transaction::Timelock::Block(b) => (tip as usize) >= b,
                monero_oxide::transaction::Timelock::Time(t) => now >= t,
            };
            if !inner.frozen.contains_output(&o.output) && mature && timelock_ok {
                entry.1 = entry.1.saturating_add(amt);
            }
        }

        let mut result = vec![];

        // Minor 0 = the account's base address (legacy main for account 0; subaddress
        // (N,0) otherwise).
        let base_address = if account_index == 0 {
            view_pair.legacy_address(net).to_string()
        } else {
            match monero_address::SubaddressIndex::new(account_index, 0) {
                Some(idx) => view_pair.subaddress(net, idx).to_string(),
                None => return result,
            }
        };
        let (b0, u0) = totals.get(&0u32).copied().unwrap_or((0, 0));
        result.push(SubaddressInfo {
            index: 0,
            address: base_address,
            label: if account_index == 0 {
                "Primary".to_string()
            } else {
                "Base".to_string()
            },
            balance: b0.to_string(),
            unlocked_balance: u0.to_string(),
            is_used: true,
        });

        // Derived subaddresses of this account.
        let next = *inner.subaddress_next.get(&account_index).unwrap_or(&1);
        for i in 1..next {
            if let Some(sub_idx) = monero_address::SubaddressIndex::new(account_index, i) {
                let address = view_pair.subaddress(net, sub_idx);
                let label = inner
                    .subaddress_labels
                    .iter()
                    .find(|(a, idx, _)| *a == account_index && *idx == i)
                    .map(|(_, _, l)| l.clone())
                    .unwrap_or_else(|| format!("Subaddress #{}", i));

                let (b, u) = totals.get(&i).copied().unwrap_or((0, 0));
                result.push(SubaddressInfo {
                    index: i,
                    address: address.to_string(),
                    label,
                    balance: b.to_string(),
                    unlocked_balance: u.to_string(),
                    is_used: b > 0,
                });
            }
        }

        result
    }

    /// Set a label for a subaddress.
    /// Persist scanned outputs to disk cache.
    pub async fn save_output_cache(&self) {
        if self.inner.read().await.active_identity.is_none() {
            return; // nothing to save — not an error here
        }
        if let Err(e) = self.save_output_cache_checked().await {
            log::warn!("Failed to save output cache: {}", e);
        }
    }

    /// `save_output_cache`, reporting a failure instead of only logging it.
    /// Snapshots under the read lock, drops it immediately, and performs encryption
    /// + atomic fsync inside `tokio::task::spawn_blocking` (reusing the cached
    /// Argon2id `Ripa2Key` on Android) so Tokio async workers are never blocked.
    pub async fn save_output_cache_checked(&self) -> Result<(), String> {
        #[cfg(target_os = "android")]
        let (data_dir, identity_id, network, cache, ripa2_key, fallback_pw) = {
            let inner = self.inner.read().await;
            let Some(identity_id) = inner.active_identity.clone() else {
                return Err("no active wallet".to_string());
            };
            let key = inner.ripa2_key.clone();
            let pw = if key.is_none() {
                Some(
                    inner
                        .password
                        .clone()
                        .ok_or_else(|| "Android cache is locked".to_string())?,
                )
            } else {
                None
            };
            (
                inner.data_dir.clone(),
                identity_id,
                inner.network,
                inner.cache_snapshot(),
                key,
                pw,
            )
        };
        #[cfg(not(target_os = "android"))]
        let (data_dir, identity_id, network, cache) = {
            let inner = self.inner.read().await;
            let Some(identity_id) = inner.active_identity.clone() else {
                return Err("no active wallet".to_string());
            };
            (
                inner.data_dir.clone(),
                identity_id,
                inner.network,
                inner.cache_snapshot(),
            )
        };

        let out_count = cache.outputs.len();
        let scan_height = cache.scan_height;

        #[cfg(not(target_os = "android"))]
        tokio::task::spawn_blocking(move || {
            storage::save_output_cache_for_network(&data_dir, &identity_id, network, &cache)
        })
        .await
        .map_err(|_| "Output cache save worker failed".to_string())??;

        #[cfg(target_os = "android")]
        {
            let derived_key = tokio::task::spawn_blocking(move || -> Result<Option<storage::Ripa2Key>, String> {
                match ripa2_key {
                    Some(k) => {
                        storage::android_save_cache_for_network_with_key(
                            &data_dir,
                            &identity_id,
                            network,
                            &cache,
                            &k,
                        )?;
                        Ok(None)
                    }
                    None => {
                        let pw = fallback_pw.ok_or_else(|| "Android cache is locked".to_string())?;
                        let k = storage::Ripa2Key::derive_new(&pw);
                        storage::android_save_cache_for_network_with_key(
                            &data_dir,
                            &identity_id,
                            network,
                            &cache,
                            &k,
                        )?;
                        Ok(Some(k))
                    }
                }
            })
            .await
            .map_err(|_| "Output cache save worker failed".to_string())??;
            if let Some(k) = derived_key {
                let mut inner = self.inner.write().await;
                if inner.ripa2_key.is_none() && inner.password.is_some() {
                    inner.ripa2_key = Some(k);
                }
            }
        }

        log::info!(
            "Output cache saved: {} outputs at height {}",
            out_count,
            scan_height
        );
        Ok(())
    }

    pub async fn set_subaddress_label(&self, account: u32, index: u32, label: &str) {
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner
            .subaddress_labels
            .iter_mut()
            .find(|(a, idx, _)| *a == account && *idx == index)
        {
            entry.2 = label.to_string();
        } else {
            inner
                .subaddress_labels
                .push((account, index, label.to_string()));
        }
        // A label is cosmetic and re-editable, so best-effort persistence is fine here
        // (unlike the irreversible create_* ops, which roll back on persist failure).
        if let Err(e) = persist_meta(&inner) {
            log::warn!("Failed to persist subaddress label: {}", e);
        }
    }

    /// Compute total balance from scanned outputs (in atomic units / piconero).
    pub async fn compute_balance(&self) -> u64 {
        let inner = self.inner.read().await;
        inner
            .scanned_outputs
            .iter()
            .filter(|o| !inner.spent.contains_output(&o.output))
            .map(|o| o.output.commitment().amount)
            .sum()
    }

    /// (total, unlocked) atomic balances over unspent outputs. `total` excludes
    /// spent; `unlocked` additionally excludes frozen and immature outputs (the
    /// standard 10-block lock plus any explicit timelock). `tip` is the current
    /// chain height. Amounts are atomic piconero.
    pub async fn balances(&self, tip: u64) -> (u64, u64) {
        let now = chrono::Utc::now().timestamp().max(0) as u64;
        let inner = self.inner.read().await;
        let mut total = 0u64;
        let mut unlocked = 0u64;
        for o in &inner.scanned_outputs {
            if inner.spent.contains_output(&o.output) {
                continue;
            }
            let amt = o.output.commitment().amount;
            total = total.saturating_add(amt);
            if inner.frozen.contains_output(&o.output) {
                continue;
            }
            let mature = tip >= o.height.saturating_add(10);
            let timelock_ok = match o.output.additional_timelock() {
                monero_oxide::transaction::Timelock::None => true,
                monero_oxide::transaction::Timelock::Block(b) => (tip as usize) >= b,
                monero_oxide::transaction::Timelock::Time(t) => now >= t,
            };
            if mature && timelock_ok {
                unlocked = unlocked.saturating_add(amt);
            }
        }
        // Add optimistically-credited change (from sends whose change output isn't
        // scanned yet). It's locked, so it counts toward TOTAL but not unlocked.
        let pending: u64 = inner.pending_change.values().map(|(_, amt)| *amt).sum();
        (total.saturating_add(pending), unlocked)
    }

    /// (total, unlocked) atomic balances for a SINGLE account — same rules as `balances`,
    /// restricted to outputs whose subaddress major index is `account_index` (outputs
    /// with no subaddress attribute to account 0). Optimistic pending change is credited
    /// to the spending account (`sent.account`). The sum over all accounts equals the
    /// wallet-wide `balances`, so no funds are lost or double-counted.
    pub async fn balances_for_account(&self, account_index: u32, tip: u64) -> (u64, u64) {
        let now = chrono::Utc::now().timestamp().max(0) as u64;
        let inner = self.inner.read().await;
        inner.balances_for_account_at(account_index, tip, now)
    }

    /// Format piconero to XMR string.
    pub fn format_xmr(atomic: u64) -> String {
        let whole = atomic / 1_000_000_000_000;
        let frac = atomic % 1_000_000_000_000;
        format!("{}.{:012}", whole, frac)
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }

    /// Get the number of scanned outputs.
    pub async fn output_count(&self) -> usize {
        self.inner.read().await.scanned_outputs.len()
    }
}

#[cfg(test)]
mod key_reveal_tests {
    use super::*;

    fn full_vault() -> (String, Zeroizing<Scalar>, Zeroizing<Scalar>, ViewPair) {
        let seed = monero_seed::Seed::new(&mut rand::thread_rng(), monero_seed::Language::English);
        let phrase = (*seed.to_string()).clone();
        let (spend_key, view_key) = keys::keys_from_entropy(&seed.entropy()).unwrap();
        let dalek: curve25519_dalek::Scalar = (*spend_key).into();
        let spend_point = Point::from(&dalek * ED25519_BASEPOINT_POINT);
        let view_pair = ViewPair::new(spend_point, view_key.clone()).unwrap();
        (phrase, spend_key, view_key, view_pair)
    }

    // The refactor must not drift the reveal: the shared helper yields exactly the
    // phrase the old inline `get_mnemonic` body produced, which is the source seed.
    #[test]
    fn mnemonic_helper_matches_legacy_inline_derivation_and_source_seed() {
        let (phrase, spend_key, _, _) = full_vault();
        let legacy = {
            let entropy: [u8; 32] = <[u8; 32]>::from(*spend_key);
            let seed = monero_seed::Seed::from_entropy(
                monero_seed::Language::English,
                Zeroizing::new(entropy),
            )
            .unwrap();
            (*seed.to_string()).clone()
        };
        let helper = mnemonic_from_spend_key(&spend_key).unwrap();
        assert_eq!(helper, legacy);
        assert_eq!(helper, phrase);
    }

    #[test]
    fn full_vault_keys_are_consistent_with_each_other() {
        let (phrase, spend_key, view_key, view_pair) = full_vault();
        let k = keys_from_parts(&view_pair, &view_key, Some(&spend_key), false, Network::Mainnet, 3_000_000).unwrap();
        assert_eq!(k.mnemonic.as_deref(), Some(phrase.as_str()));
        assert!(!k.view_only);
        assert_eq!(k.network, "mainnet");
        assert_eq!(k.restore_height, 3_000_000);
        for h in [&k.public_spend_key, &k.public_view_key, &k.private_view_key] {
            assert_eq!(h.len(), 64, "{h}");
        }
        let sk_hex = k.private_spend_key.clone().unwrap();
        assert_eq!(sk_hex.len(), 64);
        // Private keys re-derive to the published public points.
        let sk: [u8; 32] = hex::decode(&sk_hex).unwrap().try_into().unwrap();
        let (sk2, vk2) = keys::keys_from_entropy(&sk).unwrap();
        assert_eq!(hex::encode(<[u8; 32]>::from(*vk2)), k.private_view_key, "view = H(spend) must hold");
        let sk_dalek: curve25519_dalek::Scalar = (*sk2).into();
        let vk_dalek: curve25519_dalek::Scalar = (*vk2).into();
        assert_eq!(hex::encode((&sk_dalek * ED25519_BASEPOINT_POINT).compress().to_bytes()), k.public_spend_key);
        assert_eq!(hex::encode((&vk_dalek * ED25519_BASEPOINT_POINT).compress().to_bytes()), k.public_view_key);
        // The primary address is the one that carries exactly these two public keys.
        assert_eq!(k.address, view_pair.legacy_address(Network::Mainnet).to_string());
        assert!(k.address.starts_with('4'));
    }

    #[test]
    fn resume_height_trusts_the_cache_even_without_outputs() {
        use super::resume_height;
        // Ticket #8175618389: file 3,093,610, rescan from 3,755,000 found no outputs → resume there.
        assert_eq!(resume_height(3_093_610, 3_760_000), 3_760_000);
        // No cache yet → the file.
        assert_eq!(resume_height(3_093_610, 0), 3_093_610);
        // New-wallet sentinel in the file: a scanned cache wins; no cache keeps the sentinel.
        assert_eq!(resume_height(u64::MAX, 3_787_000), 3_787_000);
        assert_eq!(resume_height(u64::MAX, 0), u64::MAX);
        // A sentinel never leaks out of the cache.
        assert_eq!(resume_height(3_093_610, u64::MAX), 3_093_610);
        // The cache is the latest word — including a rescan to a LOWER height than the file.
        assert_eq!(resume_height(3_800_000, 3_600_000), 3_600_000);
        // A rescan "from 0" is stored as 1 (reset_scan), which is a real cache height.
        assert_eq!(resume_height(3_800_000, 1), 1);
    }

    #[test]
    fn a_fresh_restore_watches_wallet2s_window() {
        use super::{lookahead_indices, ACCOUNT_LOOKAHEAD, SUBADDRESS_LOOKAHEAD};
        use std::collections::{HashMap, HashSet};
        let w: HashSet<(u32, u32)> = lookahead_indices(&HashMap::from([(0u32, 1u32)])).into_iter().collect();
        // Accounts 0..=50, each with indices up to 200; account 0 skips its primary (0,0).
        assert!(!w.contains(&(0, 0)));
        assert!(w.contains(&(0, 1)) && w.contains(&(0, SUBADDRESS_LOOKAHEAD)) && !w.contains(&(0, SUBADDRESS_LOOKAHEAD + 1)));
        assert!(w.contains(&(1, 0)) && w.contains(&(ACCOUNT_LOOKAHEAD, SUBADDRESS_LOOKAHEAD)));
        assert!(!w.contains(&(ACCOUNT_LOOKAHEAD + 1, 0)));
        assert_eq!(w.len() as u32, (ACCOUNT_LOOKAHEAD + 1) * (SUBADDRESS_LOOKAHEAD + 1) - 1);
        // The research case: funds in account 1 and at account-0 subaddress #150 are watched.
        assert!(w.contains(&(1, 0)) && w.contains(&(0, 150)));
    }

    #[test]
    fn a_used_index_moves_the_window_and_only_the_new_part_is_registered() {
        use super::{bump_next, lookahead_indices, window_growth, ACCOUNT_LOOKAHEAD, SUBADDRESS_LOOKAHEAD};
        use std::collections::HashMap;
        let before = HashMap::from([(0u32, 1u32)]);
        let mut next = before.clone();
        // An output at (0, 150): the window for account 0 now reaches 150 + 200.
        assert!(bump_next(&mut next, 0, 150));
        let grow = window_growth(&before, &next);
        assert_eq!(grow.len() as u32, 150);
        assert!(grow.iter().all(|&(a, i)| a == 0 && i > SUBADDRESS_LOOKAHEAD && i <= 150 + SUBADDRESS_LOOKAHEAD));
        // A lower index changes nothing.
        assert!(!bump_next(&mut next, 0, 3));
        // A higher index inside the same step moves the high-water mark but not the window.
        let before_step = next.clone();
        assert!(bump_next(&mut next, 0, 149) == false && bump_next(&mut next, 0, 150) == false);
        let mut n2 = before_step.clone();
        assert!(bump_next(&mut n2, 0, 160));       // 160 → rounds to 200 → window 400
        assert_eq!(window_growth(&before_step, &n2).len(), 50);
        let mut n3 = n2.clone();
        assert!(bump_next(&mut n3, 0, 170));       // same step: no new indices to watch
        assert!(window_growth(&n2, &n3).is_empty());
        // An output in account 7 pushes the account window to 7 + 50.
        let before = next.clone();
        assert!(bump_next(&mut next, 7, 0));
        let grow = window_growth(&before, &next);
        assert!(grow.iter().all(|&(a, _)| a > ACCOUNT_LOOKAHEAD && a <= 7 + ACCOUNT_LOOKAHEAD));
        assert!(lookahead_indices(&next).contains(&(7 + ACCOUNT_LOOKAHEAD, 0)));
        assert!(window_growth(&next, &next).is_empty());
    }

    #[test]
    fn accounts_found_by_lookahead_are_listed() {
        use super::{note_used_index, WalletInner};
        let mut inner = WalletInner::empty(std::path::PathBuf::from("."));
        note_used_index(&mut inner, 0, 120);
        note_used_index(&mut inner, 3, 9);
        note_used_index(&mut inner, 3, 2);
        let idx: Vec<u32> = inner.accounts.iter().map(|a| a.index).collect();
        assert_eq!(idx, vec![0, 3]);   // account 0 is listed too when the wallet had none
        assert_eq!(inner.accounts[1].label, "Account #3");
        assert_eq!(inner.subaddress_next.get(&0), Some(&121));
        assert_eq!(inner.subaddress_next.get(&3), Some(&10));
    }

    #[test]
    fn a_superseded_scanner_cannot_write_its_height() {
        use super::{apply_sync_status_if_current, WalletInner};
        use std::sync::atomic::{AtomicU64, Ordering};
        let generation = AtomicU64::new(7);
        let mut inner = WalletInner::empty(std::path::PathBuf::from("."));
        // The current scanner's batch lands.
        assert!(apply_sync_status_if_current(&generation, 7, &mut inner, 3_790_000, 3_790_100));
        assert_eq!(inner.scan_height, 3_790_000);
        // A rescan resets to a lower height and bumps the generation (as reset_scan does).
        generation.fetch_add(1, Ordering::SeqCst);
        inner.scan_height = 3_600_000;
        // The old scanner's in-flight batch is refused and changes nothing.
        assert!(!apply_sync_status_if_current(&generation, 7, &mut inner, 3_790_050, 3_790_100));
        assert_eq!(inner.scan_height, 3_600_000);
        assert!(apply_sync_status_if_current(&generation, 8, &mut inner, 3_600_100, 3_790_100));
        assert_eq!(inner.scan_height, 3_600_100);
    }

    /// Finding #843: the Android background lock fences the scan loop while the
    /// resident Scanner keeps has_scanner() true; the light re-unlock path must
    /// see the fence and restart the loop — and the restart must clear it so the
    /// next unlock doesn't double-start.
    #[test]
    fn background_lock_fence_survives_until_the_next_scanner_start_clears_it() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let generation = AtomicU64::new(5);
        let fenced = AtomicBool::new(false);

        // nativeBackgroundLock → ws.lock(): loop fenced, generation bumped so the
        // running loop exits ("🛑 Scan loop stopped (superseded)").
        bump_and_fence(&generation, &fenced);
        assert!(fenced.load(Ordering::SeqCst));
        assert_eq!(generation.load(Ordering::SeqCst), 6);

        // Re-unlock via the LIGHT path (open_wallet): the fence is still set, so
        // open_wallet must restart BlockScanner instead of logging "background sync
        // continued" over a dead loop.
        assert!(fenced.load(Ordering::SeqCst));

        // BlockScanner::start (restart): generation bumps AND the fence clears —
        // the replacement loop is now the current one, so a later unlock takes the
        // no-restart branch (no double-start).
        let new_gen = note_scanner_started(&generation, &fenced);
        assert!(!fenced.load(Ordering::SeqCst));
        // fetch_add semantics: returns the PREVIOUS value, so the new current
        // generation (what next_scanner_generation hands to the loop) is new_gen+1.
        assert_eq!(new_gen + 1, 7);

        // A second lock after that re-fences exactly the same way (idempotent cycle).
        bump_and_fence(&generation, &fenced);
        assert!(fenced.load(Ordering::SeqCst));
        assert_eq!(generation.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn watch_only_vault_reveals_view_keys_but_no_seed_or_spend_key() {
        let (_, spend_key, view_key, view_pair) = full_vault();
        let k = keys_from_parts(&view_pair, &view_key, None, true, Network::Mainnet, u64::MAX).unwrap();
        assert!(k.view_only);
        assert!(k.private_spend_key.is_none());
        assert!(k.mnemonic.is_none());
        assert_eq!(k.restore_height, 0, "u64::MAX sentinel is not a user-facing height");
        assert_eq!(k.private_view_key, hex::encode(<[u8; 32]>::from(*view_key)));
        // Even if a spend key were somehow resident, view_only wins and nothing leaks.
        let k2 = keys_from_parts(&view_pair, &view_key, Some(&spend_key), true, Network::Mainnet, 0).unwrap();
        assert!(k2.private_spend_key.is_none() && k2.mnemonic.is_none());
    }
}

#[cfg(test)]
mod spend_marker_tests {
    use super::*;

    const H: u64 = 3_789_000;

    fn inner(with_key: bool, view_only: bool) -> WalletInner {
        let mut w = WalletInner::empty(PathBuf::from("."));
        w.view_only = view_only;
        if with_key {
            w.spend_key = Some(Zeroizing::new(Scalar::from(curve25519_dalek::Scalar::from(7u64))));
        }
        w
    }

    #[test]
    fn resume_catches_up_only_on_a_lagging_marker() {
        assert_eq!(resume_with_spends(H + 500, Some(H)), H); // the pool / soft lock scanned past
        assert_eq!(resume_with_spends(H + 500, None), H + 500); // legacy cache: unknown, no catch-up
        assert_eq!(resume_with_spends(H, Some(H)), H);
        assert_eq!(resume_with_spends(H, Some(H + 9)), H); // marker ahead → the scan height
        assert_eq!(resume_with_spends(u64::MAX, Some(H)), u64::MAX); // new-wallet sentinel
        assert_eq!(resume_with_spends(0, Some(H)), 0);
        assert_eq!(resume_with_spends(H, Some(5)), H); // below the RingCT floor → ignored
    }

    #[test]
    fn every_keyed_batch_advances_the_marker_contiguously() {
        let mut w = inner(true, false);
        w.spends_checked = Some(H);
        // An ordinary batch with nothing of ours spent still counts as checked.
        assert!(w.begin_spend_batch(H, H + 99, true).is_some());
        assert_eq!(w.spends_checked, Some(H + 100));
        // A re-scan (cursor revisit) of the same batch doesn't move it back.
        w.begin_spend_batch(H, H + 99, true);
        assert_eq!(w.spends_checked, Some(H + 100));
        // A batch past a gap leaves it (those blocks were never checked).
        w.begin_spend_batch(H + 200, H + 299, true);
        assert_eq!(w.spends_checked, Some(H + 100));
        // A superseded scanner's batch neither counts nor gets to record spends.
        assert!(w.begin_spend_batch(H + 100, H + 199, false).is_none());
        assert_eq!(w.spends_checked, Some(H + 100));
    }

    #[test]
    fn without_the_spend_key_nothing_is_checked() {
        // Soft lock: the scanner keeps going with the view key only.
        let mut w = inner(false, false);
        w.spends_checked = Some(H);
        assert!(w.begin_spend_batch(H, H + 99, true).is_none());
        assert_eq!(w.spends_checked, Some(H));
    }

    #[test]
    fn saves_read_the_marker_and_never_move_it() {
        let mut w = inner(true, false);
        w.scan_height = H + 500; // the scan ran ahead without the key
        w.spends_checked = Some(H);
        w.spent.insert("ab:0".into()); // as the tip reconcile / mark_spent would
        let c = w.cache_snapshot();
        assert_eq!((c.scan_height, c.spends_checked_height), (H + 500, Some(H)));
        assert_eq!(w.spends_checked, Some(H));
    }

    #[test]
    fn a_rescan_rechecks_from_its_height_up_or_down() {
        let mut w = inner(true, false);
        w.spends_checked = Some(H);
        w.reset_spends_checked(H + 1_000); // higher: the marker follows, else it'd stall behind
        assert_eq!(w.spends_checked, Some(H + 1_000));
        w.reset_spends_checked(H - 1_000);
        assert_eq!(w.spends_checked, Some(H - 1_000));
        let mut legacy = inner(true, false);
        legacy.reset_spends_checked(H);
        assert_eq!(legacy.spends_checked, Some(H));
        // View-only wallets keep the loaded marker: they never detect spends.
        let mut vo = inner(false, true);
        vo.spends_checked = Some(H);
        vo.reset_spends_checked(H + 1_000);
        assert_eq!(vo.spends_checked, Some(H));
    }

    #[test]
    fn the_cache_field_is_optional_on_disk() {
        let legacy: storage::OutputCache =
            serde_json::from_str(r#"{"scan_height":42,"outputs":[]}"#).unwrap();
        assert_eq!(legacy.spends_checked_height, None);
        let c = storage::OutputCache { scan_height: 9, spends_checked_height: Some(H), ..Default::default() };
        let back: storage::OutputCache = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
        assert_eq!(back.spends_checked_height, Some(H));
    }

    #[test]
    fn commit_and_sweep_record_sent_account_and_scope_pending_change() {
        use monero_oxide::ed25519::Commitment;

        fn make_owned(tx_byte: u8, amount: u64, subaddress: Option<(u32, u32)>) -> OwnedOutput {
            let key = Point::from(
                &curve25519_dalek::Scalar::from(u64::from(tx_byte) + 10) * ED25519_BASEPOINT_POINT,
            );
            let offset = Scalar::from(curve25519_dalek::Scalar::from(1u64));
            let commitment = Commitment::new(offset, amount);
            let mut buf = Vec::new();
            buf.extend_from_slice(&[tx_byte; 32]);
            buf.extend_from_slice(&0u64.to_le_bytes());
            buf.extend_from_slice(&100u64.to_le_bytes());
            buf.extend_from_slice(&key.compress().to_bytes());
            offset.write(&mut buf).unwrap();
            commitment.write(&mut buf).unwrap();
            buf.push(0); // Timelock::None
            match subaddress {
                Some((acct, minor)) => {
                    buf.push(1);
                    buf.extend_from_slice(&acct.to_le_bytes());
                    buf.extend_from_slice(&minor.to_le_bytes());
                }
                None => buf.push(0),
            }
            buf.push(0);
            buf.push(0);
            let output = WalletOutput::read(&mut buf.as_slice()).unwrap();
            OwnedOutput {
                output,
                height: 100,
                timestamp: 1_700_000_000,
            }
        }

        let mut w = WalletInner::empty(PathBuf::from("."));
        let out_acct0 = make_owned(1, 5_000_000_000_000, None);
        let out_acct2 = make_owned(2, 3_000_000_000_000, Some((2, 1)));
        let out_acct2_sweep = make_owned(3, 1_000_000_000_000, Some((2, 2)));
        let id2 = output_id(&out_acct2.output);
        let id2_sweep = output_id(&out_acct2_sweep.output);
        w.scanned_outputs = vec![out_acct0, out_acct2, out_acct2_sweep];

        // Stage and commit a transfer from account 2 (input 3 XMR, send 1 XMR, fee 0.01 XMR -> 1.99 XMR change).
        w.pending_spends.insert(
            "meta-acct2".to_string(),
            StagedPendingSpend {
                ids: vec![id2.clone()],
                sent: storage::SentTx {
                    tx_hash: String::new(),
                    amount: 1_000_000_000_000,
                    fee: 10_000_000_000,
                    destinations: vec![("4Dest".to_string(), 1_000_000_000_000)],
                    height: 0,
                    timestamp: 0,
                    tx_key: "txkey2".to_string(),
                    account: 2,
                },
                staged_at: std::time::Instant::now(),
            },
        );
        w.commit_pending_spend("meta-acct2", "deadbeef".to_string(), 250, 1_700_001_000);

        assert_eq!(w.sent.len(), 1);
        assert_eq!(w.sent[0].account, 2);
        assert_eq!(w.sent[0].tx_hash, "deadbeef");
        assert!(w.spent.contains(&id2));

        // Account 0 balance must NOT receive account 2's optimistic pending change.
        assert_eq!(w.balances_for_account_at(0, 250, 1_700_001_000), (5_000_000_000_000, 5_000_000_000_000));
        // Account 2 has 1 XMR unlocked remaining + 1.99 XMR optimistic pending change = 2.99 XMR total.
        assert_eq!(w.balances_for_account_at(2, 250, 1_700_001_000), (2_990_000_000_000, 1_000_000_000_000));

        // Record a sweep on account 2.
        w.mark_outputs_spent(
            vec![id2_sweep.clone()],
            storage::SentTx {
                tx_hash: "cafebabe".to_string(),
                amount: 990_000_000_000,
                fee: 10_000_000_000,
                destinations: vec![("4SweepDest".to_string(), 990_000_000_000)],
                height: 251,
                timestamp: 1_700_001_120,
                tx_key: "sweepkey2".to_string(),
                account: 2,
            },
            false,
        );
        assert_eq!(w.sent.len(), 2);
        assert_eq!(w.sent[1].account, 2);
        assert!(w.spent.contains(&id2_sweep));
    }

    #[test]
    fn desktop_to_android_cache_upgrade_clears_unverified_outputs_and_preserves_tx_keys_and_frozen() {
        let mut desktop_cache = storage::OutputCache {
            android_chain: None,
            scan_height: 3_780_000,
            outputs: vec![storage::CachedOutput {
                data: vec![1, 2, 3],
                amount: 1_000_000_000_000,
                tx_hash: "in_tx_1".into(),
                tx_index: 0,
                subaddress: Some(1),
                height: 3_720_500,
                timestamp: 1_750_000_000,
            }],
            spent: vec!["in_tx_1:0".into()],
            frozen: vec!["frozen_utxo:2".into()],
            sent: vec![storage::SentTx {
                tx_hash: "out_tx_1".into(),
                amount: 500_000_000_000,
                fee: 10_000_000,
                destinations: vec![("44Dest".into(), 500_000_000_000)],
                height: 3_730_000,
                timestamp: 1_750_010_000,
                tx_key: "preserved_payment_proof_tx_key".into(),
                account: 0,
            }],
            spends_checked_height: Some(3_780_000),
        };

        // Even when desktop lock() had advanced vault_scan_height to 3_780_000, upgrade
        // rewinds scan_height to the earliest output height (3_720_500) so rescan recovers all funds!
        assert!(upgrade_desktop_cache_for_android(&mut desktop_cache, 3_780_000));
        assert!(desktop_cache.outputs.is_empty());
        assert!(desktop_cache.spent.is_empty());
        assert_eq!(desktop_cache.scan_height, 3_720_500);
        assert_eq!(desktop_cache.frozen, vec!["frozen_utxo:2".to_string()]);
        assert_eq!(desktop_cache.sent.len(), 1);
        assert_eq!(
            desktop_cache.sent[0].tx_key,
            "preserved_payment_proof_tx_key"
        );
        let chain = desktop_cache.android_chain.as_ref().expect("android_chain initialized");
        assert_eq!(chain.version, 2);
        assert_eq!(chain.floor, 3_720_500);
        assert!(crate::android_chain::validate_retained(
            desktop_cache.scan_height,
            chain.floor,
            chain.retained_from.unwrap(),
            &chain.anchors
        )
        .is_ok());

        // Idempotent once android_chain is present.
        assert!(!upgrade_desktop_cache_for_android(&mut desktop_cache, 3_780_000));
    }

    #[test]
    fn concurrent_prepares_select_distinct_utxos_and_expired_staged_entries_unlock_after_ttl() {
        use monero_oxide::ed25519::Commitment;
        use std::time::{Duration, Instant};

        fn make_owned(tx_byte: u8, amount: u64) -> OwnedOutput {
            let key = Point::from(
                &curve25519_dalek::Scalar::from(u64::from(tx_byte) + 10) * ED25519_BASEPOINT_POINT,
            );
            let offset = Scalar::from(curve25519_dalek::Scalar::from(1u64));
            let commitment = Commitment::new(offset, amount);
            let mut buf = Vec::new();
            buf.extend_from_slice(&[tx_byte; 32]);
            buf.extend_from_slice(&0u64.to_le_bytes());
            buf.extend_from_slice(&100u64.to_le_bytes());
            buf.extend_from_slice(&key.compress().to_bytes());
            offset.write(&mut buf).unwrap();
            commitment.write(&mut buf).unwrap();
            buf.push(0); // Timelock::None
            buf.push(0); // primary address
            buf.push(0);
            buf.push(0);
            let output = WalletOutput::read(&mut buf.as_slice()).unwrap();
            OwnedOutput {
                output,
                height: 100,
                timestamp: 1_700_000_000,
            }
        }

        let mut w = WalletInner::empty(PathBuf::from("."));
        w.spend_key = Some(Zeroizing::new(Scalar::from(curve25519_dalek::Scalar::from(9u64))));
        let utxo_a = make_owned(11, 2_000_000_000_000);
        let utxo_b = make_owned(22, 1_500_000_000_000);
        let id_a = output_id(&utxo_a.output);
        let id_b = output_id(&utxo_b.output);
        let otk_b = utxo_b.output.key().compress().to_bytes();
        w.scanned_outputs = vec![utxo_a, utxo_b];

        let t0 = Instant::now();
        let tip = 200;
        let now_unix = 1_700_010_000;

        // First prepare sees both UTXOs, picks the largest (utxo_a), and stages it.
        let pool_1 = w.spendable_outputs_at(tip, now_unix, t0);
        assert_eq!(pool_1.len(), 2);
        let picked_1 = output_id(&pool_1[0]);
        assert_eq!(picked_1, id_a);
        w.pending_spends.insert(
            "tx-meta-1".to_string(),
            StagedPendingSpend {
                ids: vec![picked_1.clone()],
                sent: storage::SentTx::default(),
                staged_at: t0,
            },
        );

        // Second concurrent prepare (before tx-meta-1 broadcasts) MUST NOT re-select utxo_a!
        let t1 = t0 + Duration::from_secs(30);
        let pool_2 = w.spendable_outputs_at(tip, now_unix, t1);
        assert_eq!(pool_2.len(), 1);
        let picked_2 = output_id(&pool_2[0]);
        assert_eq!(picked_2, id_b);
        assert_ne!(picked_1, picked_2);

        // Stage utxo_b via `offline_staged` (one-time key reservation): neither UTXO is spendable now.
        w.offline_staged.insert(
            "offline-meta-2".to_string(),
            StagedOfflineEntry {
                meta: offline::StagedTransferMeta {
                    account: 0,
                    payment_count: 1,
                    input_count: 1,
                    has_change: false,
                    unsigned_tx_hex: String::new(),
                    amount: "1000".into(),
                    fee: "10".into(),
                },
                input_otks: vec![otk_b],
                staged_at: t1,
            },
        );
        assert!(w.spendable_outputs_at(tip, now_unix, t1).is_empty());

        // Just before 10-minute TTL for tx-meta-1 (t0 + 599s): utxo_a is still reserved.
        let before_ttl = t0 + Duration::from_secs(599);
        assert!(w.spendable_outputs_at(tip, now_unix, before_ttl).is_empty());

        // At t0 + 600s (`PENDING_SPEND_TTL`): abandoned tx-meta-1 auto-prunes and utxo_a is spendable again,
        // while offline-meta-2 (staged at t0 + 30s) remains reserved until t0 + 630s!
        let at_ttl_1 = t0 + PENDING_SPEND_TTL;
        let pool_after_1 = w.spendable_outputs_at(tip, now_unix, at_ttl_1);
        assert_eq!(pool_after_1.len(), 1);
        assert_eq!(output_id(&pool_after_1[0]), id_a);
        assert!(!w.pending_spends.contains_key("tx-meta-1"));
        assert!(w.offline_staged.contains_key("offline-meta-2"));

        // At t1 + 600s: offline-meta-2 also expires and both UTXOs are spendable again.
        let at_ttl_2 = t1 + PENDING_SPEND_TTL;
        let pool_after_2 = w.spendable_outputs_at(tip, now_unix, at_ttl_2);
        assert_eq!(pool_after_2.len(), 2);
        assert!(w.offline_staged.is_empty());
    }
}
