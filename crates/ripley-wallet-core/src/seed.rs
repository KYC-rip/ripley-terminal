//! Unified BIP39 root + hardened-only BIP32 (secp256k1) & SLIP-0010 (ed25519) derivation.
//!
//! Byte-for-byte compatible with `ripley-os/src/os/wallet/seed.ts` and
//! `ripley-os/src/os/wallet/moneroSeed.ts` so every wallet derived on Desktop,
//! Android, or Browser PWA produces the exact same keys and addresses.

use hmac::{Hmac, Mac};
use k256::elliptic_curve::ops::Reduce;
use k256::{Scalar as SecpScalar, U256};
use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use zeroize::Zeroizing;

const BIP39_ENGLISH: &str = include_str!("bip39_english.txt");
const HARDENED_OFFSET: u32 = 0x8000_0000;

type HmacSha512 = Hmac<Sha512>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Curve {
    Secp256k1,
    Ed25519,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WalletKind {
    Evm,
    Solana,
    Monero,
    Tron,
    Bitcoin,
    Cashu,
}

impl WalletKind {
    pub fn curve(self) -> Curve {
        match self {
            WalletKind::Evm | WalletKind::Tron | WalletKind::Bitcoin => Curve::Secp256k1,
            WalletKind::Solana | WalletKind::Monero | WalletKind::Cashu => Curve::Ed25519,
        }
    }

    pub fn path(self, index: u32) -> Result<String, String> {
        if index >= HARDENED_OFFSET {
            return Err(format!("bad account index: {index}"));
        }
        Ok(match self {
            WalletKind::Evm => format!("m/44'/60'/{index}'/0'/0'"),
            WalletKind::Solana => format!("m/44'/501'/{index}'/0'"),
            WalletKind::Monero => format!("m/44'/128'/{index}'"),
            WalletKind::Tron => format!("m/44'/195'/{index}'/0'/0'"),
            WalletKind::Bitcoin => format!("m/84'/0'/{index}'"),
            WalletKind::Cashu => format!("m/129372'/0'/{index}'"),
        })
    }
}

pub struct DerivedKey {
    pub path: String,
    pub curve: Curve,
    pub key: Zeroizing<[u8; 32]>,
    pub chain_code: Zeroizing<[u8; 32]>,
}

fn wordlist() -> Vec<&'static str> {
    BIP39_ENGLISH.lines().collect()
}

/// Generate a fresh 24-word (256-bit) BIP39 English mnemonic.
pub fn generate_mnemonic_24() -> Result<Zeroizing<String>, String> {
    let entropy = Zeroizing::new(crate::crypto::random_bytes::<32>()?);
    entropy_to_mnemonic(&*entropy)
}

pub fn entropy_to_mnemonic(entropy: &[u8]) -> Result<Zeroizing<String>, String> {
    if !matches!(entropy.len(), 16 | 20 | 24 | 28 | 32) {
        return Err("invalid BIP39 entropy length".into());
    }
    let words = wordlist();
    let hash = Sha256::digest(entropy);
    let cs_bits = entropy.len() / 4; // 4..=8
    let total_bits = entropy.len() * 8 + cs_bits;
    let mut bits = Vec::with_capacity(total_bits);
    for &b in entropy {
        for i in (0..8).rev() {
            bits.push((b >> i) & 1 == 1);
        }
    }
    for i in 0..cs_bits {
        bits.push((hash[0] >> (7 - i)) & 1 == 1);
    }
    let mut out = Vec::with_capacity(total_bits / 11);
    for chunk in bits.chunks(11) {
        let idx = chunk.iter().fold(0usize, |acc, &b| (acc << 1) | usize::from(b));
        out.push(words[idx]);
    }
    Ok(Zeroizing::new(out.join(" ")))
}

/// Validate a 12/15/18/21/24-word English BIP39 mnemonic (including checksum).
pub fn validate_mnemonic(mnemonic: &str) -> bool {
    let words: Vec<&str> = mnemonic.split_whitespace().collect();
    if !matches!(words.len(), 12 | 15 | 18 | 21 | 24) {
        return false;
    }
    let list = wordlist();
    let mut bits = Vec::with_capacity(words.len() * 11);
    for w in &words {
        let Some(i) = list.iter().position(|l| l.eq_ignore_ascii_case(w)) else {
            return false;
        };
        for b in (0..11).rev() {
            bits.push((i >> b) & 1 == 1);
        }
    }
    let cs_len = bits.len() / 33;
    let ent_len = bits.len() - cs_len;
    let entropy = Zeroizing::new(
        bits[..ent_len]
            .chunks(8)
            .map(|c| c.iter().fold(0u8, |acc, &b| (acc << 1) | u8::from(b)))
            .collect::<Vec<u8>>(),
    );
    let hash = Sha256::digest(&*entropy);
    (0..cs_len).all(|i| bits[ent_len + i] == (((hash[i / 8] >> (7 - (i % 8))) & 1) == 1))
}

