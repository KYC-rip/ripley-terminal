//! Authenticated encryption, KDF, and single-use signing ticket enforcement.
//!
//! Matches RipleyOS's A2 vault contract (`src/os/wallet/webMonero/store.ts` and
//! `engineGate.js`):
//! - `V2Wrap`: `PBKDF2-HMAC-SHA256` (150k default, bounded `[100_000, 1_000_000]`) + `AES-256-GCM`
//! - Cache blobs: `AES-256-GCM` under a random 256-bit `cache_key` stored only inside the wrap,
//!   with explicit AAD binding `(wallet_index, gen)` so blobs cannot be replayed across slots.
//! - Signing tickets: 60-second single-use tokens bound to `(wallet_id, method, sha256(canonical_args))`,
//!   only minted while an explicit passcode re-authorization window (5 min) is active.

use std::collections::HashMap;

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use base64::Engine as _;
use pbkdf2::pbkdf2_hmac;
use rand_core::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub const DEFAULT_KDF_ITER: u32 = 150_000;
pub const MIN_KDF_ITER: u32 = 100_000;
pub const MAX_KDF_ITER: u32 = 1_000_000;
pub const TICKET_TTL_MS: u64 = 60_000;
pub const AUTH_WINDOW_MS: u64 = 5 * 60_000;
pub const MAX_ACTIVE_TICKETS: usize = 16;
pub const MAX_PASSPHRASE_BYTES: usize = 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct V2Wrap {
    pub v: u32,
    pub kdf: String,
    pub iter: u32,
    pub salt: String,
    pub iv: String,
    pub ct: String,
}

impl V2Wrap {
    pub fn validate(&self) -> Result<(), String> {
        if self.v != 2 || self.kdf != "PBKDF2-SHA256" {
            return Err("ros_bad_wrap".into());
        }
        if self.iter < MIN_KDF_ITER || self.iter > MAX_KDF_ITER {
            return Err("ros_bad_wrap".into());
        }
        let salt = b64_decode(&self.salt)?;
        let iv = b64_decode(&self.iv)?;
        if salt.len() < 16 || iv.len() != 12 || self.ct.is_empty() {
            return Err("ros_bad_wrap".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CipherBlob {
    pub iv: Vec<u8>,
    pub ct: Vec<u8>,
}

pub fn b64_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|_| "ros_bad_base64".to_string())
}

pub fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut out = [0u8; N];
    rand_core::OsRng
        .try_fill_bytes(&mut out)
        .map_err(|e| format!("rng_failed: {e}"))?;
    Ok(out)
}

pub fn derive_kauth(passphrase: &str, salt: &[u8], iter: u32) -> Result<Zeroizing<[u8; 32]>, String> {
    if passphrase.is_empty() || passphrase.len() > MAX_PASSPHRASE_BYTES {
        return Err("ros_bad_passcode".into());
    }
    if !(MIN_KDF_ITER..=MAX_KDF_ITER).contains(&iter) {
        return Err("ros_bad_wrap".into());
    }
    let mut key = Zeroizing::new([0u8; 32]);
    pbkdf2_hmac::<Sha256>(passphrase.as_bytes(), salt, iter, &mut *key);
    Ok(key)
}

pub fn seal_v2_wrap<T: Serialize>(passphrase: &str, payload: &T) -> Result<(V2Wrap, Zeroizing<[u8; 32]>), String> {
    let salt = random_bytes::<16>()?;
    let kauth = derive_kauth(passphrase, &salt, DEFAULT_KDF_ITER)?;
    let wrap = seal_v2_wrap_with_key(&kauth, &salt, DEFAULT_KDF_ITER, payload)?;
    Ok((wrap, kauth))
}

pub fn seal_v2_wrap_with_key<T: Serialize>(
    kauth: &[u8; 32],
    salt: &[u8],
    iter: u32,
    payload: &T,
) -> Result<V2Wrap, String> {
    let iv = random_bytes::<12>()?;
    let pt = Zeroizing::new(serde_json::to_vec(payload).map_err(|e| format!("wrap_encode: {e}"))?);
    let cipher = Aes256Gcm::new_from_slice(kauth).map_err(|_| "cipher_init")?;
    let ct = cipher
        .encrypt(Nonce::from_slice(&iv), pt.as_slice())
        .map_err(|_| "wrap_encrypt")?;
    Ok(V2Wrap {
        v: 2,
        kdf: "PBKDF2-SHA256".into(),
        iter,
        salt: b64_encode(salt),
        iv: b64_encode(&iv),
        ct: b64_encode(&ct),
    })
}

pub fn open_v2_wrap<T: for<'de> Deserialize<'de>>(
    passphrase: &str,
    wrap: &V2Wrap,
) -> Result<(T, Zeroizing<[u8; 32]>, Vec<u8>), String> {
    wrap.validate()?;
    let salt = b64_decode(&wrap.salt)?;
    let iv = b64_decode(&wrap.iv)?;
    let ct = b64_decode(&wrap.ct)?;
    let kauth = derive_kauth(passphrase, &salt, wrap.iter)?;
    let cipher = Aes256Gcm::new_from_slice(&*kauth).map_err(|_| "cipher_init")?;
    let pt = Zeroizing::new(
        cipher
            .decrypt(Nonce::from_slice(&iv), ct.as_slice())
            .map_err(|_| "ros_bad_passcode".to_string())?,
    );
    let value: T = serde_json::from_slice(&pt).map_err(|_| "ros_bad_wrap".to_string())?;
    Ok((value, kauth, salt))
}

pub fn seal_cache_blob(key: &[u8; 32], wallet_index: u32, gen: u64, plaintext: &[u8]) -> Result<CipherBlob, String> {
    let iv = random_bytes::<12>()?;
    let aad = format!("ros-xmrweb:cache:v2:{wallet_index}:{gen}");
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| "cipher_init")?;
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: plaintext,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| "cache_encrypt")?;
    Ok(CipherBlob {
        iv: iv.to_vec(),
        ct,
    })
}

