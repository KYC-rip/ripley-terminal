//! Offline (sign-only) spending: envelope encode/decode + verification helpers.
//!
//! Two-device flow — the hot (online) device prepares and broadcasts, the cold
//! (offline) device signs, and the spend key never leaves the cold device:
//!   1. hot: prepare_transfer stages the spend → `unsigned` envelope
//!   2. cold: sign_offline_transfer verifies ownership (fail-closed) → signs → `signed` envelope
//!   3. hot: import_signed_transfer verifies the signed tx against the staged record
//!      (ring-offset multiset bijection) → native confirm → broadcast → commit
//!
//! Envelope shape (the shell half of docs/offline-signing-plan.md §5.1):
//!   { "m": "RLYX1", "v": 2, "k": "unsigned"|"signed"|"watchonly",
//!     "tx": "<hex payload>", "n": 0, "c": "crc32", "ts": ms,
//!     "meta": { to, amount, fee, account, txKey } }   // meta is display-only
//! The `tx` payload of every kind is hex-encoded (QR alphanumeric mode friendly).

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use monero_address::Network;
use monero_oxide::transaction::{Input, Transaction};
use monero_wallet::send::{ChangeEnum, InternalPayment, SignableTransaction};
use monero_wallet::ViewPair;

pub const ENVELOPE_MAGIC: &str = "RLYX1";
pub const ENVELOPE_VERSION: u32 = 2;

pub const KIND_UNSIGNED: &str = "unsigned";
pub const KIND_SIGNED: &str = "signed";
pub const KIND_WATCHONLY: &str = "watchonly";

/// Envelope meta is display-only on the cold device: the cold shell re-parses the
/// SignableTransaction for the authoritative destination/change/fee display.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct EnvelopeMeta {
    #[serde(default)]
    pub to: Vec<String>,
    /// XMR string, display-only.
    #[serde(default)]
    pub amount: String,
    /// XMR string, display-only.
    #[serde(default)]
    pub fee: String,
    #[serde(default)]
    pub account: u32,
    /// Join key (keccak of the unsigned signable bytes, see state::tx_meta_key).
    /// Echoed back in the `signed` envelope so the hot device can relink the
    /// signed tx to the staged spend it was prepared against.
    #[serde(default)]
    pub tx_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Envelope {
    pub m: String,
    pub v: u32,
    pub k: String,
    pub tx: String,
    /// Expected frames for a fountain-coded QR stream (0 = single QR / file / clipboard).
    pub n: u32,
    /// CRC32 (lowercase hex) over the DECODED payload bytes.
    pub c: String,
    /// Created (ms). Informational freshness, NOT an expiry — Monero txs don't expire.
    pub ts: u64,
    #[serde(default)]
    pub meta: EnvelopeMeta,
}

/// Watch-only payload (kind `watchonly`): view-key scalar + PUBLIC spend point.
/// The field is `spendPublicKeyHex` — never `spendKeyHex` (one careless rename
/// away from exfiltrating the private key).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WatchOnlyPayload {
    pub view_key_hex: String,
    pub spend_public_key_hex: String,
    pub address: String,
}

/// The cold side's parsed view of a prepared transaction (destinations, change,
/// fee) — built ONLY from the signable, never from envelope `meta`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OfflineSummary {
    /// Explicit destinations (address, atomic units).
    pub destinations: Vec<(String, u64)>,
    /// Owned change output (address, atomic units) when present.
    pub change: Option<(String, u64)>,
    /// Fee in atomic units.
    pub fee: u64,
    pub account: u32,
    pub input_count: usize,
}

/// Lightweight shape of the prepared tx retained on the HOT side from the
/// prepare step, keyed by the same `tx_meta_key` as the staged spend. The
/// signed envelope is verified against THIS (input-count/output-shape/change
/// flag), not against any renderer-supplied fields, so a swapped or tampered
/// envelope can never masquerade as the staged transaction.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StagedTransferMeta {
    pub account: u32,
    pub payment_count: usize,
    pub input_count: usize,
    pub has_change: bool,
    /// Hex of the serialized SignableTransaction the hot side prepared — the
    /// authoritative material for the ring-multiset verification of the signed
    /// envelope (never the renderer-supplied envelope's own unsigned copy).
    pub unsigned_tx_hex: String,
    /// Atomic units; display-only, used for the hot-side confirmation dialog.
    pub amount: String,
    pub fee: String,
}