/// Derive the 64-byte BIP39 master seed (PBKDF2-HMAC-SHA512, 2048 rounds).
pub fn mnemonic_to_seed(mnemonic: &str, passphrase: &str) -> Result<Zeroizing<[u8; 64]>, String> {
    let normalized = Zeroizing::new(mnemonic.split_whitespace().collect::<Vec<_>>().join(" "));
    if !validate_mnemonic(&normalized) {
        return Err("invalid mnemonic".into());
    }
    let salt = Zeroizing::new(format!("mnemonic{passphrase}"));
    let mut seed = Zeroizing::new([0u8; 64]);
    pbkdf2_hmac::<Sha512>(normalized.as_bytes(), salt.as_bytes(), 2048, &mut *seed);
    Ok(seed)
}

/// Parse hardened-only BIP32/SLIP-0010 paths (`m/44'/128'/0'`). Rejects any unhardened segment.
pub fn parse_hardened_path(path: &str) -> Result<Vec<u32>, String> {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.first().copied() != Some("m") || parts.len() < 2 {
        return Err(format!("invalid path: {path}"));
    }
    let mut out = Vec::with_capacity(parts.len() - 1);
    for seg in &parts[1..] {
        let Some(num_str) = seg
            .strip_suffix('\'')
            .or_else(|| seg.strip_suffix('h'))
            .or_else(|| seg.strip_suffix('H'))
        else {
            return Err(format!("unhardened segment \"{seg}\" in {path} — hardened-only"));
        };
        let n: u32 = num_str
            .parse()
            .map_err(|_| format!("bad segment \"{seg}\" in {path}"))?;
        if n >= HARDENED_OFFSET {
            return Err(format!("segment overflow in {path}"));
        }
        out.push(n + HARDENED_OFFSET);
    }
    Ok(out)
}

fn hmac_sha512(key: &[u8], data: &[u8]) -> [u8; 64] {
    let mut mac = <HmacSha512 as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    let mut out = [0u8; 64];
    out.copy_from_slice(&mac.finalize().into_bytes());
    out
}

/// Hardened-only BIP32 secp256k1 derivation (matches `@scure/bip32`).
pub fn derive_secp256k1(seed: &[u8], path: &str) -> Result<DerivedKey, String> {
    let indices = parse_hardened_path(path)?;
    let master = Zeroizing::new(hmac_sha512(b"Bitcoin seed", seed));
    let mut key = Zeroizing::new([0u8; 32]);
    let mut chain = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&master[..32]);
    chain.copy_from_slice(&master[32..]);

    let mut parent_scalar = SecpScalar::reduce(U256::from_be_slice(&*key));
    if bool::from(parent_scalar.is_zero()) {
        return Err("invalid master secp256k1 key".into());
    }

    for idx in indices {
        let mut msg = Zeroizing::new([0u8; 37]);
        msg[0] = 0x00;
        msg[1..33].copy_from_slice(&*key);
        msg[33..37].copy_from_slice(&idx.to_be_bytes());
        let i = Zeroizing::new(hmac_sha512(&*chain, &*msg));
        let il_u256 = U256::from_be_slice(&i[..32]);
        let il_scalar = SecpScalar::reduce(il_u256);
        let child_scalar = il_scalar + parent_scalar;
        if bool::from(child_scalar.is_zero()) {
            return Err("derived zero secp256k1 scalar".into());
        }
        key.copy_from_slice(&child_scalar.to_bytes());
        chain.copy_from_slice(&i[32..]);
        parent_scalar = child_scalar;
    }

    Ok(DerivedKey {
        path: path.to_string(),
        curve: Curve::Secp256k1,
        key,
        chain_code: chain,
    })
}

/// Hardened-only SLIP-0010 ed25519 derivation (matches `seed.ts` `deriveEd25519`).
pub fn derive_ed25519(seed: &[u8], path: &str) -> Result<DerivedKey, String> {
    let indices = parse_hardened_path(path)?;
    let master = Zeroizing::new(hmac_sha512(b"ed25519 seed", seed));
    let mut key = Zeroizing::new([0u8; 32]);
    let mut chain = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&master[..32]);
    chain.copy_from_slice(&master[32..]);

    for idx in indices {
        let mut msg = Zeroizing::new([0u8; 37]);
        msg[0] = 0x00;
        msg[1..33].copy_from_slice(&*key);
        msg[33..37].copy_from_slice(&idx.to_be_bytes());
        let i = Zeroizing::new(hmac_sha512(&*chain, &*msg));
        key.copy_from_slice(&i[..32]);
        chain.copy_from_slice(&i[32..]);
    }

    Ok(DerivedKey {
        path: path.to_string(),
        curve: Curve::Ed25519,
        key,
        chain_code: chain,
    })
}

/// Derive a typed wallet key at the canonical RipleyOS path & curve.
pub fn derive_wallet(seed: &[u8], kind: WalletKind, index: u32) -> Result<DerivedKey, String> {
    let path = kind.path(index)?;
    match kind.curve() {
        Curve::Secp256k1 => derive_secp256k1(seed, &path),
        Curve::Ed25519 => derive_ed25519(seed, &path),
    }
}

