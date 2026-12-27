//! Encrypted wallet file storage.
//!
//! Wallet files are encrypted with ChaCha20-Poly1305 using a key derived
//! from the user's password via Argon2id.
//!
//! Format: { salt: [u8;16], nonce: [u8;12], ciphertext: Vec<u8> }
//! Plaintext is JSON: { seed_entropy: hex, scan_height: u64, accounts: [...], ... }

use std::path::{Path, PathBuf};

use argon2::Argon2;
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    ChaCha20Poly1305,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;

/// Plaintext wallet data that gets encrypted.
#[derive(Serialize, Deserialize)]
pub struct WalletFileData {
    /// Hex-encoded 32-byte seed entropy (the secret). Empty for watch-only vaults.
    pub seed_entropy: String,
    /// Last scanned blockchain height (for fast resume)
    pub scan_height: u64,
    /// Account labels
    pub accounts: Vec<AccountLabel>,
    /// Subaddress labels
    pub subaddress_labels: Vec<SubaddressLabel>,
    /// Watch-only vault: view key scalar + PUBLIC spend point, NO spend material.
    /// When present the wallet can scan/prepare but never sign.
    #[serde(default)]
    pub view_only: Option<WatchOnlyVault>,
}

/// A watch-only (ViewPair-only) vault: the public spend point and the view key
/// scalar. Deliberately named `spend_public_hex` — never `spend_key_hex` (one
/// careless rename away from persisting the private key).
#[derive(Serialize, Deserialize, Clone)]
pub struct WatchOnlyVault {
    pub spend_public_hex: String,
    pub view_key_hex: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct AccountLabel {
    pub index: u32,
    pub label: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct SubaddressLabel {
    pub account: u32,
    pub index: u32,
    pub label: String,
}

/// Derive an encryption key from password using Argon2id.
fn derive_key(password: &str, salt: &[u8; SALT_LEN]) -> Zeroizing<[u8; KEY_LEN]> {
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    Argon2::default()
        .hash_password_into(password.as_bytes(), salt, key.as_mut())
        .expect("Argon2 should not fail with valid parameters");
    key
}

/// Encrypt wallet data with a password.
pub fn encrypt_wallet(data: &WalletFileData, password: &str) -> Vec<u8> {
    let plaintext = serde_json::to_vec(data).expect("WalletFileData should serialize");

    let mut salt = [0u8; SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut salt);
    rand::thread_rng().fill_bytes(&mut nonce_bytes);

    let key = derive_key(password, &salt);
    let cipher = ChaCha20Poly1305::new(key.as_ref().into());
    let nonce = chacha20poly1305::Nonce::from_slice(&nonce_bytes);

    let ciphertext = cipher
        .encrypt(nonce, plaintext.as_slice())
        .expect("encryption should not fail");

    // Output: salt || nonce || ciphertext
    let mut output = Vec::with_capacity(SALT_LEN + NONCE_LEN + ciphertext.len());
    output.extend_from_slice(&salt);
    output.extend_from_slice(&nonce_bytes);
    output.extend_from_slice(&ciphertext);
    output
}

/// Decrypt wallet data with a password.
pub fn decrypt_wallet(encrypted: &[u8], password: &str) -> Result<WalletFileData, String> {
    if encrypted.len() < SALT_LEN + NONCE_LEN + 16 {
        return Err("Wallet file too short".into());
    }

    let salt: [u8; SALT_LEN] = encrypted[..SALT_LEN].try_into().unwrap();
    let nonce_bytes: [u8; NONCE_LEN] = encrypted[SALT_LEN..SALT_LEN + NONCE_LEN]
        .try_into()
        .unwrap();
    let ciphertext = &encrypted[SALT_LEN + NONCE_LEN..];

    let key = derive_key(password, &salt);
    let cipher = ChaCha20Poly1305::new(key.as_ref().into());
    let nonce = chacha20poly1305::Nonce::from_slice(&nonce_bytes);

    let plaintext = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|_| "Invalid password or corrupted wallet file".to_string())?;

    serde_json::from_slice(&plaintext).map_err(|e| format!("Wallet data corrupted: {}", e))
}

/// Charset guard for a renderer-supplied identity id that becomes a filesystem
/// path component (`wallets/{id}.vault` / `.cache`). A hostile renderer could
/// otherwise pass `../…` (or an absolute path) to read, delete, or probe files
/// OUTSIDE the wallets dir. Mirrors the VigilHandler id charset: non-empty,
/// <= 64 chars, `[A-Za-z0-9_-]` only — which by construction contains no `/`,
/// `\`, or `.`, so no traversal is expressible. This is the single choke point
/// every `.vault`/`.cache` path flows through; `delete_identity` validates
/// separately because it builds its paths inline.
pub fn valid_identity_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Get the wallet file path for an identity. Rejects ids that aren't a safe path
/// component (see `valid_identity_id`) so a hostile id can't escape the wallets dir.
pub fn wallet_path(data_dir: &Path, identity_id: &str) -> Result<PathBuf, String> {
    if !valid_identity_id(identity_id) {
        return Err("Invalid identity id".into());
    }
    Ok(data_dir
        .join("wallets")
        .join(format!("{}.vault", identity_id)))
}

/// Save encrypted wallet to disk.
pub fn save_wallet(
    data_dir: &Path,
    identity_id: &str,
    data: &WalletFileData,
    password: &str,
) -> Result<(), String> {
    let path = wallet_path(data_dir, identity_id)?;
    let encrypted = encrypt_wallet(data, password);
    #[cfg(target_os="android")]
    {
        std::fs::create_dir_all(path.parent().unwrap())
            .map_err(|e| format!("Failed to create wallet dir: {}", e))?;
        static VAULT_WRITER:std::sync::Mutex<()>=std::sync::Mutex::new(());
        let _writer=VAULT_WRITER.lock().map_err(|_|"Android vault writer poisoned")?;
        atomic_write(&path,&encrypted)?;
    }
    #[cfg(not(target_os="android"))]
    {
        crate::paths::write_atomic_confined(&path, &encrypted, true)
            .map_err(|e| format!("Failed to commit wallet file: {}", e))?;
    }

    log::info!("Wallet saved: {}", path.display());
    Ok(())
}

/// Load and decrypt wallet from disk.
pub fn load_wallet(
    data_dir: &Path,
    identity_id: &str,
    password: &str,
) -> Result<WalletFileData, String> {
    let path = wallet_path(data_dir, identity_id)?;
    let encrypted = crate::paths::read_confined_bytes(&path)
        .map_err(|e| format!("Failed to read wallet file: {}", e))?;

    decrypt_wallet(&encrypted, password)
}

/// Check if a wallet file exists for an identity.
pub fn wallet_exists(data_dir: &Path, identity_id: &str) -> bool {
    wallet_path(data_dir, identity_id)
        .map(|p| p.exists())
        .unwrap_or(false)
}

/// Save a watch-only vault: view key scalar + PUBLIC spend point, no spend
/// material (the `watchonly` envelope's payload, re-persisted under the hot
/// device's own password). Refuses to overwrite an existing vault.
pub fn save_watch_only_vault(
    data_dir: &Path,
    identity_id: &str,
    password: &str,
    spend_public_hex: &str,
    view_key_hex: &str,
    scan_height: u64,
) -> Result<(), String> {
    if wallet_exists(data_dir, identity_id) {
        return Err("A wallet already exists for this identity".into());
    }
    let wallet_data = WalletFileData {
        seed_entropy: String::new(),
        scan_height,
        accounts: vec![AccountLabel {
            index: 0,
            label: "Primary".into(),
        }],
        subaddress_labels: vec![],
        view_only: Some(WatchOnlyVault {
            spend_public_hex: spend_public_hex.to_string(),
            view_key_hex: view_key_hex.to_string(),
        }),
    };
    save_wallet(data_dir, identity_id, &wallet_data, password)
}

// ── Output Cache (separate from encrypted wallet) ──
// Outputs are serialized versions of WalletOutput. They don't contain
// the seed, so they're encrypted with a key derived from the view key
// (which is already in memory when unlocked). This avoids re-encrypting
// the master seed on every scan batch.

/// Serialized output for persistence.
#[derive(Serialize, Deserialize, Clone)]
pub struct CachedOutput {
    /// Serialized WalletOutput bytes (monero-wallet's own format)
    pub data: Vec<u8>,
    /// Amount in atomic units (for quick balance computation without deserializing)
    pub amount: u64,
    /// Transaction hash
    pub tx_hash: String,
    /// Output index in transaction
    pub tx_index: u64,
    /// Subaddress index (None = primary)
    pub subaddress: Option<u32>,
    /// Block height the output was received at. Defaults to 0 for v1 caches
    /// written before height tracking — affects only display/confirmations.
    #[serde(default)]
    pub height: u64,
    /// The real block header timestamp (Unix seconds) of the block this output was
    /// mined in. Defaults to 0 for caches written before timestamp tracking; the ledger
    /// falls back to a height estimate in that case. Stable regardless of sync progress.
    #[serde(default)]
    pub timestamp: u64,
}

/// A transaction we broadcast (for "out"/"pending" history — received "in"
/// history is reconstructed from owned outputs).
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct SentTx {
    pub tx_hash: String,
    pub amount: u64,
    pub fee: u64,
    pub destinations: Vec<(String, u64)>,
    pub height: u64,
    pub timestamp: u64,
    /// Transaction secret key (hex) for proof-of-payment export (get_tx_key).
    /// Only the main key — correct for single standard-address sends + sweeps.
    #[serde(default)]
    pub tx_key: String,
    /// Source account (major index) this send was spent from. Lets the ledger show
    /// outgoing txs under the right account. Defaults to 0 for pre-existing records
    /// and chain-reconciled sends where the source account can't be recovered.
    #[serde(default)]
    pub account: u32,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct AndroidChain {
    pub version: u32,
    pub floor: u64,
    pub retained_from: Option<u64>,
    pub anchors: Vec<(u64, String)>,
    pub spent_at: std::collections::BTreeMap<String, u64>,
    pub spends_verified_to: Option<u64>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct OutputCache {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub android_chain: Option<AndroidChain>,
    pub scan_height: u64,
    pub outputs: Vec<CachedOutput>,
    /// Spent output ids ("hextxid:index_in_transaction"). Excluded from balance,
    /// coin control, and input selection until a rescan reconfirms.
    #[serde(default)]
    pub spent: Vec<String>,
    /// Frozen output ids (coin control). Persisted across sessions.
    #[serde(default)]
    pub frozen: Vec<String>,
    /// Broadcast transactions, for outgoing history.
    #[serde(default)]
    pub sent: Vec<SentTx>,
    /// First block NOT yet scanned with spend detection (the spend key). Lags
    /// `scan_height` when the view-only background pool or a soft-locked session
    /// scanned past a spend: those blocks are re-scanned with the key on the next
    /// unlock so their sends reach the ledger. None = legacy cache (unknown).
    #[serde(default)]
    pub spends_checked_height: Option<u64>,
}

fn output_cache_path_for_network(
    data_dir: &Path,
    identity_id: &str,
    network: monero_address::Network,
) -> Result<PathBuf, String> {
    if !valid_identity_id(identity_id) {
        return Err("Invalid identity id".into());
    }
    let filename = match network {
        monero_address::Network::Mainnet => format!("{identity_id}.cache"),
        monero_address::Network::Stagenet => format!("{identity_id}.stagenet.cache"),
        monero_address::Network::Testnet => format!("{identity_id}.testnet.cache"),
    };
    Ok(data_dir.join("wallets").join(filename))
}

#[cfg(test)]
fn output_cache_path(data_dir: &Path, identity_id: &str) -> Result<PathBuf, String> {
    output_cache_path_for_network(data_dir, identity_id, monero_address::Network::Mainnet)
}

// ── Device-key sealed container (watch tier) ────────────────────────────────
// Format: b"RIPC1" magic + 12B nonce + ChaCha20-Poly1305 ciphertext. The key is
// a high-entropy HKDF subkey of the keychain device key (see wallet::device_key),
// so no password KDF is involved — this protects data at rest from disk readers,
// not from someone who controls the unlocked OS session.

const SEAL_MAGIC: &[u8; 5] = b"RIPC1";
const RIPA2_MAGIC: &[u8; 5] = b"RIPA2";
const CACHE_KEY_FILE: &str = "device.key";
const CACHE_HKDF_INFO: &[u8] = b"ripley/cache-v1";

/// Fallback cache-subkey reader directly from `<data_dir>/device.key` (standard mode only).
/// Used when a migration bundle wrote `device.key` + `RIPC1` caches in `data_dir` before
/// `device_key::init_file_key` ran (or in isolated temp-dir unit tests).
fn read_dir_cache_key(data_dir: &Path) -> Option<Zeroizing<[u8; KEY_LEN]>> {
    if crate::paths::is_portable() {
        return None;
    }
    let bytes = crate::paths::read_confined_bytes(&data_dir.join(CACHE_KEY_FILE)).ok()?;
    if bytes.len() != KEY_LEN {
        return None;
    }
    let hk = hkdf::Hkdf::<sha2::Sha256>::new(None, &bytes);
    let mut out = Zeroizing::new([0u8; KEY_LEN]);
    hk.expand(CACHE_HKDF_INFO, &mut *out).ok()?;
    Some(out)
}

fn effective_cache_key(data_dir: &Path) -> Option<Zeroizing<[u8; KEY_LEN]>> {
    super::device_key::cache_key().or_else(|| read_dir_cache_key(data_dir))
}

fn unseal_ripc1_for_dir(data_dir: &Path, data: &[u8]) -> Option<Vec<u8>> {
    if let Some(k) = super::device_key::cache_key() {
        if let Some(pt) = open_sealed(&k, data) {
            return Some(pt);
        }
    }
    if let Some(dir_k) = read_dir_cache_key(data_dir) {
        if let Some(pt) = open_sealed(&dir_k, data) {
            return Some(pt);
        }
    }
    None
}

/// Cached Argon2id-derived key + salt for Android `RIPA2` output-cache sealing.
/// Derived once per unlock (or password change) and zeroized on drop/lock/duress.
/// Every `seal_ripa2_with_key` call still generates a fresh random 96-bit nonce for
/// ChaCha20-Poly1305 AEAD, preserving full wire compatibility and AEAD security
/// without re-running 19 MiB Argon2id every 20 blocks.
#[derive(Clone)]
pub struct Ripa2Key {
    pub salt: [u8; SALT_LEN],
    pub key: Zeroizing<[u8; KEY_LEN]>,
}

impl Ripa2Key {
    pub fn derive_new(password: &str) -> Self {
        let mut salt = [0u8; SALT_LEN];
        rand::thread_rng().fill_bytes(&mut salt);
        let key = derive_key(password, &salt);
        Self { salt, key }
    }
}

/// Encrypt an `OutputCache` in Android `RIPA2` password-sealed format using a
/// pre-derived `Ripa2Key` (`b"RIPA2" || 16B Argon2id salt || fresh 12B nonce || ciphertext`).
pub fn seal_ripa2_with_key(cache: &OutputCache, cached: &Ripa2Key) -> Result<Vec<u8>, String> {
    let plaintext = Zeroizing::new(serde_json::to_vec(cache).map_err(|e| e.to_string())?);
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let cipher = ChaCha20Poly1305::new(cached.key.as_ref().into());
    let ct = cipher
        .encrypt(
            chacha20poly1305::Nonce::from_slice(&nonce),
            plaintext.as_slice(),
        )
        .map_err(|_| "Android cache encryption failed".to_string())?;
    let mut data = Vec::with_capacity(RIPA2_MAGIC.len() + SALT_LEN + NONCE_LEN + ct.len());
    data.extend_from_slice(RIPA2_MAGIC);
    data.extend_from_slice(&cached.salt);
    data.extend_from_slice(&nonce);
    data.extend_from_slice(&ct);
    Ok(data)
}

/// Encrypt an `OutputCache` in Android `RIPA2` password-sealed format
/// (`b"RIPA2" || 16B Argon2id salt || 12B nonce || ChaCha20-Poly1305 ciphertext`).
pub fn seal_ripa2(cache: &OutputCache, password: &str) -> Result<Vec<u8>, String> {
    let key = Ripa2Key::derive_new(password);
    seal_ripa2_with_key(cache, &key)
}

/// Decrypt an `OutputCache` from Android `RIPA2` password-sealed bytes and return
/// both the cache and the derived `Ripa2Key` so subsequent saves reuse the key.
pub fn open_ripa2_with_key(data: &[u8], password: &str) -> Result<(OutputCache, Ripa2Key), String> {
    if !data.starts_with(RIPA2_MAGIC) {
        return Err("Not a RIPA2 cache".into());
    }
    if data.len() < 49 {
        return Err("Android cache truncated; original retained".into());
    }
    let salt: [u8; SALT_LEN] = data[5..21].try_into().unwrap();
    let key = derive_key(password, &salt);
    let cipher = ChaCha20Poly1305::new(key.as_ref().into());
    let pt = Zeroizing::new(
        cipher
            .decrypt(
                chacha20poly1305::Nonce::from_slice(&data[21..33]),
                &data[33..],
            )
            .map_err(|_| "Android cache authentication failed; original retained".to_string())?,
    );
    let cache = serde_json::from_slice(&pt)
        .map_err(|_| "Android cache schema invalid; original retained".to_string())?;
    Ok((cache, Ripa2Key { salt, key }))
}

/// Decrypt an `OutputCache` from Android `RIPA2` password-sealed bytes.
pub fn open_ripa2(data: &[u8], password: &str) -> Result<OutputCache, String> {
    open_ripa2_with_key(data, password).map(|(cache, _)| cache)
}

fn seal(key: &[u8; KEY_LEN], plaintext: &[u8]) -> Vec<u8> {
    let cipher = ChaCha20Poly1305::new(key.into());
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(&nonce.into(), plaintext)
        .expect("ChaCha20Poly1305 encrypt");
    let mut out = Vec::with_capacity(SEAL_MAGIC.len() + NONCE_LEN + ct.len());
    out.extend_from_slice(SEAL_MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out
}

fn open_sealed(key: &[u8; KEY_LEN], data: &[u8]) -> Option<Vec<u8>> {
    let body = data.strip_prefix(SEAL_MAGIC.as_slice())?;
    if body.len() < NONCE_LEN {
        return None;
    }
    let (nonce, ct) = body.split_at(NONCE_LEN);
    let cipher = ChaCha20Poly1305::new(key.into());
    cipher.decrypt(nonce.into(), ct).ok()
}

fn is_sealed(data: &[u8]) -> bool {
    data.starts_with(SEAL_MAGIC)
}

/// Atomic temp-then-rename write, so an interrupted write can't leave a
/// truncated file (which loaders would discard, forcing a full rescan).
pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    crate::paths::write_atomic_confined(path, data, true)?;
    #[cfg(target_os="android")]
    std::fs::File::open(path.parent().unwrap()).and_then(|f|f.sync_all()).map_err(|e|format!("Directory durability failed: {e}"))?;
    Ok(())
}

/// Save output cache to disk — sealed with the device cache key when available.
/// Without a device key (keychain unavailable) this degrades to the legacy
/// plaintext write in standard mode; in Portable Mode it fails closed rather than
/// ever writing plaintext financial history.
pub fn save_output_cache(
    data_dir: &Path,
    identity_id: &str,
    cache: &OutputCache,
) -> Result<(), String> {
    save_output_cache_for_network(data_dir, identity_id, monero_address::Network::Mainnet, cache)
}

/// Network-isolated output cache write (`<id>.cache` on Mainnet, `<id>.stagenet.cache` on Stagenet).
pub fn save_output_cache_for_network(
    data_dir: &Path,
    identity_id: &str,
    network: monero_address::Network,
    cache: &OutputCache,
) -> Result<(), String> {
    let path = output_cache_path_for_network(data_dir, identity_id, network)?;
    let data =
        serde_json::to_vec(cache).map_err(|e| format!("Failed to serialize cache: {}", e))?;
    let body = match effective_cache_key(data_dir) {
        Some(k) => seal(&k, &data),
        None if crate::paths::is_portable() => {
            return Err("Portable device key unavailable — refusing to write plaintext output cache".into());
        }
        None => data,
    };
    atomic_write(&path, &body)
}

/// Load output cache from disk. Handles sealed (`RIPC1`), imported Android (`RIPA2` when
/// `password` is supplied on unlock), and legacy plaintext JSON — transparently migrating
/// imported `RIPA2` and plaintext caches to Desktop's `RIPC1` (`device.key`) format.
pub fn load_output_cache(data_dir: &Path, identity_id: &str) -> OutputCache {
    load_output_cache_for_network(data_dir, identity_id, monero_address::Network::Mainnet)
}

/// Network-isolated output cache read (`<id>.cache` on Mainnet, `<id>.stagenet.cache` on Stagenet).
pub fn load_output_cache_for_network(
    data_dir: &Path,
    identity_id: &str,
    network: monero_address::Network,
) -> OutputCache {
    load_output_cache_for_network_with_password(data_dir, identity_id, network, None)
}

/// Network-isolated output cache read that can also decrypt an Android-migrated `RIPA2`
/// cache using the unlocking wallet's `password` and re-seal it under Desktop's `RIPC1` key.
pub fn load_output_cache_for_network_with_password(
    data_dir: &Path,
    identity_id: &str,
    network: monero_address::Network,
    password: Option<&str>,
) -> OutputCache {
    let Ok(path) = output_cache_path_for_network(data_dir, identity_id, network) else {
        return OutputCache::default();
    };
    let Ok(data) = crate::paths::read_confined_bytes(&path) else {
        return OutputCache::default();
    };
    if data.starts_with(RIPA2_MAGIC) {
        let Some(pw) = password else {
            log::info!(
                "output cache for {identity_id} is Android RIPA2-sealed; deferring migration until password unlock"
            );
            return OutputCache::default();
        };
        match open_ripa2(&data, pw) {
            Ok(mut cache) => {
                // Strip Android-only checkpoint metadata before re-sealing on Desktop.
                cache.android_chain = None;
                if save_output_cache_for_network(data_dir, identity_id, network, &cache).is_ok() {
                    log::info!(
                        "output cache for {identity_id} migrated from Android RIPA2 to Desktop RIPC1"
                    );
                }
                return cache;
            }
            Err(e) => {
                log::warn!(
                    "output cache for {identity_id} failed RIPA2 decrypt ({e}) — starting empty (rescan)"
                );
                return OutputCache::default();
            }
        }
    }
    if is_sealed(&data) {
        let Some(pt) = unseal_ripc1_for_dir(data_dir, &data) else {
            log::warn!("output cache for {identity_id} failed to unseal (device key unavailable or changed) — starting empty (rescan)");
            return OutputCache::default();
        };
        return serde_json::from_slice(&pt).unwrap_or_else(|_| {
            log::warn!("output cache for {identity_id} had invalid JSON after unseal — starting empty (rescan)");
            OutputCache::default()
        });
    }
    // Legacy plaintext cache: parse, then migrate to sealed on a best-effort
    // basis (only after a successful parse — never rewrite garbage).
    let cache: OutputCache = match serde_json::from_slice(&data) {
        Ok(c) => c,
        Err(_) => return OutputCache::default(),
    };
    if effective_cache_key(data_dir).is_some() {
        if save_output_cache_for_network(data_dir, identity_id, network, &cache).is_ok() {
            log::info!("output cache for {identity_id} migrated to sealed format");
        }
    }
    cache
}

// ── Watch store: persisted view pairs for boot-time view-only sync ──────────
// wallets/<id>.watch = sealed JSON { v, spend_pub (hex, compressed point),
// view_sec (hex, scalar), created_at }. EXACTLY those fields — the spend
// SECRET and mnemonic never leave the password-encrypted vault (tier model).
// Encrypt-or-don't-write: with no device key these functions refuse — a
// plaintext view key on disk would be a catastrophic regression.

#[derive(Serialize, Deserialize)]
struct WatchFile {
    v: u32,
    spend_pub: String,
    view_sec: String,
    created_at: u64,
}

fn watch_path(data_dir: &Path, identity_id: &str) -> Result<PathBuf, String> {
    if !valid_identity_id(identity_id) {
        return Err("Invalid identity id".into());
    }
    Ok(data_dir
        .join("wallets")
        .join(format!("{}.watch", identity_id)))
}

/// Persist an identity's view pair (watch tier). Refuses without a device key.
pub fn save_watch(
    data_dir: &Path,
    identity_id: &str,
    spend_pub: &[u8; 32],
    view_sec: &Zeroizing<[u8; 32]>,
) -> Result<(), String> {
    let Some(k) = super::device_key::watch_key() else {
        return Err("device key unavailable — refusing to persist a view key unencrypted".into());
    };
    save_watch_with_key(&k, data_dir, identity_id, spend_pub, view_sec)
}

fn save_watch_with_key(
    k: &[u8; KEY_LEN],
    data_dir: &Path,
    identity_id: &str,
    spend_pub: &[u8; 32],
    view_sec: &Zeroizing<[u8; 32]>,
) -> Result<(), String> {
    let path = watch_path(data_dir, identity_id)?;
    // Zeroizing: the serialized payload embeds the view secret (hex) — wipe the
    // heap copy once the sealed bytes are written.
    let payload = Zeroizing::new(
        serde_json::to_vec(&WatchFile {
            v: 1,
            spend_pub: hex::encode(spend_pub),
            view_sec: hex::encode(&view_sec[..]),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        })
        .map_err(|e| format!("Failed to serialize watch file: {}", e))?,
    );
    atomic_write(&path, &seal(k, &payload))
}

/// Load an identity's persisted view pair. None on any failure (no file, no
/// device key, unseal failure, malformed payload) — callers just skip boot sync.
pub fn load_watch(data_dir: &Path, identity_id: &str) -> Option<monero_wallet::ViewPair> {
    let k = super::device_key::watch_key()?;
    load_watch_with_key(&k, data_dir, identity_id)
}

/// An identity's persisted public spend point + private view scalar (the watch pair's
/// parts), for checks that need the scalar itself ("whose address"). None on any failure.
pub fn load_watch_parts(
    data_dir: &Path,
    identity_id: &str,
) -> Option<(
    monero_oxide::ed25519::Point,
    Zeroizing<monero_oxide::ed25519::Scalar>,
)> {
    let k = super::device_key::watch_key()?;
    load_watch_parts_with_key(&k, data_dir, identity_id)
}

fn load_watch_with_key(
    k: &[u8; KEY_LEN],
    data_dir: &Path,
    identity_id: &str,
) -> Option<monero_wallet::ViewPair> {
    let (spend, view) = load_watch_parts_with_key(k, data_dir, identity_id)?;
    monero_wallet::ViewPair::new(spend, view).ok()
}

fn load_watch_parts_with_key(
    k: &[u8; KEY_LEN],
    data_dir: &Path,
    identity_id: &str,
) -> Option<(
    monero_oxide::ed25519::Point,
    Zeroizing<monero_oxide::ed25519::Scalar>,
)> {
    let path = watch_path(data_dir, identity_id).ok()?;
    let data = crate::paths::read_confined_bytes(&path).ok()?;
    let pt = Zeroizing::new(open_sealed(k, &data)?);
    let wf: WatchFile = serde_json::from_slice(&pt).ok()?;
    if wf.v != 1 {
        return None;
    }
    let spend_bytes: [u8; 32] = hex::decode(&wf.spend_pub).ok()?.try_into().ok()?;
    let view_bytes: [u8; 32] = hex::decode(&wf.view_sec).ok()?.try_into().ok()?;
    let spend = monero_oxide::ed25519::CompressedPoint::read(&mut &spend_bytes[..])
        .ok()?
        .decompress()?;
    let view_scalar = Option::<curve25519_dalek::Scalar>::from(
        curve25519_dalek::Scalar::from_canonical_bytes(view_bytes),
    )?;
    let view = Zeroizing::new(monero_oxide::ed25519::Scalar::from(view_scalar));
    Some((spend, view))
}

/// Remove an identity's watch file (identity deletion / watch-sync toggle-off).
/// Idempotent — missing file is fine.
pub fn delete_watch(data_dir: &Path, identity_id: &str) {
    if let Ok(path) = watch_path(data_dir, identity_id) {
        let _ = crate::paths::remove_confined_file(&path);
    }
}

/// Identity ids that have a persisted watch file (boot-sync candidates).
pub fn list_watch_ids(data_dir: &Path) -> Vec<String> {
    let dir = data_dir.join("wallets");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return vec![];
    };
    entries
        .filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            let id = name.strip_suffix(".watch")?;
            valid_identity_id(id).then(|| id.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {

    /// A standard view-only import starts at the height the user gave, not at genesis.
    #[test]
    fn watch_only_vault_keeps_its_start_height() {
        let dir = std::env::temp_dir().join(format!("ros-wo-height-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        save_watch_only_vault(
            &dir,
            "vo_t",
            "pw",
            &"11".repeat(32),
            &"22".repeat(32),
            3_600_000,
        )
        .unwrap();
        let w = load_wallet(&dir, "vo_t", "pw").unwrap();
        assert_eq!(w.scan_height, 3_600_000);
        assert!(w.view_only.is_some() && w.seed_entropy.is_empty());
        // Never overwrites an existing vault.
        assert!(
            save_watch_only_vault(&dir, "vo_t", "pw", &"11".repeat(32), &"22".repeat(32), 0)
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    #[test]
    fn test_encrypt_decrypt_roundtrip() {
        let data = WalletFileData {
            seed_entropy: "deadbeef".repeat(4),
            scan_height: 3245000,
            accounts: vec![AccountLabel {
                index: 0,
                label: "Main".into(),
            }],
            subaddress_labels: vec![],
            view_only: None,
        };

        let encrypted = encrypt_wallet(&data, "test_password");
        let decrypted = decrypt_wallet(&encrypted, "test_password").unwrap();

        assert_eq!(data.seed_entropy, decrypted.seed_entropy);
        assert_eq!(data.scan_height, decrypted.scan_height);
    }

    #[test]
    fn test_wrong_password_fails() {
        let data = WalletFileData {
            seed_entropy: "deadbeef".repeat(4),
            scan_height: 0,
            accounts: vec![],
            subaddress_labels: vec![],
            view_only: None,
        };

        let encrypted = encrypt_wallet(&data, "correct_password");
        let result = decrypt_wallet(&encrypted, "wrong_password");
        assert!(result.is_err());
    }

    #[test]
    fn valid_identity_id_accepts_expected_charset() {
        assert!(valid_identity_id("vault_1720000000000_abc"));
        assert!(valid_identity_id("A-Z_0-9"));
        assert!(valid_identity_id(&"x".repeat(64)));
    }

    #[test]
    fn valid_identity_id_rejects_traversal_and_bad_charset() {
        assert!(!valid_identity_id(""));
        assert!(!valid_identity_id("../secret"));
        assert!(!valid_identity_id("a/b"));
        assert!(!valid_identity_id("a\\b"));
        assert!(!valid_identity_id("has.dot"));
        assert!(!valid_identity_id("/etc/passwd"));
        assert!(!valid_identity_id(&"x".repeat(65)));
    }

    #[test]
    fn wallet_path_rejects_traversal() {
        let dir = Path::new("/tmp/ripley-data");
        assert!(wallet_path(dir, "../../etc/passwd").is_err());
        assert!(output_cache_path(dir, "..").is_err());
        // A well-formed id stays inside the wallets dir.
        let p = wallet_path(dir, "vault_abc").unwrap();
        assert!(p.starts_with(dir.join("wallets")));
    }

    // ── Watch-tier seal/open + watch store invariants ────────────────────────

    fn tmpdir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("ripley-watch-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn seal_open_roundtrip_and_wrong_key() {
        let k = [7u8; KEY_LEN];
        let sealed = seal(&k, b"watch tier payload");
        assert!(is_sealed(&sealed));
        assert_eq!(
            open_sealed(&k, &sealed).as_deref(),
            Some(&b"watch tier payload"[..])
        );
        // Wrong key → authenticated decrypt refuses (None), never garbage.
        let wrong = [8u8; KEY_LEN];
        assert!(open_sealed(&wrong, &sealed).is_none());
        // Truncated/tampered → None.
        assert!(open_sealed(&k, &sealed[..SEAL_MAGIC.len() + 4]).is_none());
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(open_sealed(&k, &tampered).is_none());
    }

    #[test]
    fn seal_uses_a_fresh_nonce_per_write() {
        let k = [7u8; KEY_LEN];
        // Same key + same plaintext must never produce the same bytes (random
        // nonce per call — the AEAD contract this format relies on).
        assert_ne!(seal(&k, b"same"), seal(&k, b"same"));
    }

    #[test]
    fn legacy_json_is_not_mistaken_for_sealed() {
        assert!(!is_sealed(b"{\"scan_height\":1}"));
        assert!(!is_sealed(b""));
    }

    #[test]
    fn legacy_cache_loads_and_decrypt_failure_degrades_to_default() {
        let dir = tmpdir("cache");
        // Legacy plaintext cache parses (device key absent in tests → no re-seal).
        let legacy = serde_json::to_vec(&OutputCache {
            scan_height: 42,
            ..Default::default()
        })
        .unwrap();
        std::fs::create_dir_all(dir.join("wallets")).unwrap();
        std::fs::write(dir.join("wallets/vault_t.cache"), &legacy).unwrap();
        assert_eq!(load_output_cache(&dir, "vault_t").scan_height, 42);
        // A sealed cache without the key to open it → empty cache (rescan), no panic.
        let k = [9u8; KEY_LEN];
        std::fs::write(dir.join("wallets/vault_t.cache"), seal(&k, &legacy)).unwrap();
        assert_eq!(load_output_cache(&dir, "vault_t").scan_height, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_store_refuses_without_device_key_and_roundtrips_with_one() {
        let dir = tmpdir("watch");
        // Real Monero keypair shape: view scalar + spend public point (from G).
        let view_sec = Zeroizing::new([3u8; 32]);
        let spend_pub = monero_oxide::ed25519::CompressedPoint::G.to_bytes();
        // Public API without an initialized device key (test process) → REFUSES.
        assert!(save_watch(&dir, "vault_t", &spend_pub, &view_sec).is_err());
        assert!(load_watch(&dir, "vault_t").is_none());
        // Explicit-key internals: seal → load reconstructs the same ViewPair.
        let k = [5u8; KEY_LEN];
        save_watch_with_key(&k, &dir, "vault_t", &spend_pub, &view_sec).unwrap();
        let vp = load_watch_with_key(&k, &dir, "vault_t").expect("watch roundtrip");
        assert_eq!(vp.spend().compress().to_bytes(), spend_pub);
        // Wrong key → None (no partial parse of secret material).
        assert!(load_watch_with_key(&[6u8; KEY_LEN], &dir, "vault_t").is_none());
        // The file on disk is sealed — the view secret never plaintext.
        let raw = std::fs::read(dir.join("wallets/vault_t.watch")).unwrap();
        assert!(is_sealed(&raw));
        assert!(!raw
            .windows(3)
            .any(|w| w == hex::encode([3u8; 32]).as_bytes()[..3].to_vec()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_paths_and_listing_reject_hostile_ids() {
        let dir = tmpdir("watchlist");
        assert!(watch_path(&dir, "../../etc/cron.d/evil").is_err());
        std::fs::create_dir_all(dir.join("wallets")).unwrap();
        std::fs::write(dir.join("wallets/vault_ok.watch"), b"x").unwrap();
        std::fs::write(dir.join("wallets/has.dot.watch"), b"x").unwrap();
        let ids = list_watch_ids(&dir);
        assert_eq!(ids, vec!["vault_ok".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_cache_is_isolated_between_mainnet_and_stagenet() {
        let dir = tmpdir("netcache");
        let mut main_cache = OutputCache::default();
        main_cache.scan_height = 3_600_000;
        let mut stage_cache = OutputCache::default();
        stage_cache.scan_height = 2_266_300;
        save_output_cache_for_network(&dir, "vault_net", monero_address::Network::Mainnet, &main_cache).unwrap();
        save_output_cache_for_network(&dir, "vault_net", monero_address::Network::Stagenet, &stage_cache).unwrap();
        assert_eq!(
            load_output_cache_for_network(&dir, "vault_net", monero_address::Network::Mainnet).scan_height,
            3_600_000
        );
        assert_eq!(
            load_output_cache_for_network(&dir, "vault_net", monero_address::Network::Stagenet).scan_height,
            2_266_300
        );
        // Mainnet keeps the legacy `<id>.cache` filename; stagenet uses `<id>.stagenet.cache`.
        assert!(dir.join("wallets/vault_net.cache").exists());
        assert!(dir.join("wallets/vault_net.stagenet.cache").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cross_os_ripc1_to_ripa2_and_ripa2_to_ripc1_roundtrip_preserves_tx_keys() {
        let dir = tmpdir("cross-os-cache");
        std::fs::create_dir_all(dir.join("wallets")).unwrap();
        // Seed a 32-byte device.key in `dir`.
        std::fs::write(dir.join("device.key"), [0x42u8; 32]).unwrap();

        let orig = OutputCache {
            android_chain: None,
            scan_height: 3_750_123,
            outputs: vec![],
            spent: vec![],
            frozen: vec!["aa11:0".to_string()],
            sent: vec![SentTx {
                tx_hash: "tx_mac_1".into(),
                amount: 2_500_000_000_000,
                fee: 12_000_000,
                destinations: vec![("44DestAddr".into(), 2_500_000_000_000)],
                height: 3_740_000,
                timestamp: 1_750_000_000,
                tx_key: "secret_tx_proof_key_hex".into(),
                account: 1,
            }],
            spends_checked_height: Some(3_750_123),
        };

        // 1. Save as Desktop RIPC1 (sealed under dir/device.key).
        save_output_cache_for_network(&dir, "vault_x", monero_address::Network::Mainnet, &orig)
            .unwrap();
        let disk_ripc1 = std::fs::read(dir.join("wallets/vault_x.cache")).unwrap();
        assert!(disk_ripc1.starts_with(b"RIPC1"));

        // 2. Load via Android loader (`android_load_cache_for_network`): must unseal RIPC1
        // via device.key and immediately re-seal on disk as RIPA2 under the wallet password!
        let loaded_android = android_load_cache_for_network(
            &dir,
            "vault_x",
            monero_address::Network::Mainnet,
            "wallet-pw-99",
        )
        .unwrap()
        .expect("RIPC1 cache migrated to RIPA2");
        assert_eq!(loaded_android.scan_height, 3_750_123);
        assert_eq!(loaded_android.sent.len(), 1);
        assert_eq!(loaded_android.sent[0].tx_key, "secret_tx_proof_key_hex");
        assert_eq!(loaded_android.frozen, vec!["aa11:0".to_string()]);
        let disk_ripa2 = std::fs::read(dir.join("wallets/vault_x.cache")).unwrap();
        assert!(disk_ripa2.starts_with(b"RIPA2"));

        // 3. Now simulate migrating that RIPA2 cache onto a Desktop with a NEW device.key!
        std::fs::write(dir.join("device.key"), [0x99u8; 32]).unwrap();
        // Without password (e.g. pre-unlock probe), RIPA2 stays untouched on disk.
        assert_eq!(
            load_output_cache_for_network(&dir, "vault_x", monero_address::Network::Mainnet)
                .scan_height,
            0
        );
        assert!(std::fs::read(dir.join("wallets/vault_x.cache"))
            .unwrap()
            .starts_with(b"RIPA2"));

        // With wallet password on unlock, Desktop decrypts RIPA2 and re-seals as RIPC1!
        let loaded_desktop = load_output_cache_for_network_with_password(
            &dir,
            "vault_x",
            monero_address::Network::Mainnet,
            Some("wallet-pw-99"),
        );
        assert_eq!(loaded_desktop.scan_height, 3_750_123);
        assert_eq!(loaded_desktop.sent.len(), 1);
        assert_eq!(loaded_desktop.sent[0].tx_key, "secret_tx_proof_key_hex");
        assert_eq!(loaded_desktop.frozen, vec!["aa11:0".to_string()]);
        let re_sealed_ripc1 = std::fs::read(dir.join("wallets/vault_x.cache")).unwrap();
        assert!(re_sealed_ripc1.starts_with(b"RIPC1"));

        // Subsequent Desktop loads without password now unseal RIPC1 directly under new device.key!
        let reload =
            load_output_cache_for_network(&dir, "vault_x", monero_address::Network::Mainnet);
        assert_eq!(reload.sent[0].tx_key, "secret_tx_proof_key_hex");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_ripa2_key_reuses_salt_with_fresh_nonce_and_roundtrips() {
        let mut cache = OutputCache {
            scan_height: 3_750_500,
            ..Default::default()
        };
        let key = Ripa2Key::derive_new("cache-pass-42");
        let blob1 = seal_ripa2_with_key(&cache, &key).unwrap();
        cache.scan_height = 3_750_520;
        let blob2 = seal_ripa2_with_key(&cache, &key).unwrap();

        // Same salt (reused key), fresh 96-bit nonce per write.
        assert_eq!(&blob1[5..21], &blob2[5..21]);
        assert_ne!(&blob1[21..33], &blob2[21..33]);

        let (decoded, recovered_key) = open_ripa2_with_key(&blob2, "cache-pass-42").unwrap();
        assert_eq!(decoded.scan_height, 3_750_520);
        assert_eq!(recovered_key.salt, key.salt);
        assert_eq!(*recovered_key.key, *key.key);
        assert!(open_ripa2(&blob2, "wrong-password").is_err());
    }
}

static ANDROID_CACHE_WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Seal the Android cache using a pre-derived `Ripa2Key` (avoids re-running 19 MiB
/// Argon2id on every scan batch while still using a fresh ChaCha20-Poly1305 nonce).
pub fn android_save_cache_for_network_with_key(
    dir: &Path,
    id: &str,
    network: monero_address::Network,
    cache: &OutputCache,
    key: &Ripa2Key,
) -> Result<(), String> {
    let _writer = ANDROID_CACHE_WRITER
        .lock()
        .map_err(|_| "Android cache writer poisoned".to_string())?;
    let data = seal_ripa2_with_key(cache, key)?;
    atomic_write(&output_cache_path_for_network(dir, id, network)?, &data)
}

// Seal the Android cache with the unlocked wallet password (`RIPA2`).
// Exposed without target gate so cross-OS migration tests exercise the exact code path.
pub fn android_save_cache_for_network(
    dir: &Path,
    id: &str,
    network: monero_address::Network,
    cache: &OutputCache,
    password: &str,
) -> Result<(), String> {
    let key = Ripa2Key::derive_new(password);
    android_save_cache_for_network_with_key(dir, id, network, cache, &key)
}

/// Load the Android cache and return the derived `Ripa2Key` for reuse across subsequent
/// scan-batch saves during this unlocked session.
pub fn android_load_cache_for_network_with_key(
    dir: &Path,
    id: &str,
    network: monero_address::Network,
    password: &str,
) -> Result<(Option<OutputCache>, Ripa2Key), String> {
    let path = output_cache_path_for_network(dir, id, network)?;
    let data = match crate::paths::read_confined_bytes(&path) {
        Ok(d) => d,
        Err(_) if !path.exists() => return Ok((None, Ripa2Key::derive_new(password))),
        Err(e) => return Err(e),
    };
    if !data.starts_with(RIPA2_MAGIC) {
        // Handle both Desktop-migrated `RIPC1` caches (sealed with `device.key` during
        // `migration::apply_bundle`) and legacy plaintext JSON caches: unseal, re-seal
        // immediately on disk under `RIPA2` with the verified wallet password, and return!
        let plain_bytes = if is_sealed(&data) {
            unseal_ripc1_for_dir(dir, &data)
                .ok_or_else(|| "Imported RIPC1 cache could not be unsealed with device.key".to_string())?
        } else {
            data
        };
        let cache: OutputCache = serde_json::from_slice(&plain_bytes)
            .map_err(|_| "Legacy/imported Android cache invalid; original retained".to_string())?;
        let key = Ripa2Key::derive_new(password);
        android_save_cache_for_network_with_key(dir, id, network, &cache, &key)?;
        return Ok((Some(cache), key));
    }
    let (cache, key) = open_ripa2_with_key(&data, password)?;
    Ok((Some(cache), key))
}

pub fn android_load_cache_for_network(
    dir: &Path,
    id: &str,
    network: monero_address::Network,
    password: &str,
) -> Result<Option<OutputCache>, String> {
    android_load_cache_for_network_with_key(dir, id, network, password).map(|(cache, _)| cache)
}