/// Build the `watchonly` envelope (JSON payload hex-encoded into `tx`). The
/// payload is the view key + PUBLIC spend point — deliberately never the spend
/// key, so the envelope is safe to transport over any channel.
pub fn encode_watch_only_payload(p: &WatchOnlyPayload) -> Result<String, String> {
    let json = serde_json::to_string(p).map_err(|e| format!("Watch-only payload: {}", e))?;
    encode_envelope(KIND_WATCHONLY, hex::encode(json.as_bytes()), EnvelopeMeta::default())
}

/// Parse + validate a `watchonly` envelope back into its payload.
pub fn decode_watch_only_payload(env: &Envelope) -> Result<WatchOnlyPayload, String> {
    if env.k != KIND_WATCHONLY {
        return Err(format!("Not a watch-only envelope (kind {})", env.k));
    }
    let payload = envelope_payload(env)?;
    serde_json::from_slice(&payload).map_err(|e| format!("Invalid watch-only payload: {}", e))
}

/// CRC32 (IEEE 802.3). Payloads are a few KB; the table-less bitwise form is
/// plenty fast and dependency-free.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

pub fn crc32_hex(data: &[u8]) -> String {
    format!("{:08x}", crc32(data))
}

pub fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    hex::decode(s).map_err(|e| format!("Invalid hex payload: {}", e))
}

/// Build an envelope around a hex payload. `ts` = now (ms); `n` = 0 (single unit).
pub fn encode_envelope(
    kind: &str,
    payload_hex: String,
    meta: EnvelopeMeta,
) -> Result<String, String> {
    let payload = decode_hex(&payload_hex)?;
    let env = Envelope {
        m: ENVELOPE_MAGIC.to_string(),
        v: ENVELOPE_VERSION,
        k: kind.to_string(),
        tx: payload_hex,
        n: 0,
        c: crc32_hex(&payload),
        ts: chrono::Utc::now().timestamp_millis().max(0) as u64,
        meta,
    };
    serde_json::to_string(&env).map_err(|e| format!("Envelope encode failed: {}", e))
}

/// Parse + verify an envelope: magic, version, kind, and the payload CRC.
pub fn decode_envelope(json: &str) -> Result<Envelope, String> {
    let env: Envelope =
        serde_json::from_str(json).map_err(|e| format!("Invalid envelope JSON: {}", e))?;
    if env.m != ENVELOPE_MAGIC {
        return Err(format!("Not a Ripley envelope (magic {} != {})", env.m, ENVELOPE_MAGIC));
    }
    if env.v != ENVELOPE_VERSION {
        return Err(format!(
            "Unsupported envelope version {} (expected {})",
            env.v, ENVELOPE_VERSION
        ));
    }
    let payload = decode_hex(&env.tx)?;
    let expect = crc32_hex(&payload);
    if !env.c.eq_ignore_ascii_case(&expect) {
        return Err(format!(
            "Envelope checksum mismatch (got {}, expected {}) — payload corrupted",
            env.c, expect
        ));
    }
    Ok(env)
}

/// The decoded payload bytes of a verified envelope.
pub fn envelope_payload(env: &Envelope) -> Result<Vec<u8>, String> {
    decode_hex(&env.tx)
}

/// Ring key offsets of a prepared transaction's inputs, each ring sorted, the
/// outer list sorted — the canonical form for multiset comparison. Offsets are
/// Canonical form of a ring set for multiset comparison: each ring sorted
/// internally (wire key_offsets are delta-encoded relative orderings), then the
/// rings sorted as a whole — so ordering differences introduced anywhere
/// (e.g. the signer re-sorting inputs by key image) compare equal.
fn canonical_rings(rings: Vec<Vec<u64>>) -> Vec<Vec<u64>> {
    let mut rings = rings;
    for r in &mut rings {
        r.sort_unstable();
    }
    rings.sort();
    rings
}

/// Ring key offsets of a prepared (unsigned) transaction's real inputs. The
/// decoys' offsets are the authoritative ring membership — stored internally as
/// relative/delta-encoded (byte-identical to the wire `key_offsets`), so this is
/// EXACTLY the ring membership of the signed tx's inputs.
pub fn signable_ring_offsets(s: &SignableTransaction) -> Vec<Vec<u64>> {
    canonical_rings(
        s.real_inputs()
            .iter()
            .map(|i| i.decoys().offsets().to_vec())
            .collect(),
    )
}

