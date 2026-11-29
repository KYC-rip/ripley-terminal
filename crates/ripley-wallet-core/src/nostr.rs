//! Pure-Rust BIP-340 Schnorr signing & verification for Nostr (NIP-01 / NIP-07 / NIP-46 / NIP-55).
//!
//! Keeps secret keys in `Zeroizing<[u8; 32]>` and derives canonical NIP-01 event IDs
//! (`sha256([0, pubkey, created_at, kind, tags, content])`).

use k256::schnorr::{signature::hazmat::PrehashVerifier, Signature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnsignedNostrEvent {
    pub kind: u64,
    pub created_at: u64,
    pub tags: Vec<Vec<String>>,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedNostrEvent {
    pub id: String,
    pub pubkey: String,
    pub created_at: u64,
    pub kind: u64,
    pub tags: Vec<Vec<String>>,
    pub content: String,
    pub sig: String,
}

pub fn pubkey_hex_from_secret(secret: &[u8; 32]) -> Result<String, String> {
    let sk = SigningKey::from_bytes(secret).map_err(|_| "invalid nostr secret key".to_string())?;
    let vk: &VerifyingKey = sk.verifying_key();
    Ok(hex::encode(vk.to_bytes()))
}

pub fn compute_event_id(pubkey_hex: &str, ev: &UnsignedNostrEvent) -> [u8; 32] {
    let serialized = json!([0, pubkey_hex, ev.created_at, ev.kind, ev.tags, ev.content]).to_string();
    let mut out = [0u8; 32];
    out.copy_from_slice(&Sha256::digest(serialized.as_bytes()));
    out
}

pub fn sign_nostr_event(
    secret: &Zeroizing<[u8; 32]>,
    ev: &UnsignedNostrEvent,
) -> Result<SignedNostrEvent, String> {
    let sk = SigningKey::from_bytes(secret.as_slice())
        .map_err(|_| "invalid nostr secret key".to_string())?;
    let pubkey = hex::encode(sk.verifying_key().to_bytes());
    let id_bytes = compute_event_id(&pubkey, ev);
    let aux_rand = crate::crypto::random_bytes::<32>()?;
    let sig = sk
        .sign_prehash_with_aux_rand(&id_bytes, &aux_rand)
        .map_err(|_| "nostr signing failed".to_string())?;
    Ok(SignedNostrEvent {
        id: hex::encode(id_bytes),
        pubkey,
        created_at: ev.created_at,
        kind: ev.kind,
        tags: ev.tags.clone(),
        content: ev.content.clone(),
        sig: hex::encode(sig.to_bytes()),
    })
}

pub fn verify_nostr_event(ev: &SignedNostrEvent) -> Result<bool, String> {
    let expected_id = compute_event_id(
        &ev.pubkey,
        &UnsignedNostrEvent {
            kind: ev.kind,
            created_at: ev.created_at,
            tags: ev.tags.clone(),
            content: ev.content.clone(),
        },
    );
    if hex::encode(expected_id) != ev.id {
        return Ok(false);
    }
    let pk_bytes = hex::decode(&ev.pubkey).map_err(|_| "bad pubkey hex".to_string())?;
    let sig_bytes = hex::decode(&ev.sig).map_err(|_| "bad sig hex".to_string())?;
    let vk = VerifyingKey::from_bytes(&pk_bytes).map_err(|_| "bad pubkey".to_string())?;
    let sig = Signature::try_from(sig_bytes.as_slice()).map_err(|_| "bad sig".to_string())?;
    Ok(vk.verify_prehash(&expected_id, &sig).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nostr_sign_and_verify_roundtrip() {
        let sk = Zeroizing::new([0x11u8; 32]);
        let ev = UnsignedNostrEvent {
            kind: 1,
            created_at: 1_700_000_000,
            tags: vec![vec!["t".into(), "ripley".into()]],
            content: "zero-kyc".into(),
        };
        let signed = sign_nostr_event(&sk, &ev).unwrap();
        assert_eq!(signed.pubkey.len(), 64);
        assert_eq!(signed.id.len(), 64);
        assert_eq!(signed.sig.len(), 128);
        assert!(verify_nostr_event(&signed).unwrap());

        let mut tampered = signed.clone();
        tampered.content = "tampered".into();
        assert!(!verify_nostr_event(&tampered).unwrap());
    }
}