/// Explicit opt-in NIP-06 Nostr derivation (`m/44'/1237'/0'/0/0` — contains an unhardened tail
/// per NIP-06 spec; isolated here so `derive_secp256k1` remains strictly hardened-only).
pub fn derive_nostr_nip06(seed: &[u8], account: u32) -> Result<Zeroizing<[u8; 32]>, String> {
    derive_secp256k1_unhardened_tail(seed, &format!("m/44'/1237'/{account}'"), &[0, 0])
}

/// Narrow BTC-only opt-in for BIP84 unhardened `/chain/index` children below a strictly
/// hardened account node (`m/84'/0'/{account}'`). Matches `seed.ts` `btcChildPrivateKeys`.
pub fn derive_btc_child(
    seed: &[u8],
    account: u32,
    chain: u32,
    index: u32,
) -> Result<Zeroizing<[u8; 32]>, String> {
    if chain != 0 && chain != 1 {
        return Err(format!("bad btc chain: {chain} (expected 0 or 1)"));
    }
    if index >= HARDENED_OFFSET {
        return Err(format!("bad btc address index: {index}"));
    }
    let account_path = WalletKind::Bitcoin.path(account)?;
    derive_secp256k1_unhardened_tail(seed, &account_path, &[chain, index])
}

fn derive_secp256k1_unhardened_tail(
    seed: &[u8],
    hardened_prefix: &str,
    unhardened_tail: &[u32],
) -> Result<Zeroizing<[u8; 32]>, String> {
    let base = derive_secp256k1(seed, hardened_prefix)?;
    let mut key = base.key;
    let mut chain = base.chain_code;
    for &child_idx in unhardened_tail {
        if child_idx >= HARDENED_OFFSET {
            return Err(format!("tail index overflow: {child_idx}"));
        }
        let sk = k256::SecretKey::from_slice(&*key).map_err(|_| "bad secp256k1 key")?;
        let pk_compressed = sk.public_key().to_sec1_bytes();
        let mut msg = [0u8; 37];
        msg[..33].copy_from_slice(&pk_compressed);
        msg[33..37].copy_from_slice(&child_idx.to_be_bytes());
        let i = Zeroizing::new(hmac_sha512(&*chain, &msg));
        let il = SecpScalar::reduce(U256::from_be_slice(&i[..32]));
        let parent = SecpScalar::reduce(U256::from_be_slice(&*key));
        let child = il + parent;
        if bool::from(child.is_zero()) {
            return Err("derived zero secp256k1 child key".into());
        }
        key.copy_from_slice(&child.to_bytes());
        chain.copy_from_slice(&i[32..]);
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bip39_official_trezor_vectors() {
        let zero_128 = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        assert!(validate_mnemonic(zero_128));
        assert_eq!(
            hex::encode(&*mnemonic_to_seed(zero_128, "TREZOR").unwrap()),
            "c55257c360c07c72029aebc1b53c05ed0362ada38ead3e3e9efa3708e53495531f09a6987599d18264c1e1c92f2cf141630c7a3c4ab7c81b2f001698e7463b04"
        );

        let zero_256 = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";
        assert!(validate_mnemonic(zero_256));
        assert_eq!(
            hex::encode(&*mnemonic_to_seed(zero_256, "TREZOR").unwrap()),
            "bda85446c68413707090a52022edd26a1c9462295029f2e60cd7c4f2bbd3097170af7a4d73245cafa9c3cca8d561a7c3de6f5d4a10be8ed2a5e608d68f92fcc8"
        );

        let bad = zero_128.replace("about", "abandon");
        assert!(!validate_mnemonic(&bad));
        assert!(mnemonic_to_seed(&bad, "").is_err());
    }

    #[test]
    fn bip32_and_slip0010_official_spec_vectors() {
        let seed1 = hex::decode("000102030405060708090a0b0c0d0e0f").unwrap();
        assert_eq!(
            hex::encode(&*derive_secp256k1(&seed1, "m/0'").unwrap().key),
            "edb2e14f9ee77d26dd93b4ecede8d16ed408ce149b6cd80b0715a2d911a0afea"
        );
        assert!(derive_secp256k1(&seed1, "m/0'/1").is_err());

        assert_eq!(
            hex::encode(&*derive_ed25519(&seed1, "m/0'").unwrap().key),
            "68e0fe46dfb67e368c75379acec591dad19df3cde26e63b93a8e704f1dade7a3"
        );
        assert_eq!(
            hex::encode(&*derive_ed25519(&seed1, "m/0'/1'").unwrap().key),
            "b1d0bad404bf35da785a64ca1ac54b2617211d2777696fbffaf208f746ae84f2"
        );
        assert_eq!(
            hex::encode(&*derive_ed25519(&seed1, "m/0'/1'/2'/2'/1000000000'").unwrap().key),
            "8f94d394a8e8fd6b1bc2f3f49f5c47e385281d5c17e65324b0f62483e37e8793"
        );
    }

    #[test]
    fn generate_24_words_validates() {
        let m = generate_mnemonic_24().unwrap();
        assert_eq!(m.split_whitespace().count(), 24);
        assert!(validate_mnemonic(&m));
    }
}