/// Ring key offsets of a signed transaction's inputs, in the same canonical form.
pub fn signed_ring_offsets(tx: &Transaction) -> Vec<Vec<u64>> {
    canonical_rings(
        tx.prefix()
            .inputs
            .iter()
            .map(|i| match i {
                Input::ToKey { key_offsets, .. } => key_offsets.clone(),
                // Miner inputs never appear in a wallet-signed tx; an empty ring can
                // never equal a real ring, so a forged Gen input is refused.
                Input::Gen(_) => Vec::new(),
            })
            .collect(),
    )
}

/// Sum of the real inputs' commitments (atomic units) the prepared tx spends.
pub fn signable_input_sum(s: &SignableTransaction) -> u64 {
    s.real_inputs()
        .iter()
        .fold(0u64, |acc, i| acc.saturating_add(i.commitment().amount))
}

/// Sum of the explicit (non-change) payment amounts (atomic units).
pub fn payment_sum(s: &SignableTransaction) -> u64 {
    s.payments()
        .iter()
        .fold(0u64, |acc, p| match p {
            InternalPayment::Payment(_, amt) => acc.saturating_add(*amt),
            InternalPayment::Change(_) => acc,
        })
}

/// Constant-time 32-byte equality helper for compressed public key / scalar byte slices.
fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Core `[R2]` change-ownership validator over `InternalPayment` entries.
/// Fail-closed:
/// - Rejects if there is more than 1 `InternalPayment::Change(_)` entry.
/// - Rejects if ANY `InternalPayment::Change(_)` is not `ChangeEnum::Standard`
///   (e.g. `ChangeEnum::AddressOnly` or `ChangeEnum::Guaranteed`, alone or paired
///   alongside a `ChangeEnum::Standard` decoy, is explicitly refused).
/// - On `ChangeEnum::Standard { view_pair, subaddress }`, verifies BOTH:
///   1. `view_pair.spend().compress() == our_view_pair.spend().compress()`
///   2. View-key equality (`view_pair == our_view_pair`, which compares the private
///      `Zeroizing<Scalar>` view scalar in constant time inside `monero-wallet`,
///      plus constant-time `Zeroizing<[u8; 32]>` comparison of the derived view point).
/// Returns `Ok(Some((change_address, account_index)))` when one verified `Standard`
/// change entry exists, or `Ok(None)` when there is no change output (sweep shape).
fn verify_payments_change_ownership(
    payments: &[InternalPayment],
    our_view_pair: &ViewPair,
    network: Network,
) -> Result<Option<(String, u32)>, String> {
    let mut change_count = 0usize;
    let mut verified_change: Option<(String, u32)> = None;

    for p in payments {
        let InternalPayment::Change(change) = p else {
            continue;
        };
        change_count += 1;
        if change_count > 1 {
            return Err(
                "REFUSED: transaction contains multiple change outputs".to_string()
            );
        }
        match change {
            ChangeEnum::Standard {
                view_pair,
                subaddress,
            } => {
                if view_pair.spend().compress() != our_view_pair.spend().compress() {
                    return Err(
                        "REFUSED: this transaction's change output does not belong to this wallet \
                         (change would be sent to a different spend key)"
                            .to_string(),
                    );
                }
                // Verify the view key matches ours as well: a compromised hot wallet
                // supplying `ViewPair::new(our_spend, attacker_view)` would otherwise
                // divert change to an attacker-controlled subaddress / stealth derivation
                // the cold wallet can never detect or spend.
                // `ViewPair::eq` performs `ConstantTimeEq` over the private `Zeroizing<Scalar>`
                // view scalar directly; we also compare the derived view public key bytes
                // wrapped in `Zeroizing`.
                let their_view_bytes = Zeroizing::new(view_pair.view().compress().to_bytes());
                let our_view_bytes = Zeroizing::new(our_view_pair.view().compress().to_bytes());
                if view_pair != our_view_pair || !ct_eq_32(&their_view_bytes, &our_view_bytes) {
                    return Err(
                        "REFUSED: this transaction's change output does not belong to this wallet \
                         (change view key does not match)"
                            .to_string(),
                    );
                }
                let (addr, acct) = match subaddress {
                    Some(sub) => (
                        view_pair.subaddress(network, *sub).to_string(),
                        sub.account(),
                    ),
                    None => (view_pair.legacy_address(network).to_string(), 0),
                };
                verified_change = Some((addr, acct));
            }
            ChangeEnum::AddressOnly(_) => {
                return Err(
                    "REFUSED: transaction uses an unverifiable AddressOnly change output"
                        .to_string(),
                );
            }
            ChangeEnum::Guaranteed { .. } => {
                return Err(
                    "REFUSED: transaction uses an unsupported Guaranteed change output"
                        .to_string(),
                );
            }
        }
    }

    Ok(verified_change)
}

