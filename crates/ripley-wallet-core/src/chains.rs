//! Pure-Rust multi-chain address derivation & signing for EVM, Bitcoin (BIP84), and Solana.
//!
//! Designed to execute strictly inside `ripley-wallet-core` (Wasm linear memory on PWA,
//! native Rust on Desktop/Android) so private keys never materialize on the main JS thread.

use base64::Engine as _;
use ed25519_dalek::{Signature as EdSignature, Signer as _, SigningKey as EdSigningKey, Verifier as _, VerifyingKey as EdVerifyingKey};
use k256::ecdsa::{RecoveryId, Signature as SecpSignature, SigningKey as SecpSigningKey, VerifyingKey as SecpVerifyingKey};
use ripemd::Ripemd160;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tiny_keccak::{Hasher as _, Keccak};
use zeroize::Zeroizing;

fn keccak256(data: &[u8]) -> [u8; 32] {
    let mut h = Keccak::v256();
    h.update(data);
    let mut out = [0u8; 32];
    h.finalize(&mut out);
    out
}

fn sha256d(data: &[u8]) -> [u8; 32] {
    let first = Sha256::digest(data);
    let second = Sha256::digest(first);
    let mut out = [0u8; 32];
    out.copy_from_slice(&second);
    out
}

fn hash160(data: &[u8]) -> [u8; 20] {
    let sha = Sha256::digest(data);
    let ripe = Ripemd160::digest(sha);
    let mut out = [0u8; 20];
    out.copy_from_slice(&ripe);
    out
}

// ── EVM (secp256k1 + Keccak-256 + EIP-55 + EIP-191) ────────────────────────────────────────────

