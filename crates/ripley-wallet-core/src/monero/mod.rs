//! Pure-Rust Monero wallet engine powered by `KYC-rip/monero-oxide`.
//!
//! Works identically across native Desktop/Android (`reqwest`/`ArtiTransport`) and
//! browser `wasm32` Web Workers (Fetch API via `HttpTransport`, zero JSPI/SAB/COEP),
//! replacing C++ `monero-ts` with interruptible chunked scanning, multi-account
//! subaddresses, compact encrypted snapshots, and deterministic CLSAG/BP+ sends.

use std::collections::{BTreeMap, HashMap, HashSet};

use curve25519_dalek::constants::ED25519_BASEPOINT_POINT;
use futures::stream::StreamExt;
use monero_address::{AddressType, MoneroAddress, Network, SubaddressIndex};
use monero_daemon_rpc::prelude::*;
use monero_daemon_rpc::{HttpTransport, MoneroDaemon};
use monero_oxide::ed25519::{Point, Scalar};
use monero_oxide::ringct::RctType;
use monero_oxide::transaction::{Input, NotPruned, Transaction};
use monero_wallet::send::{Change, SignableTransaction, TransactionKeys};
use monero_wallet::{OutputWithDecoys, Scanner, ViewPair, WalletOutput};
use rand_core::OsRng;
use serde::{Deserialize, Serialize};
use tiny_keccak::{Hasher, Keccak};
use zeroize::Zeroizing;

use crate::host::NetworkKind;