/// Whether the change output (if any) returns to `our_view_pair` on `network` —
/// the `[R2]` change-theft guard. Fail-closed on >1 change entries, any non-Standard
/// change (`AddressOnly` / `Guaranteed`), spend-key mismatch, or view-key mismatch.
/// (`Change::fingerprintable(None)` — the sweep shape — produces NO change output,
/// which is valid provided the `[R3]` fee bound in `verify_before_sign` holds.)
pub fn verify_change_ownership(
    s: &SignableTransaction,
    our_view_pair: &ViewPair,
    network: Network,
) -> Result<(), String> {
    verify_payments_change_ownership(s.payments(), our_view_pair, network).map(|_| ())
}

/// The fee this transaction will actually pay, computed cold-side from the
/// signable alone (self-contained, no network): with a change output the fee is
/// exactly `necessary_fee()`; without one (sweep shape) all residue is shunted
/// to the fee. The [R3] inflation bound is `actual ≤ 5 × necessary_fee()`.
pub fn expected_fee(s: &SignableTransaction) -> u64 {
    let has_change = s
        .payments()
        .iter()
        .any(|p| matches!(p, InternalPayment::Change(_)));
    if has_change {
        s.necessary_fee()
    } else {
        signable_input_sum(s).saturating_sub(payment_sum(s))
    }
}

/// Full cold-side verification of a prepared transaction before signing.
/// Refuses (Err) on ANY of:
///   - >1 change outputs, non-Standard (`AddressOnly`) change, spend-key mismatch, or view-key mismatch
///   - zero explicit payments (nothing the user asked for)
///   - a payment amount of 0
///   - an empty input set
///   - inputs insufficient to cover `payments + fee` (no saturating underflow)
///   - `fee > 5 * s.necessary_fee()` (`[R3]` fee-inflation bound)
pub fn verify_before_sign(
    s: &SignableTransaction,
    our_view_pair: &ViewPair,
    network: Network,
) -> Result<OfflineSummary, String> {
    verify_change_ownership(s, our_view_pair, network)?;
    let verified_change = verify_payments_change_ownership(s.payments(), our_view_pair, network)?;

    let mut destinations = Vec::new();
    for p in s.payments() {
        match p {
            InternalPayment::Payment(addr, amt) => {
                if *amt == 0 {
                    return Err("REFUSED: transaction contains a zero-amount payment".into());
                }
                destinations.push((addr.to_string(), *amt));
            }
            InternalPayment::Change(_) => {}
        }
    }
    if destinations.is_empty() {
        return Err("REFUSED: transaction has no explicit destinations".into());
    }
    let inputs = s.real_inputs();
    if inputs.is_empty() {
        return Err("REFUSED: transaction spends no inputs".into());
    }

    let input_sum = signable_input_sum(s);
    let pay_sum = payment_sum(s);
    let necessary = s.necessary_fee();
    let fee = expected_fee(s);

    if fee < necessary {
        return Err(format!(
            "REFUSED: transaction fee ({fee}) is less than necessary network fee ({necessary})"
        ));
    }
    let max_fee = necessary.saturating_mul(5);
    if fee > max_fee {
        return Err(format!(
            "REFUSED: transaction fee ({fee}) exceeds 5x necessary fee bound ({max_fee})"
        ));
    }
    let required = pay_sum
        .checked_add(fee)
        .ok_or_else(|| "REFUSED: transaction output + fee sum overflows u64".to_string())?;
    if input_sum < required {
        return Err(format!(
            "REFUSED: transaction inputs ({input_sum}) do not cover payments + fee ({required})"
        ));
    }

    let (change, account) = if let Some((_verified_addr, acct)) = verified_change {
        let change_amount = input_sum - required;
        let addr = change_address(s, network)?;
        (Some((addr, change_amount)), acct)
    } else {
        (None, 0)
    };

    Ok(OfflineSummary {
        destinations,
        change,
        fee,
        account,
        input_count: inputs.len(),
    })
}