/// EIP-55 checksummed `0x...` address from a 20-byte raw address.
pub fn eip55_checksum(addr_bytes: &[u8; 20]) -> String {
    let lower = hex::encode(addr_bytes);
    let hash = hex::encode(keccak256(lower.as_bytes()));
    let mut out = String::with_capacity(42);
    out.push_str("0x");
    for (ch, hch) in lower.chars().zip(hash.chars()) {
        if ch.is_ascii_alphabetic() && hch >= '8' {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Derive EIP-55 checksummed EVM address from a 32-byte secp256k1 secret key.
pub fn evm_address_from_secret(secret: &[u8; 32]) -> Result<String, String> {
    let sk = SecpSigningKey::from_slice(secret).map_err(|_| "invalid secp256k1 secret key".to_string())?;
    let vk = sk.verifying_key();
    evm_address_from_verifying_key(vk)
}

fn evm_address_from_verifying_key(vk: &SecpVerifyingKey) -> Result<String, String> {
    let uncompressed = vk.to_encoded_point(false);
    let bytes = uncompressed.as_bytes();
    if bytes.len() != 65 || bytes[0] != 0x04 {
        return Err("unexpected secp256k1 pubkey encoding".into());
    }
    let h = keccak256(&bytes[1..]);
    let mut addr = [0u8; 20];
    addr.copy_from_slice(&h[12..]);
    Ok(eip55_checksum(&addr))
}

/// EIP-191 `personal_sign` digest: `keccak256("\x19Ethereum Signed Message:\n" || len || msg)`.
pub fn evm_eip191_hash(message: &str) -> [u8; 32] {
    let msg_bytes = message.as_bytes();
    let prefix = format!("\x19Ethereum Signed Message:\n{}", msg_bytes.len());
    let mut buf = Vec::with_capacity(prefix.len() + msg_bytes.len());
    buf.extend_from_slice(prefix.as_bytes());
    buf.extend_from_slice(msg_bytes);
    keccak256(&buf)
}

/// Sign an arbitrary 32-byte digest (EIP-191 / EIP-712 / EIP-1559 sighash) with low-S RFC6979 ECDSA.
/// Returns `0x{r:64}{s:64}{v:02x}` with Ethereum `v` in `{27, 28}`.
pub fn sign_evm_digest(secret: &Zeroizing<[u8; 32]>, digest: &[u8; 32]) -> Result<String, String> {
    let sk = SecpSigningKey::from_slice(secret.as_slice())
        .map_err(|_| "invalid secp256k1 secret key".to_string())?;
    let (sig, recid) = sk
        .sign_prehash_recoverable(digest)
        .map_err(|_| "evm signing failed".to_string())?;
    let mut out = [0u8; 65];
    out[..64].copy_from_slice(&sig.to_bytes());
    out[64] = 27 + recid.to_byte();
    Ok(format!("0x{}", hex::encode(out)))
}

/// EIP-191 `personal_sign` over UTF-8 text (matches `viem`'s `signMessage({ message })`).
pub fn sign_evm_message(secret: &Zeroizing<[u8; 32]>, message: &str) -> Result<String, String> {
    let digest = evm_eip191_hash(message);
    sign_evm_digest(secret, &digest)
}

/// Verify an EIP-191 65-byte `0x...` signature against an expected EVM address.
pub fn verify_evm_message(message: &str, address: &str, signature_hex: &str) -> Result<bool, String> {
    let raw = hex::decode(signature_hex.trim().strip_prefix("0x").unwrap_or(signature_hex.trim()))
        .map_err(|_| "bad evm signature hex".to_string())?;
    if raw.len() != 65 {
        return Err("evm signature must be 65 bytes".into());
    }
    let v = raw[64];
    let recid_byte = match v {
        0 | 1 => v,
        27 | 28 => v - 27,
        _ => return Err("bad evm recovery id".into()),
    };
    let recid = RecoveryId::from_byte(recid_byte).ok_or("bad evm recovery id")?;
    let sig = SecpSignature::from_slice(&raw[..64]).map_err(|_| "bad evm signature bytes")?;
    let digest = evm_eip191_hash(message);
    let vk = SecpVerifyingKey::recover_from_prehash(&digest, &sig, recid)
        .map_err(|_| "evm recovery failed".to_string())?;
    let recovered = evm_address_from_verifying_key(&vk)?;
    Ok(recovered.eq_ignore_ascii_case(address.trim()))
}

// ── Bitcoin (BIP-173 Bech32 P2WPKH + Legacy Message Sign + Low-S DER) ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BtcLegacyKind {
    P2pkh,
    P2shP2wpkh,
    P2wpkh,
}

impl BtcLegacyKind {
    fn header_base(self) -> u8 {
        match self {
            BtcLegacyKind::P2pkh => 31,
            BtcLegacyKind::P2shP2wpkh => 35,
            BtcLegacyKind::P2wpkh => 39,
        }
    }
}

fn btc_varint(n: usize) -> Vec<u8> {
    if n < 0xfd {
        vec![n as u8]
    } else if n <= 0xffff {
        let b = (n as u16).to_le_bytes();
        vec![0xfd, b[0], b[1]]
    } else {
        let b = (n as u32).to_le_bytes();
        vec![0xfe, b[0], b[1], b[2], b[3]]
    }
}

/// Legacy Bitcoin Signed Message double-SHA256 digest (matches `btcMessageSig.ts`).
pub fn btc_legacy_message_hash(message: &str) -> [u8; 32] {
    let prefix = b"\x18Bitcoin Signed Message:\n";
    let msg = message.as_bytes();
    let vi = btc_varint(msg.len());
    let mut buf = Vec::with_capacity(prefix.len() + vi.len() + msg.len());
    buf.extend_from_slice(prefix);
    buf.extend_from_slice(&vi);
    buf.extend_from_slice(msg);
    sha256d(&buf)
}

/// Legacy Bitcoin `signmessage` (base64 of `header || r || s`), matching Electrum & `btcMessageSig.ts`.
pub fn sign_btc_legacy_message(
    secret: &Zeroizing<[u8; 32]>,
    message: &str,
    kind: BtcLegacyKind,
) -> Result<String, String> {
    let sk = SecpSigningKey::from_slice(secret.as_slice())
        .map_err(|_| "invalid btc secret key".to_string())?;
    let digest = btc_legacy_message_hash(message);
    let (sig, recid) = sk
        .sign_prehash_recoverable(&digest)
        .map_err(|_| "btc legacy signing failed".to_string())?;
    let mut out = [0u8; 65];
    out[0] = kind.header_base() + recid.to_byte();
    out[1..65].copy_from_slice(&sig.to_bytes());
    Ok(base64::engine::general_purpose::STANDARD.encode(out))
}

/// Sign a 32-byte Bitcoin sighash with canonical low-S DER encoding (hex), ready for SegWit witness.
pub fn sign_btc_digest_der(secret: &Zeroizing<[u8; 32]>, digest: &[u8; 32]) -> Result<String, String> {
    let sk = SecpSigningKey::from_slice(secret.as_slice())
        .map_err(|_| "invalid btc secret key".to_string())?;
    let (sig, _) = sk
        .sign_prehash_recoverable(digest)
        .map_err(|_| "btc der signing failed".to_string())?;
    let der = sig.to_der();
    Ok(hex::encode(der.as_bytes()))
}

/// Compressed 33-byte secp256k1 public key hex (needed for P2WPKH witness stacks).
pub fn btc_compressed_pubkey_hex(secret: &[u8; 32]) -> Result<String, String> {
    let sk = SecpSigningKey::from_slice(secret).map_err(|_| "invalid btc secret key".to_string())?;
    Ok(hex::encode(sk.verifying_key().to_encoded_point(true).as_bytes()))
}

/// Derive mainnet BIP84 native SegWit P2WPKH (`bc1q…`) address from a 32-byte secret key.
pub fn btc_p2wpkh_address_from_secret(secret: &[u8; 32]) -> Result<String, String> {
    let sk = SecpSigningKey::from_slice(secret).map_err(|_| "invalid btc secret key".to_string())?;
    let compressed = sk.verifying_key().to_encoded_point(true);
    let h160 = hash160(compressed.as_bytes());
    bech32_encode_segwit_v0("bc", &h160)
}

const BECH32_CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

fn bech32_polymod(values: &[u8]) -> u32 {
    const GEN: [u32; 5] = [0x3b6a_57b2, 0x2650_8e6d, 0x1ea1_19fa, 0x3d42_33dd, 0x2a14_62b3];
    let mut chk: u32 = 1;
    for &v in values {
        let top = chk >> 25;
        chk = ((chk & 0x01ff_ffff) << 5) ^ u32::from(v);
        for (i, &g) in GEN.iter().enumerate() {
            if (top >> i) & 1 != 0 {
                chk ^= g;
            }
        }
    }
    chk
}

fn bech32_hrp_expand(hrp: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(hrp.len() * 2 + 1);
    for b in hrp.bytes() {
        out.push(b >> 5);
    }
    out.push(0);
    for b in hrp.bytes() {
        out.push(b & 31);
    }
    out
}

fn convert_bits_8_to_5(data: &[u8]) -> Vec<u8> {
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut out = Vec::with_capacity((data.len() * 8 + 4) / 5);
    for &b in data {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(((acc >> bits) & 31) as u8);
        }
    }
    if bits > 0 {
        out.push(((acc << (5 - bits)) & 31) as u8);
    }
    out
}

fn bech32_encode_segwit_v0(hrp: &str, program: &[u8]) -> Result<String, String> {
    if program.len() != 20 && program.len() != 32 {
        return Err("invalid witness v0 program length".into());
    }
    let mut data = Vec::with_capacity(1 + (program.len() * 8 + 4) / 5);
    data.push(0u8); // witness version 0
    data.extend_from_slice(&convert_bits_8_to_5(program));

    let mut values = bech32_hrp_expand(hrp);
    values.extend_from_slice(&data);
    values.extend_from_slice(&[0u8; 6]);
    let polymod = bech32_polymod(&values) ^ 1; // BIP-173 Bech32 constant = 1

    let mut out = String::with_capacity(hrp.len() + 1 + data.len() + 6);
    out.push_str(hrp);
    out.push('1');
    for d in data {
        out.push(BECH32_CHARSET[usize::from(d)] as char);
    }
    for i in 0..6 {
        let idx = ((polymod >> (5 * (5 - i))) & 31) as usize;
        out.push(BECH32_CHARSET[idx] as char);
    }
    Ok(out)
}

// ── Solana (Ed25519 + Base58) ──────────────────────────────────────────────────────────────────

/// Derive Solana Base58 address (Ed25519 public key) from a 32-byte SLIP-0010 seed key.
pub fn sol_address_from_secret(secret: &[u8; 32]) -> String {
    let sk = EdSigningKey::from_bytes(secret);
    bs58::encode(sk.verifying_key().to_bytes()).into_string()
}

/// Sign arbitrary bytes (UTF-8 message or serialized Solana tx message) with Ed25519.
pub fn sign_sol_bytes(secret: &Zeroizing<[u8; 32]>, payload: &[u8]) -> [u8; 64] {
    let sk = EdSigningKey::from_bytes(secret);
    sk.sign(payload).to_bytes()
}

/// Sign UTF-8 message and return Base58 signature (matches Phantom & `solMessageSig.ts`).
pub fn sign_sol_message_base58(secret: &Zeroizing<[u8; 32]>, message: &str) -> String {
    let sig = sign_sol_bytes(secret, message.as_bytes());
    bs58::encode(sig).into_string()
}

/// Verify a Base58 Ed25519 signature against a Solana Base58 address.
pub fn verify_sol_message(message: &str, address_b58: &str, sig_b58: &str) -> Result<bool, String> {
    let pub_bytes = bs58::decode(address_b58.trim())
        .into_vec()
        .map_err(|_| "bad solana address".to_string())?;
    let pub_arr: [u8; 32] = pub_bytes
        .try_into()
        .map_err(|_| "solana address must be 32 bytes".to_string())?;
    let vk = EdVerifyingKey::from_bytes(&pub_arr).map_err(|_| "invalid solana pubkey")?;

    let sig_bytes = bs58::decode(sig_b58.trim())
        .into_vec()
        .map_err(|_| "bad solana signature".to_string())?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| "solana signature must be 64 bytes".to_string())?;
    let sig = EdSignature::from_bytes(&sig_arr);
    Ok(vk.verify(message.as_bytes(), &sig).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seed::{derive_btc_child, derive_wallet, mnemonic_to_seed, WalletKind};

    const ABANDON_12: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    #[test]
    fn evm_address_and_eip191_roundtrip() {
        let seed = mnemonic_to_seed(ABANDON_12, "").unwrap();
        let evm0 = derive_wallet(&*seed, WalletKind::Evm, 0).unwrap();
        let addr = evm_address_from_secret(&evm0.key).unwrap();
        assert!(addr.starts_with("0x") && addr.len() == 42);
        let sig = sign_evm_message(&evm0.key, "zero-kyc ripley").unwrap();
        assert_eq!(sig.len(), 132); // 0x + 65 bytes
        assert!(verify_evm_message("zero-kyc ripley", &addr, &sig).unwrap());
        assert!(!verify_evm_message("tampered", &addr, &sig).unwrap());
    }

    #[test]
    fn btc_bip84_official_vector_and_legacy_sign() {
        // BIP84 official test vector for "abandon...about" (empty passphrase):
        // m/84'/0'/0'/0/0 -> bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu
        let seed = mnemonic_to_seed(ABANDON_12, "").unwrap();
        let child0 = derive_btc_child(&*seed, 0, 0, 0).unwrap();
        let addr0 = btc_p2wpkh_address_from_secret(&child0).unwrap();
        assert_eq!(addr0, "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu");

        // m/84'/0'/0'/0/1 -> bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g
        let child1 = derive_btc_child(&*seed, 0, 0, 1).unwrap();
        let addr1 = btc_p2wpkh_address_from_secret(&child1).unwrap();
        assert_eq!(addr1, "bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g");

        // Legacy message sign produces 65-byte base64 with P2WPKH header (39..=42)
        let sig_b64 = sign_btc_legacy_message(&child0, "ripley btc test", BtcLegacyKind::P2wpkh).unwrap();
        let raw = base64::engine::general_purpose::STANDARD.decode(&sig_b64).unwrap();
        assert_eq!(raw.len(), 65);
        assert!((39..=42).contains(&raw[0]));

        // Low-S DER sighash sign
        let der_hex = sign_btc_digest_der(&child0, &[0x42u8; 32]).unwrap();
        assert!(der_hex.starts_with("30"));
    }

    #[test]
    fn sol_address_and_ed25519_roundtrip() {
        let seed = mnemonic_to_seed(ABANDON_12, "").unwrap();
        let sol0 = derive_wallet(&*seed, WalletKind::Solana, 0).unwrap();
        let addr = sol_address_from_secret(&sol0.key);
        assert!((32..=44).contains(&addr.len()));
        let sig = sign_sol_message_base58(&sol0.key, "ripley sol test");
        assert!(verify_sol_message("ripley sol test", &addr, &sig).unwrap());
        assert!(!verify_sol_message("tampered", &addr, &sig).unwrap());
    }
}