pub const UNLOCK_CONFIRMATIONS: u64 = 10;
pub const DEFAULT_RING_LEN: u8 = 16;
pub const DEFAULT_SUBADDRESS_LOOKAHEAD: u32 = 50;
pub const DECOY_CONCURRENCY: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreBalance {
    pub total: String,
    pub unlocked: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreSubaddress {
    pub account_index: u32,
    pub index: u32,
    pub address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub used: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreOutputInfo {
    pub id: String,
    pub key_image: String,
    pub amount: String,
    pub is_spent: bool,
    pub is_frozen: bool,
    pub is_unlocked: bool,
    pub account_index: u32,
    pub subaddress_index: u32,
    pub tx_hash: String,
    pub height: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreTxInfo {
    pub hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u64>,
    pub confirmations: u64,
    pub incoming: String,
    pub outgoing: String,
    pub fee: String,
    pub is_incoming: bool,
    pub is_outgoing: bool,
    pub is_confirmed: bool,
    pub is_failed: bool,
    pub is_locked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreCreatedTx {
    pub hash: String,
    pub fee: String,
    pub amount: String,
    pub metadata: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncBatchResult {
    pub scanned_from: u64,
    pub scanned_to: u64,
    pub daemon_height: u64,
    pub new_outputs: usize,
    pub newly_spent: usize,
    pub done: bool,
    pub used_bulk: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredOutput {
    data_hex: String,
    height: u64,
    timestamp: u64,
    key_image_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredOutgoing {
    tx_hash: String,
    height: Option<u64>,
    timestamp: u64,
    amount: u64,
    fee: u64,
    tx_key: Option<String>,
}

/// Compact serializable wallet state encrypted inside `CipherBlob` (far smaller than
/// `wallet2`'s monolithic cache blob).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreSnapshot {
    pub v: u32,
    pub network: NetworkKind,
    pub restore_height: u64,
    pub scan_height: u64,
    pub subaddress_count: BTreeMap<u32, u32>,
    pub labels: BTreeMap<String, String>,
    outputs: Vec<StoredOutput>,
    spent_key_images: Vec<String>,
    frozen_key_images: Vec<String>,
    outgoing: BTreeMap<String, StoredOutgoing>,
    scanned_txids: Vec<String>,
    tx_keys: BTreeMap<String, String>,
}

pub fn keccak256(data: &[u8]) -> [u8; 32] {
    let mut k = Keccak::v256();
    let mut out = [0u8; 32];
    k.update(data);
    k.finalize(&mut out);
    out
}

/// Reduce 32 little-endian bytes modulo ed25519 group order ℓ (Monero's `sc_reduce32`).
pub fn sc_reduce32(raw: &[u8; 32]) -> Zeroizing<Scalar> {
    let dalek = curve25519_dalek::Scalar::from_bytes_mod_order(*raw);
    Zeroizing::new(Scalar::from(dalek))
}

/// Derive Monero `(spend, view)` scalars from a 32-byte private spend key (reduces if needed).
pub fn keys_from_spend_bytes(raw: &[u8; 32]) -> Result<(Zeroizing<Scalar>, Zeroizing<Scalar>), String> {
    let spend = sc_reduce32(raw);
    let spend_bytes = <[u8; 32]>::from(*spend);
    let view_hash = Zeroizing::new(keccak256(&spend_bytes));
    let view = sc_reduce32(&view_hash);
    Ok((spend, view))
}

/// Derive Monero `(spend_hex, view_hex)` from a 64-hex private spend key string.
pub fn keys_from_spend_hex(spend_hex: &str) -> Result<(Zeroizing<Scalar>, Zeroizing<Scalar>), String> {
    let bytes = Zeroizing::new(hex::decode(spend_hex.trim()).map_err(|_| "bad spend key hex")?);
    if bytes.len() != 32 {
        return Err("spend key must be 32 bytes".into());
    }
    let mut arr = Zeroizing::new([0u8; 32]);
    arr.copy_from_slice(&bytes);
    keys_from_spend_bytes(&arr)
}

pub fn to_monero_network(n: NetworkKind) -> Network {
    match n {
        NetworkKind::Mainnet => Network::Mainnet,
        NetworkKind::Stagenet => Network::Stagenet,
        NetworkKind::Testnet => Network::Testnet,
    }
}

pub fn output_id(o: &WalletOutput) -> String {
    format!("{}:{}", hex::encode(o.transaction()), o.index_in_transaction())
}

pub fn output_key_image(spend_key: &Scalar, o: &WalletOutput) -> [u8; 32] {
    let spend_dalek: curve25519_dalek::Scalar = (*spend_key).into();
    let offset_dalek: curve25519_dalek::Scalar = o.key_offset().into();
    let input_key = spend_dalek + offset_dalek;
    let hp: curve25519_dalek::EdwardsPoint =
        Point::biased_hash(o.key().compress().to_bytes()).into();
    Point::from(input_key * hp).compress().to_bytes()
}

pub fn parse_priority(p: u8) -> FeePriority {
    match p {
        1 => FeePriority::Unimportant,
        3 => FeePriority::Elevated,
        4 => FeePriority::Priority,
        _ => FeePriority::Normal,
    }
}

#[derive(Clone)]
struct OwnedEntry {
    output: WalletOutput,
    height: u64,
    timestamp: u64,
    key_image_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StagedRelay {
    tx_hex: String,
    tx_hash: String,
    amount: u64,
    fee: u64,
    tx_key_hex: String,
    spent_key_images: Vec<String>,
}

/// Core in-memory Monero wallet state.
pub struct MoneroCoreWallet {
    network: NetworkKind,
    spend_key: Zeroizing<Scalar>,
    view_key: Zeroizing<Scalar>,
    view_pair: ViewPair,
    restore_height: u64,
    scan_height: u64,
    daemon_height: u64,
    subaddress_count: BTreeMap<u32, u32>,
    labels: BTreeMap<String, String>,
    outputs: Vec<OwnedEntry>,
    output_ids: HashSet<String>,
    spent_key_images: HashSet<String>,
    frozen_key_images: HashSet<String>,
    outgoing: BTreeMap<String, StoredOutgoing>,
    scanned_txids: HashSet<String>,
    tx_keys: BTreeMap<String, String>,
    scanner: Scanner,
    registered_subaddresses: HashSet<(u32, u32)>,
}

impl MoneroCoreWallet {
    pub fn from_spend_hex(
        spend_hex: &str,
        network: NetworkKind,
        restore_height: u64,
    ) -> Result<Self, String> {
        let (spend_key, view_key) = keys_from_spend_hex(spend_hex)?;
        let spend_dalek: curve25519_dalek::Scalar = (*spend_key).into();
        let spend_pub = Point::from(&spend_dalek * ED25519_BASEPOINT_POINT);
        let view_pair = ViewPair::new(spend_pub, view_key.clone())
            .map_err(|e| format!("view pair init failed: {e:?}"))?;
        let mut subaddress_count = BTreeMap::new();
        subaddress_count.insert(0, 1);

        let mut w = Self {
            network,
            spend_key,
            view_key,
            view_pair: view_pair.clone(),
            restore_height,
            scan_height: restore_height,
            daemon_height: restore_height,
            subaddress_count,
            labels: BTreeMap::new(),
            outputs: Vec::new(),
            output_ids: HashSet::new(),
            spent_key_images: HashSet::new(),
            frozen_key_images: HashSet::new(),
            outgoing: BTreeMap::new(),
            scanned_txids: HashSet::new(),
            tx_keys: BTreeMap::new(),
            scanner: Scanner::new(view_pair),
            registered_subaddresses: HashSet::new(),
        };
        w.ensure_lookahead(0, DEFAULT_SUBADDRESS_LOOKAHEAD);
        Ok(w)
    }

    pub fn from_snapshot(spend_hex: &str, snap: CoreSnapshot) -> Result<Self, String> {
        let mut w = Self::from_spend_hex(spend_hex, snap.network, snap.restore_height)?;
        w.scan_height = snap.scan_height.max(snap.restore_height);
        w.daemon_height = w.scan_height;
        if !snap.subaddress_count.is_empty() {
            w.subaddress_count = snap.subaddress_count;
        }
        w.labels = snap.labels;
        w.spent_key_images = snap.spent_key_images.into_iter().collect();
        w.frozen_key_images = snap.frozen_key_images.into_iter().collect();
        w.outgoing = snap.outgoing;
        w.scanned_txids = snap.scanned_txids.into_iter().collect();
        w.tx_keys = snap.tx_keys;

        for so in snap.outputs {
            if let Ok(raw) = hex::decode(&so.data_hex) {
                if let Ok(output) = WalletOutput::read(&mut raw.as_slice()) {
                    let id = output_id(&output);
                    if w.output_ids.insert(id) {
                        if let Some(sub) = output.subaddress() {
                            let acc = sub.account();
                            let next = sub.address().saturating_add(1);
                            let cur = w.subaddress_count.entry(acc).or_insert(1);
                            if next > *cur {
                                *cur = next;
                            }
                        }
                        w.outputs.push(OwnedEntry {
                            output,
                            height: so.height,
                            timestamp: so.timestamp,
                            key_image_hex: so.key_image_hex,
                        });
                    }
                }
            }
        }
        let accounts: Vec<(u32, u32)> = w.subaddress_count.iter().map(|(&a, &c)| (a, c)).collect();
        for (acc, count) in accounts {
            w.ensure_lookahead(acc, count.saturating_add(DEFAULT_SUBADDRESS_LOOKAHEAD));
        }
        Ok(w)
    }

    pub fn to_snapshot(&self, extra_scanned: &[String]) -> CoreSnapshot {
        let mut scanned: HashSet<String> = self.scanned_txids.clone();
        for h in extra_scanned {
            scanned.insert(h.clone());
        }
        let outputs = self
            .outputs
            .iter()
            .filter_map(|e| {
                let mut buf = Vec::new();
                e.output.write(&mut buf).ok()?;
                Some(StoredOutput {
                    data_hex: hex::encode(buf),
                    height: e.height,
                    timestamp: e.timestamp,
                    key_image_hex: e.key_image_hex.clone(),
                })
            })
            .collect();
        CoreSnapshot {
            v: 1,
            network: self.network,
            restore_height: self.restore_height,
            scan_height: self.scan_height,
            subaddress_count: self.subaddress_count.clone(),
            labels: self.labels.clone(),
            outputs,
            spent_key_images: self.spent_key_images.iter().cloned().collect(),
            frozen_key_images: self.frozen_key_images.iter().cloned().collect(),
            outgoing: self.outgoing.clone(),
            scanned_txids: scanned.into_iter().collect(),
            tx_keys: self.tx_keys.clone(),
        }
    }

    pub fn spend_key_hex(&self) -> Zeroizing<String> {
        Zeroizing::new(hex::encode(<[u8; 32]>::from(*self.spend_key)))
    }

    pub fn view_key_hex(&self) -> Zeroizing<String> {
        Zeroizing::new(hex::encode(<[u8; 32]>::from(*self.view_key)))
    }

    pub fn scan_height(&self) -> u64 {
        self.scan_height
    }

    pub fn daemon_height(&self) -> u64 {
        self.daemon_height
    }

    pub fn scanned_txids(&self) -> Vec<String> {
        self.scanned_txids.iter().cloned().collect()
    }

    fn ensure_lookahead(&mut self, account: u32, upto_exclusive: u32) {
        for idx in 0..upto_exclusive {
            if account == 0 && idx == 0 {
                continue;
            }
            if self.registered_subaddresses.insert((account, idx)) {
                if let Some(sub) = SubaddressIndex::new(account, idx) {
                    self.scanner.register_subaddress(sub);
                }
            }
        }
    }

    pub fn address(&self, account: u32, index: u32) -> Result<String, String> {
        let net = to_monero_network(self.network);
        if account == 0 && index == 0 {
            return Ok(self.view_pair.legacy_address(net).to_string());
        }
        let sub = SubaddressIndex::new(account, index).ok_or("invalid subaddress index")?;
        Ok(self.view_pair.subaddress(net, sub).to_string())
    }

    pub fn primary_address(&self) -> Result<String, String> {
        self.address(0, 0)
    }

    pub fn subaddresses(&self, account: u32) -> Result<Vec<CoreSubaddress>, String> {
        let count = *self.subaddress_count.get(&account).unwrap_or(&1);
        let mut used_indices = HashSet::new();
        for o in &self.outputs {
            let (acc, idx) = match o.output.subaddress() {
                Some(s) => (s.account(), s.address()),
                None => (0, 0),
            };
            if acc == account {
                used_indices.insert(idx);
            }
        }
        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let addr = self.address(account, idx)?;
            let label = self.labels.get(&format!("{account}:{idx}")).cloned();
            out.push(CoreSubaddress {
                account_index: account,
                index: idx,
                address: addr,
                label,
                used: used_indices.contains(&idx),
            });
        }
        Ok(out)
    }

    pub fn create_subaddress(
        &mut self,
        account: u32,
        label: Option<String>,
    ) -> Result<CoreSubaddress, String> {
        let count = self.subaddress_count.entry(account).or_insert(1);
        let idx = *count;
        *count = count.saturating_add(1);
        self.ensure_lookahead(account, idx.saturating_add(DEFAULT_SUBADDRESS_LOOKAHEAD));
        if let Some(l) = label.as_ref().filter(|s| !s.is_empty()) {
            self.labels.insert(format!("{account}:{idx}"), l.clone());
        }
        Ok(CoreSubaddress {
            account_index: account,
            index: idx,
            address: self.address(account, idx)?,
            label: label.filter(|s| !s.is_empty()),
            used: false,
        })
    }

    pub fn set_subaddress_label(&mut self, account: u32, index: u32, label: String) {
        let key = format!("{account}:{index}");
        if label.is_empty() {
            self.labels.remove(&key);
        } else {
            self.labels.insert(key, label);
        }
    }

    pub fn freeze_output(&mut self, key_image_hex: &str) {
        self.frozen_key_images.insert(key_image_hex.to_lowercase());
    }

    pub fn thaw_output(&mut self, key_image_hex: &str) {
        self.frozen_key_images.remove(&key_image_hex.to_lowercase());
    }

    pub fn balance(&self, account: u32) -> CoreBalance {
        let tip = self.daemon_height.max(self.scan_height);
        let mut total = 0u64;
        let mut unlocked = 0u64;
        for e in &self.outputs {
            let acc = e.output.subaddress().map(|s| s.account()).unwrap_or(0);
            if acc != account {
                continue;
            }
            if self.spent_key_images.contains(&e.key_image_hex) {
                continue;
            }
            let amt = e.output.commitment().amount;
            total = total.saturating_add(amt);
            let confs = tip.saturating_sub(e.height).saturating_add(1);
            if confs >= UNLOCK_CONFIRMATIONS && !self.frozen_key_images.contains(&e.key_image_hex) {
                unlocked = unlocked.saturating_add(amt);
            }
        }
        CoreBalance {
            total: total.to_string(),
            unlocked: unlocked.to_string(),
        }
    }

    pub fn outputs(&self, account: u32) -> Vec<CoreOutputInfo> {
        let tip = self.daemon_height.max(self.scan_height);
        self.outputs
            .iter()
            .filter_map(|e| {
                let (acc, idx) = match e.output.subaddress() {
                    Some(s) => (s.account(), s.address()),
                    None => (0, 0),
                };
                if acc != account {
                    return None;
                }
                let is_spent = self.spent_key_images.contains(&e.key_image_hex);
                let is_frozen = self.frozen_key_images.contains(&e.key_image_hex);
                let confs = tip.saturating_sub(e.height).saturating_add(1);
                Some(CoreOutputInfo {
                    id: output_id(&e.output),
                    key_image: e.key_image_hex.clone(),
                    amount: e.output.commitment().amount.to_string(),
                    is_spent,
                    is_frozen,
                    is_unlocked: !is_spent && !is_frozen && confs >= UNLOCK_CONFIRMATIONS,
                    account_index: acc,
                    subaddress_index: idx,
                    tx_hash: hex::encode(e.output.transaction()),
                    height: e.height,
                })
            })
            .collect()
    }

    pub fn txs(&self, account: u32) -> Vec<CoreTxInfo> {
        let tip = self.daemon_height.max(self.scan_height);
        let mut by_hash: BTreeMap<String, (Option<u64>, Option<u64>, u64, u64, u64)> = BTreeMap::new();

        for e in &self.outputs {
            let acc = e.output.subaddress().map(|s| s.account()).unwrap_or(0);
            if acc != account {
                continue;
            }
            let hash = hex::encode(e.output.transaction());
            let rec = by_hash
                .entry(hash)
                .or_insert((Some(e.height), Some(e.timestamp), 0, 0, 0));
            rec.2 = rec.2.saturating_add(e.output.commitment().amount);
        }

        for (hash, out) in &self.outgoing {
            let rec = by_hash
                .entry(hash.clone())
                .or_insert((out.height, Some(out.timestamp), 0, 0, 0));
            if rec.0.is_none() {
                rec.0 = out.height;
            }
            rec.3 = rec.3.saturating_add(out.amount);
            rec.4 = rec.4.saturating_add(out.fee);
        }

        let mut list: Vec<CoreTxInfo> = by_hash
            .into_iter()
            .map(|(hash, (height, ts, incoming, outgoing, fee))| {
                let confs = height
                    .map(|h| tip.saturating_sub(h).saturating_add(1))
                    .unwrap_or(0);
                let is_confirmed = height.is_some();
                let is_locked = !is_confirmed || confs < UNLOCK_CONFIRMATIONS;
                CoreTxInfo {
                    hash,
                    height,
                    confirmations: confs,
                    incoming: incoming.to_string(),
                    outgoing: outgoing.to_string(),
                    fee: fee.to_string(),
                    is_incoming: incoming > 0,
                    is_outgoing: outgoing > 0,
                    is_confirmed,
                    is_failed: false,
                    is_locked,
                    timestamp: ts,
                }
            })
            .collect();
        list.sort_by(|a, b| {
            b.height
                .unwrap_or(u64::MAX)
                .cmp(&a.height.unwrap_or(u64::MAX))
                .then_with(|| b.hash.cmp(&a.hash))
        });
        list
    }

    pub fn tx_key(&self, hash: &str) -> Option<String> {
        self.tx_keys.get(&hash.to_lowercase()).cloned()
    }

    fn record_outputs(&mut self, found: Vec<WalletOutput>, height: u64, timestamp: u64) -> usize {
        let mut added = 0usize;
        for output in found {
            let id = output_id(&output);
            if !self.output_ids.insert(id) {
                continue;
            }
            let ki = output_key_image(&self.spend_key, &output);
            let ki_hex = hex::encode(ki);
            if let Some(sub) = output.subaddress() {
                let acc = sub.account();
                let next = sub.address().saturating_add(1);
                let cur = self.subaddress_count.entry(acc).or_insert(1);
                if next > *cur {
                    *cur = next;
                }
                self.ensure_lookahead(acc, next.saturating_add(DEFAULT_SUBADDRESS_LOOKAHEAD));
            }
            self.outputs.push(OwnedEntry {
                output,
                height,
                timestamp,
                key_image_hex: ki_hex,
            });
            added += 1;
        }
        added
    }

    /// Scan one bounded chunk of blocks `[scan_height ..= scan_height + max_blocks - 1]`.
    /// Designed to be called in a loop that can yield/cancel immediately on lock or idle.
    pub async fn sync_batch<T: HttpTransport>(
        &mut self,
        daemon: &MoneroDaemon<T>,
        max_blocks: u64,
        prefer_bulk: bool,
    ) -> Result<SyncBatchResult, String> {
        let latest = daemon
            .latest_block_number()
            .await
            .map_err(|e| format!("get latest block failed: {e:?}"))? as u64;
        self.daemon_height = latest.saturating_add(1);

        if self.scan_height > latest {
            return Ok(SyncBatchResult {
                scanned_from: self.scan_height,
                scanned_to: self.scan_height,
                daemon_height: self.daemon_height,
                new_outputs: 0,
                newly_spent: 0,
                done: true,
                used_bulk: prefer_bulk,
            });
        }

        let start = self.scan_height;
        let end = start.saturating_add(max_blocks.max(1) - 1).min(latest);

        let (blocks, used_bulk) = if prefer_bulk {
            match daemon
                .bulk_scannable_blocks_trusting_node((start as usize)..=(end as usize))
                .await
            {
                Ok(b) => (b, true),
                Err(_) => {
                    let per_end = start.saturating_add(19).min(end);
                    let mut out = Vec::with_capacity((per_end - start + 1) as usize);
                    for h in start..=per_end {
                        let blk = daemon
                            .scannable_block_by_number(h as usize)
                            .await
                            .map_err(|e| format!("block {h} fetch failed: {e:?}"))?;
                        out.push(blk);
                    }
                    (out, false)
                }
            }
        } else {
            let mut out = Vec::with_capacity((end - start + 1) as usize);
            for h in start..=end {
                let blk = daemon
                    .scannable_block_by_number(h as usize)
                    .await
                    .map_err(|e| format!("block {h} fetch failed: {e:?}"))?;
                out.push(blk);
            }
            (out, false)
        };

        let mut new_outputs = 0usize;
        let mut ki_to_tx: HashMap<String, (String, u64, u64)> = HashMap::new();
        let actual_count = blocks.len() as u64;

        for (i, blk) in blocks.iter().enumerate() {
            let height = start + i as u64;
            let ts = blk.block.header.timestamp;
            if let Ok(timelocked) = self.scanner.scan(blk.clone()) {
                let found = timelocked.ignore_additional_timelock();
                if !found.is_empty() {
                    new_outputs += self.record_outputs(found, height, ts);
                }
            }
            for (tx_idx, tx) in blk.transactions.iter().enumerate() {
                let tx_hash = blk
                    .block
                    .transactions
                    .get(tx_idx)
                    .map(hex::encode)
                    .unwrap_or_default();
                for input in &tx.prefix().inputs {
                    if let Input::ToKey { key_image, .. } = input {
                        ki_to_tx.insert(hex::encode(key_image.to_bytes()), (tx_hash.clone(), height, ts));
                    }
                }
            }
        }

        let mut newly_spent = 0usize;
        for e in &self.outputs {
            if let Some((spend_hash, h, ts)) = ki_to_tx.get(&e.key_image_hex) {
                if self.spent_key_images.insert(e.key_image_hex.clone()) {
                    newly_spent += 1;
                }
                let entry = self.outgoing.entry(spend_hash.clone()).or_insert(StoredOutgoing {
                    tx_hash: spend_hash.clone(),
                    height: Some(*h),
                    timestamp: *ts,
                    amount: 0,
                    fee: 0,
                    tx_key: None,
                });
                entry.height = Some(*h);
                if entry.amount == 0 {
                    entry.amount = entry.amount.saturating_add(e.output.commitment().amount);
                }
            }
        }

        let scanned_to = start.saturating_add(actual_count);
        self.scan_height = scanned_to;

        Ok(SyncBatchResult {
            scanned_from: start,
            scanned_to,
            daemon_height: self.daemon_height,
            new_outputs,
            newly_spent,
            done: scanned_to > latest,
            used_bulk,
        })
    }

    /// Query daemon `/is_key_image_spent` for a list of 64-hex key images (returns 0/1/2 per item).
    pub async fn key_image_statuses<T: HttpTransport>(
        &mut self,
        daemon: &MoneroDaemon<T>,
        key_images: &[String],
    ) -> Result<Vec<u8>, String> {
        if key_images.is_empty() {
            return Ok(vec![]);
        }
        #[derive(Serialize)]
        struct Req<'a> {
            key_images: &'a [String],
        }
        #[derive(Deserialize)]
        struct Resp {
            spent_status: Vec<u8>,
        }
        let body = serde_json::to_string(&Req { key_images }).map_err(|e| e.to_string())?;
        let raw_json = daemon
            .rpc_call("is_key_image_spent", Some(body), 1024 * 1024)
            .await
            .map_err(|e| format!("is_key_image_spent failed: {e:?}"))?;
        let resp: Resp = serde_json::from_str(&raw_json)
            .map_err(|e| format!("is_key_image_spent parse failed: {e}"))?;
        for (ki, &status) in key_images.iter().zip(resp.spent_status.iter()) {
            if status != 0 {
                self.spent_key_images.insert(ki.to_lowercase());
            }
        }
        Ok(resp.spent_status)
    }

    /// Prepare & sign a single-destination send (or sweep-all when `amount_opt` is `None`),
    /// returning serialized relay metadata without broadcasting yet.
    pub async fn create_or_sweep_tx<T: HttpTransport>(
        &self,
        daemon: &MoneroDaemon<T>,
        account: u32,
        destination_str: &str,
        amount_opt: Option<u64>,
        priority: u8,
    ) -> Result<CoreCreatedTx, String> {
        let dest = MoneroAddress::from_str(to_monero_network(self.network), destination_str)
            .map_err(|e| format!("invalid Monero address: {e:?}"))?;
        let tip = daemon
            .latest_block_number()
            .await
            .map_err(|e| format!("latest block failed: {e:?}"))?;
        let tip_u64 = tip as u64;

        let mut spendable: Vec<WalletOutput> = self
            .outputs
            .iter()
            .filter(|e| {
                let acc = e.output.subaddress().map(|s| s.account()).unwrap_or(0);
                let confs = tip_u64.saturating_sub(e.height).saturating_add(1);
                acc == account
                    && !self.spent_key_images.contains(&e.key_image_hex)
                    && !self.frozen_key_images.contains(&e.key_image_hex)
                    && confs >= UNLOCK_CONFIRMATIONS
            })
            .map(|e| e.output.clone())
            .collect();

        if spendable.is_empty() {
            return Err("No unlocked balance available".into());
        }

        // Largest-first coin selection for regular sends; all unlocked for sweeps.
        spendable.sort_by(|a, b| b.commitment().amount.cmp(&a.commitment().amount));
        let fee_rate = daemon
            .fee_rate(parse_priority(priority), 500_000)
            .await
            .map_err(|e| format!("fee rate failed: {e:?}"))?;

        let selected: Vec<WalletOutput> = match amount_opt {
            None => spendable,
            Some(target) => {
                if target == 0 {
                    return Err("Amount must be greater than zero".into());
                }
                // Conservative initial buffer for fees (~0.0005 XMR) before exact fee check.
                let mut acc = 0u64;
                let mut chosen = Vec::new();
                for o in spendable {
                    acc = acc.saturating_add(o.commitment().amount);
                    chosen.push(o);
                    if acc >= target.saturating_add(500_000_000) {
                        break;
                    }
                }
                if acc <= target {
                    return Err("Insufficient unlocked balance".into());
                }
                chosen
            }
        };

        let spent_key_images: Vec<String> = selected
            .iter()
            .map(|o| hex::encode(output_key_image(&self.spend_key, o)))
            .collect();

        let inputs_with_decoys: Vec<OutputWithDecoys> = futures::stream::iter(selected.into_iter())
            .map(|input| async move {
                let mut rng = OsRng;
                OutputWithDecoys::new(&mut rng, daemon, DEFAULT_RING_LEN, tip, input).await
            })
            .buffered(DECOY_CONCURRENCY)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("decoy selection failed: {e:?}"))?;

        let spend_compressed = self.view_pair.spend().compress();
        let outgoing_view_key = Zeroizing::new(spend_compressed.to_bytes());
        let iks: Vec<(Point, Point)> = inputs_with_decoys
            .iter()
            .map(|o| (o.key(), o.commitment().commit()))
            .collect();
        let tx_key_hex = TransactionKeys::new(&outgoing_view_key, iks)
            .next()
            .map(|k| hex::encode(<[u8; 32]>::from(*k)))
            .unwrap_or_default();

        let (payments, change, send_amount) = match amount_opt {
            Some(amt) => (vec![(dest, amt)], Change::new(self.view_pair.clone(), None), amt),
            None => {
                let total_in: u64 = inputs_with_decoys
                    .iter()
                    .map(|i| i.commitment().amount)
                    .sum();
                // For sweep-all, send everything to `dest` via `Change::new` with zero payments?
                // Use MoneroAddress directly via single payment after computing necessary fee.
                let probe = SignableTransaction::new(
                    RctType::ClsagBulletproofPlus,
                    outgoing_view_key.clone(),
                    inputs_with_decoys.clone(),
                    vec![(dest, 1)],
                    Change::new(self.view_pair.clone(), None),
                    vec![],
                    fee_rate,
                )
                .map_err(|e| format!("sweep fee estimate failed: {e:?}"))?;
                let fee = probe.necessary_fee();
                if total_in <= fee {
                    return Err("Balance is too small to cover the network fee".into());
                }
                let sweep_amt = total_in - fee;
                (vec![(dest, sweep_amt)], Change::new(self.view_pair.clone(), None), sweep_amt)
            }
        };

        let signable = SignableTransaction::new(
            RctType::ClsagBulletproofPlus,
            outgoing_view_key,
            inputs_with_decoys,
            payments,
            change,
            vec![],
            fee_rate,
        )
        .map_err(|e| format!("transaction build failed: {e:?}"))?;

        let fee = signable.necessary_fee();
        let mut rng = OsRng;
        let signed = signable
            .sign(&mut rng, &self.spend_key)
            .map_err(|e| format!("transaction signing failed: {e:?}"))?;
        let tx_hash = hex::encode(signed.hash());
        let tx_bytes = signed.serialize();

        let staged = StagedRelay {
            tx_hex: hex::encode(tx_bytes),
            tx_hash: tx_hash.clone(),
            amount: send_amount,
            fee,
            tx_key_hex: tx_key_hex.clone(),
            spent_key_images,
        };
        let metadata = serde_json::to_string(&staged).map_err(|e| e.to_string())?;

        Ok(CoreCreatedTx {
            hash: tx_hash,
            fee: fee.to_string(),
            amount: send_amount.to_string(),
            metadata,
            key: (!tx_key_hex.is_empty()).then_some(tx_key_hex),
        })
    }

    /// Broadcast a previously prepared & signed transaction blob and mark its inputs spent.
    pub async fn relay_tx<T: HttpTransport>(
        &mut self,
        daemon: &MoneroDaemon<T>,
        metadata_json: &str,
        now_secs: u64,
    ) -> Result<String, String> {
        let staged: StagedRelay =
            serde_json::from_str(metadata_json).map_err(|_| "invalid staged tx metadata")?;
        let raw = hex::decode(&staged.tx_hex).map_err(|_| "invalid tx hex")?;
        let tx = Transaction::<NotPruned>::read(&mut raw.as_slice())
            .map_err(|e| format!("tx decode failed: {e:?}"))?;
        daemon
            .publish_transaction(&tx)
            .await
            .map_err(|e| format!("transaction was rejected: {e:?}"))?;

        for ki in staged.spent_key_images {
            self.spent_key_images.insert(ki);
        }
        if !staged.tx_key_hex.is_empty() {
            self.tx_keys
                .insert(staged.tx_hash.clone(), staged.tx_key_hex.clone());
        }
        self.outgoing.insert(
            staged.tx_hash.clone(),
            StoredOutgoing {
                tx_hash: staged.tx_hash.clone(),
                height: None,
                timestamp: now_secs,
                amount: staged.amount,
                fee: staged.fee,
                tx_key: (!staged.tx_key_hex.is_empty()).then_some(staged.tx_key_hex),
            },
        );
        Ok(staged.tx_hash)
    }

    /// Validate a Monero recipient address offline against this wallet's network.
    pub fn validate_address(&self, address: &str) -> bool {
        MoneroAddress::from_str(to_monero_network(self.network), address).is_ok()
    }

    pub fn address_type(&self, address: &str) -> Option<&'static str> {
        let parsed = MoneroAddress::from_str(to_monero_network(self.network), address).ok()?;
        Some(match parsed.kind() {
            AddressType::Legacy => "primary",
            AddressType::LegacyIntegrated(_) => "integrated",
            AddressType::Subaddress => "subaddress",
            _ => "other",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_monero_seed_vector_matches_ripley_os() {
        // Exact golden vector from `ripley-os/src/os/wallet/moneroSeed.test.ts`
        let spend_hex = "c0af65c0dd837e666b9d0dfed62745f4df35aed7ea619b2798a709f0fe545403";
        let expected_view = "513ba91c538a5a9069e0094de90e927c0cd147fa10428ce3ac1afd49f63e3b01";
        let w = MoneroCoreWallet::from_spend_hex(spend_hex, NetworkKind::Mainnet, 3_200_000).unwrap();
        assert_eq!(w.spend_key_hex().as_str(), spend_hex);
        assert_eq!(w.view_key_hex().as_str(), expected_view);
        let primary = w.primary_address().unwrap();
        assert!(primary.starts_with('4'));
        assert!(w.validate_address(&primary));
        assert_eq!(w.address_type(&primary), Some("primary"));

        let sub1 = w.address(0, 1).unwrap();
        assert!(sub1.starts_with('8'));
        assert_eq!(w.address_type(&sub1), Some("subaddress"));
    }

    #[test]
    fn snapshot_roundtrip_preserves_labels_and_heights() {
        let spend_hex = "c0af65c0dd837e666b9d0dfed62745f4df35aed7ea619b2798a709f0fe545403";
        let mut w = MoneroCoreWallet::from_spend_hex(spend_hex, NetworkKind::Mainnet, 3_300_000).unwrap();
        let sub = w.create_subaddress(0, Some("Donations".into())).unwrap();
        assert_eq!(sub.index, 1);
        assert_eq!(sub.label.as_deref(), Some("Donations"));

        let snap = w.to_snapshot(&["abc123".into()]);
        let w2 = MoneroCoreWallet::from_snapshot(spend_hex, snap).unwrap();
        let subs = w2.subaddresses(0).unwrap();
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[1].address, sub.address);
        assert_eq!(subs[1].label.as_deref(), Some("Donations"));
        assert!(w2.scanned_txids().contains(&"abc123".to_string()));
    }
}