/// The address the change output returns to on `network` (Standard change → the
/// wallet's subaddress/primary). Refused when the change spec isn't Standard.
fn change_address(s: &SignableTransaction, network: Network) -> Result<String, String> {
    for p in s.payments() {
        if let InternalPayment::Change(ChangeEnum::Standard {
            view_pair,
            subaddress,
        }) = p
        {
            return Ok(match subaddress {
                Some(sub) => view_pair.subaddress(network, *sub).to_string(),
                None => view_pair.legacy_address(network).to_string(),
            });
        }
    }
    Err("REFUSED: cannot determine the change destination".into())
}

/// [R3] The hot-side prefix verification: prove the SIGNED tx is exactly the
/// STAGED signable, signed. Fail-closed on ANY mismatch — there is no proceed
/// path on failure:
///   1. multiset bijection over ring key offsets (order-agnostic — signing
///      re-sorts inputs by key image, so positional comparison would false-fail)
///   2. output count == explicit payments + 1 (change) — no output added/dropped
///   3. every input is a ToKey with a populated ring (≥ 2 members)
///   4. no additional timelock
/// NOT key images: a watch-only hot wallet can't compute them, and a malicious
/// cold signer can only move its own coins (same wallet), never the destinations.
pub fn verify_signed_against_staged(
    signed: &Transaction,
    staged: &SignableTransaction,
) -> Result<(), String> {
    if signed_ring_offsets(signed) != signable_ring_offsets(staged) {
        return Err(
            "REFUSED: signed transaction's ring membership differs from the prepared \
             transaction — refusing to broadcast a different spend"
                .to_string(),
        );
    }

    let expected_outputs = staged
        .payments()
        .iter()
        .filter(|p| matches!(p, InternalPayment::Payment(_, _)))
        .count()
        + usize::from(
            staged
                .payments()
                .iter()
                .any(|p| matches!(p, InternalPayment::Change(_))),
        );
    if signed.prefix().outputs.len() != expected_outputs {
        return Err(format!(
            "REFUSED: signed transaction has {} outputs, prepared had {}",
            signed.prefix().outputs.len(),
            expected_outputs
        ));
    }

    for input in &signed.prefix().inputs {
        match input {
            Input::ToKey { key_offsets, .. } if key_offsets.len() >= 2 => {}
            _ => {
                return Err(
                    "REFUSED: signed transaction contains an invalid ring input".to_string()
                );
            }
        }
    }

    use monero_oxide::transaction::Timelock;
    if signed.prefix().additional_timelock != Timelock::None {
        return Err("REFUSED: signed transaction has an additional timelock".to_string());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32_hex(b"abc"), "352441c2");
    }

    #[test]
    fn envelope_roundtrip_and_corruption() {
        let env = encode_envelope(KIND_WATCHONLY, hex::encode(b"hello".to_vec()), EnvelopeMeta::default())
            .expect("encode");
        let decoded = decode_envelope(&env).expect("decode");
        assert_eq!(decoded.k, KIND_WATCHONLY);
        assert_eq!(envelope_payload(&decoded).unwrap(), b"hello");

        // Deterministic corruption: clobber the checksum field regardless of its value.
        let mut tampered: serde_json::Value = serde_json::from_str(&env).expect("valid json");
        tampered["c"] = serde_json::Value::String("00000000".into());
        assert!(decode_envelope(&tampered.to_string()).is_err());

        let wrong_magic = env.replace(ENVELOPE_MAGIC, "XXXXX");
        assert!(decode_envelope(&wrong_magic).is_err());
    }

    #[test]
    fn envelope_rejects_unknown_version() {
        let env = encode_envelope(KIND_WATCHONLY, hex::encode([1u8, 2, 3]), EnvelopeMeta::default())
            .expect("encode");
        let bumped = env.replace("\"v\":2", "\"v\":9");
        assert!(decode_envelope(&bumped).is_err());
    }

    #[test]
    fn watch_only_payload_roundtrips() {
        let p = WatchOnlyPayload {
            view_key_hex: "aa".repeat(32),
            spend_public_key_hex: "bb".repeat(32),
            address: "4ABC".to_string(),
        };
        let env = encode_watch_only_payload(&p).expect("encode");
        let back = decode_watch_only_payload(&decode_envelope(&env).expect("decode"))
            .expect("decode payload");
        assert_eq!(back, p);
        // A non-watchonly envelope must not decode as a watch-only payload.
        let unsigned =
            encode_envelope(KIND_UNSIGNED, hex::encode(b"x"), EnvelopeMeta::default())
                .expect("encode");
        assert!(decode_watch_only_payload(&decode_envelope(&unsigned).expect("decode")).is_err());
    }

    #[test]
    fn canonical_rings_are_order_independent() {
        // Three inputs, two of them sharing an identical ring, with the inputs
        // presented in a different order and one ring's internal order reversed —
        // the exact kinds of reordering signing introduces (inputs re-sorted by
        // key image). The canonical forms must still compare equal.
        let a = canonical_rings(vec![vec![9, 1, 5], vec![3, 7], vec![9, 1, 5]]);
        let b = canonical_rings(vec![vec![1, 9, 5], vec![9, 5, 1], vec![7, 3]]);
        assert_eq!(a, b);

        // A genuinely different ring set must differ.
        let c = canonical_rings(vec![vec![9, 1, 5], vec![3, 7], vec![9, 1, 6]]);
        assert_ne!(a, c);
    }

    // ---- F-202 cold-signer offline verification tests -----------------------

    use curve25519_dalek::constants::ED25519_BASEPOINT_POINT;
    use monero_address::{MoneroAddress, SubaddressIndex};
    use monero_daemon_rpc::prelude::FeeRate;
    use monero_oxide::ed25519::{Commitment, Point, Scalar};
    use monero_oxide::ringct::clsag::Decoys;
    use monero_oxide::ringct::RctType;
    use monero_wallet::send::Change;
    use monero_wallet::OutputWithDecoys;

    fn make_view_pair(spend_seed: u64, view_seed: u64) -> ViewPair {
        let spend_scalar = curve25519_dalek::Scalar::from(spend_seed);
        let spend_point = Point::from(&spend_scalar * ED25519_BASEPOINT_POINT);
        let view_scalar = Zeroizing::new(Scalar::from(curve25519_dalek::Scalar::from(view_seed)));
        ViewPair::new(spend_point, view_scalar).expect("torsion-free ViewPair")
    }

    fn make_owd(seed: u64, amount: u64) -> OutputWithDecoys {
        let key_point = Point::from(&curve25519_dalek::Scalar::from(seed) * ED25519_BASEPOINT_POINT);
        let key_offset = Scalar::from(curve25519_dalek::Scalar::from(seed + 100));
        let mask = Scalar::from(curve25519_dalek::Scalar::from(seed + 200));
        let commitment = Commitment::new(mask, amount);
        let commit_point = commitment.commit();

        let mut ring = Vec::with_capacity(16);
        for i in 0..16u64 {
            let p = if i == 0 {
                key_point
            } else {
                Point::from(&curve25519_dalek::Scalar::from(seed * 31 + i + 1) * ED25519_BASEPOINT_POINT)
            };
            ring.push([p, commit_point]);
        }
        let decoys = Decoys::new(vec![1u64; 16], 0, ring).expect("valid 16-ring decoys");

        let mut raw = Vec::new();
        raw.extend_from_slice(&key_point.compress().to_bytes());
        key_offset.write(&mut raw).unwrap();
        commitment.write(&mut raw).unwrap();
        decoys.write(&mut raw).unwrap();
        OutputWithDecoys::read(&mut raw.as_slice()).expect("valid OutputWithDecoys")
    }

    fn build_signable(
        input_amount: u64,
        payments: Vec<(MoneroAddress, u64)>,
        change: Change,
    ) -> SignableTransaction {
        let fee_rate = FeeRate::new(20_000, 10_000).unwrap();
        SignableTransaction::new(
            RctType::ClsagBulletproofPlus,
            Zeroizing::new([9u8; 32]),
            vec![make_owd(7, input_amount)],
            payments,
            change,
            vec![],
            fee_rate,
        )
        .expect("SignableTransaction::new")
    }

    #[test]
    fn valid_standard_change_passes_across_mainnet_stagenet_and_testnet() {
        let our_vp = make_view_pair(11, 22);
        let recipient_vp = make_view_pair(33, 44);
        let input_amt = 2_000_000_000_000u64; // 2 XMR
        let send_amt = 500_000_000_000u64; // 0.5 XMR

        for network in [Network::Mainnet, Network::Stagenet, Network::Testnet] {
            let dest = recipient_vp.legacy_address(network);
            // Primary change (None)
            let tx_primary = build_signable(
                input_amt,
                vec![(dest, send_amt)],
                Change::new(our_vp.clone(), None),
            );
            let summary =
                verify_before_sign(&tx_primary, &our_vp, network).expect("matching ViewPair passes");
            assert_eq!(summary.destinations, vec![(dest.to_string(), send_amt)]);
            assert_eq!(summary.fee, tx_primary.necessary_fee());
            assert_eq!(summary.account, 0);
            let (change_addr, change_amt) = summary.change.expect("change present");
            assert_eq!(change_addr, our_vp.legacy_address(network).to_string());
            assert_eq!(change_amt, input_amt - send_amt - tx_primary.necessary_fee());
            let parsed_change =
                MoneroAddress::from_str(network, &change_addr).expect("change address matches network");
            assert_eq!(parsed_change.network(), network);

            // Subaddress change (account 2, minor 0)
            let sub2 = SubaddressIndex::new(2, 0).unwrap();
            let tx_sub = build_signable(
                input_amt,
                vec![(dest, send_amt)],
                Change::new(our_vp.clone(), Some(sub2)),
            );
            let sub_summary =
                verify_before_sign(&tx_sub, &our_vp, network).expect("subaddress change passes");
            assert_eq!(sub_summary.account, 2);
            let (sub_change_addr, _) = sub_summary.change.expect("subaddress change present");
            assert_eq!(sub_change_addr, our_vp.subaddress(network, sub2).to_string());
            assert!(MoneroAddress::from_str(network, &sub_change_addr).is_ok());
        }
    }

    #[test]
    fn compromised_hot_wallet_swapped_view_key_is_refused() {
        let our_vp = make_view_pair(11, 22);
        let attacker_view = Zeroizing::new(Scalar::from(curve25519_dalek::Scalar::from(999u64)));
        // Same public spend key as cold wallet, attacker-controlled private view key!
        let hijacked_vp = ViewPair::new(our_vp.spend(), attacker_view).unwrap();
        assert_eq!(
            hijacked_vp.spend().compress(),
            our_vp.spend().compress(),
            "spend keys match — only view key verification catches this attack"
        );

        let dest = make_view_pair(33, 44).legacy_address(Network::Mainnet);
        let tx = build_signable(
            2_000_000_000_000,
            vec![(dest, 500_000_000_000)],
            Change::new(hijacked_vp, SubaddressIndex::new(0, 1)),
        );

        let err = verify_change_ownership(&tx, &our_vp, Network::Mainnet).unwrap_err();
        assert!(err.contains("view key"), "unexpected error: {err}");
        let err2 = verify_before_sign(&tx, &our_vp, Network::Mainnet).unwrap_err();
        assert!(err2.contains("view key"), "unexpected error: {err2}");

        // Different spend key is still refused with spend-key mismatch.
        let wrong_spend_vp = make_view_pair(888, 22);
        let tx_wrong_spend = build_signable(
            2_000_000_000_000,
            vec![(dest, 500_000_000_000)],
            Change::new(wrong_spend_vp, None),
        );
        let err3 = verify_before_sign(&tx_wrong_spend, &our_vp, Network::Mainnet).unwrap_err();
        assert!(err3.contains("spend key"), "unexpected error: {err3}");
    }

    #[test]
    fn address_only_change_alone_and_paired_with_standard_decoy_are_refused() {
        let our_vp = make_view_pair(11, 22);
        let attacker_addr = make_view_pair(77, 88).legacy_address(Network::Mainnet);
        let dest = make_view_pair(33, 44).legacy_address(Network::Mainnet);

        // 1. AddressOnly change alone (even if pointed at our own address, it lacks view-key proof).
        for addr in [attacker_addr, our_vp.legacy_address(Network::Mainnet)] {
            let tx = build_signable(
                2_000_000_000_000,
                vec![(dest, 500_000_000_000)],
                Change::fingerprintable(Some(addr)),
            );
            let err = verify_before_sign(&tx, &our_vp, Network::Mainnet).unwrap_err();
            assert!(err.contains("AddressOnly"), "unexpected error: {err}");
        }

        // 2. AddressOnly change paired alongside a 1-piconero payment to our own address.
        let tx_with_1pico_self = build_signable(
            2_000_000_000_000,
            vec![
                (dest, 500_000_000_000),
                (our_vp.legacy_address(Network::Mainnet), 1),
            ],
            Change::fingerprintable(Some(attacker_addr)),
        );
        let err = verify_before_sign(&tx_with_1pico_self, &our_vp, Network::Mainnet).unwrap_err();
        assert!(err.contains("AddressOnly"), "unexpected error: {err}");

        // 3. Coexisting `ChangeEnum::Standard` (1-piconero decoy) + `ChangeEnum::AddressOnly`
        //    in either order inside `InternalPayment` list.
        let payments_std_then_ao = vec![
            InternalPayment::Payment(dest, 500_000_000_000),
            InternalPayment::Payment(our_vp.legacy_address(Network::Mainnet), 1),
            InternalPayment::Change(ChangeEnum::Standard {
                view_pair: our_vp.clone(),
                subaddress: None,
            }),
            InternalPayment::Change(ChangeEnum::AddressOnly(attacker_addr)),
        ];
        assert!(
            verify_payments_change_ownership(&payments_std_then_ao, &our_vp, Network::Mainnet)
                .is_err()
        );

        let payments_ao_then_std = vec![
            InternalPayment::Payment(dest, 500_000_000_000),
            InternalPayment::Change(ChangeEnum::AddressOnly(attacker_addr)),
            InternalPayment::Change(ChangeEnum::Standard {
                view_pair: our_vp.clone(),
                subaddress: None,
            }),
        ];
        assert!(
            verify_payments_change_ownership(&payments_ao_then_std, &our_vp, Network::Mainnet)
                .is_err()
        );
    }

    #[test]
    fn two_standard_change_entries_are_refused() {
        let our_vp = make_view_pair(11, 22);
        let attacker_vp = make_view_pair(77, 88);
        let dest = make_view_pair(33, 44).legacy_address(Network::Mainnet);

        // Two Standard change entries — even when both carry our own ViewPair, or when
        // the second carries an attacker ViewPair.
        for second_vp in [our_vp.clone(), attacker_vp] {
            let payments = vec![
                InternalPayment::Payment(dest, 500_000_000_000),
                InternalPayment::Change(ChangeEnum::Standard {
                    view_pair: our_vp.clone(),
                    subaddress: None,
                }),
                InternalPayment::Change(ChangeEnum::Standard {
                    view_pair: second_vp,
                    subaddress: SubaddressIndex::new(1, 0),
                }),
            ];
            let err =
                verify_payments_change_ownership(&payments, &our_vp, Network::Mainnet).unwrap_err();
            assert!(
                err.contains("multiple change outputs"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn no_change_sweep_enforces_5x_necessary_fee_bound() {
        let our_vp = make_view_pair(11, 22);
        let dest = make_view_pair(33, 44).legacy_address(Network::Mainnet);
        let input_amt = 1_000_000_000_000u64; // 1 XMR

        // Probe necessary_fee for the 1-input, 2-output no-change sweep shape.
        let probe = build_signable(
            input_amt,
            vec![(dest, 400_000_000_000), (dest, 400_000_000_000)],
            Change::fingerprintable(None),
        );
        let necessary = probe.necessary_fee();
        assert!(necessary > 0);

        // 1. Exact 5x necessary_fee passes.
        let allowed_fee = necessary * 5;
        let sweep_total = input_amt - allowed_fee;
        let half = sweep_total / 2;
        let ok_sweep = build_signable(
            input_amt,
            vec![(dest, half), (dest, sweep_total - half)],
            Change::fingerprintable(None),
        );
        assert_eq!(ok_sweep.necessary_fee(), necessary);
        let summary = verify_before_sign(&ok_sweep, &our_vp, Network::Mainnet)
            .expect("fee == 5 * necessary_fee must pass");
        assert_eq!(summary.fee, allowed_fee);
        assert_eq!(summary.change, None);

        // 2. 5x necessary_fee + 1 piconero is REFUSED.
        let inflated_fee = necessary * 5 + 1;
        let bad_total = input_amt - inflated_fee;
        let bad_half = bad_total / 2;
        let inflated_sweep = build_signable(
            input_amt,
            vec![(dest, bad_half), (dest, bad_total - bad_half)],
            Change::fingerprintable(None),
        );
        assert_eq!(inflated_sweep.necessary_fee(), necessary);
        let err = verify_before_sign(&inflated_sweep, &our_vp, Network::Mainnet).unwrap_err();
        assert!(
            err.contains("exceeds 5x necessary fee bound"),
            "unexpected error: {err}"
        );
    }
}