pub fn open_cache_blob(
    key: &[u8; 32],
    wallet_index: u32,
    gen: u64,
    blob: &CipherBlob,
) -> Result<Zeroizing<Vec<u8>>, String> {
    if blob.iv.len() != 12 || blob.ct.is_empty() {
        return Err("ros_bad_cache".into());
    }
    let aad = format!("ros-xmrweb:cache:v2:{wallet_index}:{gen}");
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| "cipher_init")?;
    let pt = cipher
        .decrypt(
            Nonce::from_slice(&blob.iv),
            Payload {
                msg: blob.ct.as_slice(),
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| "ros_bad_cache".to_string())?;
    Ok(Zeroizing::new(pt))
}

/// Deterministic canonical JSON serialization (sorted object keys) for request hashing.
pub fn canonical_json(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => serde_json::to_string(v).unwrap_or_default(),
        serde_json::Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let ks = serde_json::to_string(k).unwrap_or_default();
                    format!("{ks}:{}", canonical_json(&map[k]))
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

pub fn canonical_hash_b64(v: &serde_json::Value) -> String {
    let digest = Sha256::digest(canonical_json(v).as_bytes());
    b64_encode(&digest)
}

#[derive(Debug, Clone)]
struct TicketRecord {
    wallet_id: String,
    method: String,
    args_hash: String,
    expires_at_ms: u64,
}

/// In-core single-use signing ticket store. Lives exclusively inside Rust linear memory.
#[derive(Debug, Default)]
pub struct TicketGate {
    tickets: HashMap<String, TicketRecord>,
}

impl TicketGate {
    pub fn prune(&mut self, now_ms: u64) {
        self.tickets.retain(|_, t| t.expires_at_ms > now_ms);
    }

    pub fn revoke_wallet(&mut self, wallet_id: &str) {
        self.tickets.retain(|_, t| t.wallet_id != wallet_id);
    }

    pub fn issue(
        &mut self,
        wallet_id: &str,
        method: &str,
        args: &serde_json::Value,
        now_ms: u64,
    ) -> Result<String, String> {
        if !matches!(method, "createTx" | "sweep" | "relay") {
            return Err("ros_bad_method".into());
        }
        self.prune(now_ms);
        let for_wallet = self
            .tickets
            .values()
            .filter(|t| t.wallet_id == wallet_id)
            .count();
        if for_wallet >= MAX_ACTIVE_TICKETS {
            return Err("ros_too_many_tickets".into());
        }
        let token = hex::encode(random_bytes::<24>()?);
        self.tickets.insert(
            token.clone(),
            TicketRecord {
                wallet_id: wallet_id.to_string(),
                method: method.to_string(),
                args_hash: canonical_hash_b64(args),
                expires_at_ms: now_ms.saturating_add(TICKET_TTL_MS),
            },
        );
        Ok(token)
    }

    pub fn consume(
        &mut self,
        token: &str,
        wallet_id: &str,
        method: &str,
        args: &serde_json::Value,
        now_ms: u64,
    ) -> Result<(), String> {
        self.prune(now_ms);
        let Some(rec) = self.tickets.remove(token) else {
            return Err("ros_ticket_invalid".into());
        };
        if rec.expires_at_ms <= now_ms
            || rec.wallet_id != wallet_id
            || rec.method != method
            || rec.args_hash != canonical_hash_b64(args)
        {
            return Err("ros_ticket_invalid".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn v2_wrap_roundtrip_and_wrong_passphrase_rejected() {
        let secret = json!({ "spend": "deadbeef", "cacheKey": "001122" });
        let (wrap, _) = seal_v2_wrap("correct horse", &secret).unwrap();
        wrap.validate().unwrap();
        let (opened, _, _): (serde_json::Value, _, _) = open_v2_wrap("correct horse", &wrap).unwrap();
        assert_eq!(opened, secret);
        let err = open_v2_wrap::<serde_json::Value>("wrong pass", &wrap).unwrap_err();
        assert_eq!(err, "ros_bad_passcode");
    }

    #[test]
    fn cache_blob_aad_prevents_cross_slot_replay() {
        let key = [0x42u8; 32];
        let blob = seal_cache_blob(&key, 0, 3, b"wallet state").unwrap();
        let pt = open_cache_blob(&key, 0, 3, &blob).unwrap();
        assert_eq!(&*pt, b"wallet state");
        assert!(open_cache_blob(&key, 1, 3, &blob).is_err());
        assert!(open_cache_blob(&key, 0, 4, &blob).is_err());
    }

    #[test]
    fn signing_ticket_is_single_use_and_arg_bound() {
        let mut gate = TicketGate::default();
        let args = json!({ "b": 2, "a": 1 });
        let same_args = json!({ "a": 1, "b": 2 });
        let diff_args = json!({ "a": 1, "b": 3 });
        let tok = gate.issue("w1", "createTx", &args, 1_000).unwrap();
        assert!(gate.consume(&tok, "w1", "createTx", &diff_args, 2_000).is_err());
        // Consumed on mismatch too (single-use)
        assert!(gate.consume(&tok, "w1", "createTx", &same_args, 2_000).is_err());

        let tok2 = gate.issue("w1", "createTx", &args, 1_000).unwrap();
        assert!(gate.consume(&tok2, "w1", "createTx", &same_args, 5_000).is_ok());
        assert!(gate.consume(&tok2, "w1", "createTx", &same_args, 5_001).is_err());
    }
}
