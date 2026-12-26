//! Signed-OTA verification core for the RipleyOS UI bundle.
//!
//! Design + threat model: `kyc-rip/docs/ota-signed-updates.md`. The renderer (ROS) is
//! untrusted and drives sensitive wallet commands, so **arbitrary remote JS must never
//! run**: an update is only accepted if it passes **hybrid** Ed25519 + ML-DSA-65
//! (FIPS 204) signature verification against both pinned keys AND passes rollback /
//! freshness / backend-compat / size / content-hash gates. The server and CDN are never
//! trusted.
//!
//! Everything in this file that makes a trust decision is a **pure function** (no I/O,
//! no clock, no network) so it is exhaustively unit-testable; the clock and the pinned
//! key are injected. The I/O orchestration (fetch, download, persist, load) lives in the
//! sibling modules and calls into here.

use serde::{Deserialize, Serialize};

/// Ed25519 verifying key, pinned in the signed binary — classical OTA trust anchor.
/// Production key (backed up offline; rotation-via-release only — decision #5).
pub const OTA_UPDATE_PUBKEY: [u8; 32] =
    hex_literal::hex!("499e307aa4fd84e47a2e3dffbf030eeedd95cee566a67c87ad66afd814cf8907");

/// ML-DSA-65 (FIPS 204, NIST Level 3) verifying key, pinned in the signed binary —
/// post-quantum OTA trust anchor. Both `OTA_UPDATE_PUBKEY` (Ed25519) AND this key must
/// verify over the raw `manifest.json` bytes before any manifest is trusted.
/// SHA-256 fingerprint: `52457ff9af5486e78651c6d63a4b880bed47dc76deaae2581e0aa18df5632e74`.
pub const OTA_UPDATE_MLDSA65_PUBKEY: [u8; fips204::ml_dsa_65::PK_LEN] =
    *include_bytes!("ota-mldsa65.pub");
pub const OTA_UPDATE_MLDSA65_PUBKEY_SHA256: &str =
    "52457ff9af5486e78651c6d63a4b880bed47dc76deaae2581e0aa18df5632e74";

/// Clearnet manifest URL + its byte-identical `.onion` mirror (Tor-routed in native).
pub const OTA_MANIFEST_URL: &str = "https://ros.rip/ota/manifest.json";
pub const OTA_MANIFEST_ONION: &str =
    "http://rosriprqvi346zjxaxdxfhntf7l2gdba45ou2skk24waewizo3fttdqd.onion/ota/manifest.json";
/// The onion HOST that mirrors `ros.rip` (serves `/ota/…` byte-identically). In tor/custom
/// routing mode `https://ros.rip` is rewritten to `http://<this>` so OTA fetches never
/// touch an exit node / leak the user's IP (see `proxied_get_bytes`).
pub const OTA_ONION_HOST: &str = "rosriprqvi346zjxaxdxfhntf7l2gdba45ou2skk24waewizo3fttdqd.onion";

/// Hard size cap on the compressed archive — rejected before download (anti-DoS).
pub const OTA_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Hard ceiling on total decompressed `.tar.zst` stream bytes (256 MiB).
pub const OTA_MAX_DECOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
/// Hard ceiling on any single decompressed tar entry's payload (64 MiB).
pub const OTA_MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
/// Hard ceiling on tar header/entry count to reject metadata/header bombs while
/// accommodating the shipped fallback bundle (~4,988 entries including macOS `._*` headers).
pub const OTA_MAX_ENTRIES: usize = 8192;
/// Freshness window — a manifest older than this is rejected (anti-freeze: a hostile
/// server can't pin you forever on a stale-but-validly-signed version).
pub const OTA_MAX_AGE_SECS: i64 = 30 * 24 * 3600;

/// SHA-256 of the bundled fallback archive (`resources/ros-fallback.tar.zst`), shipped
/// inside the signed binary and covered by the native build provenance. Re-checked at
/// load: if the on-disk resource doesn't match, the binary's integrity is compromised.
/// Regenerated together with the resource by `ripley-os/scripts/build-ota.mjs`.
pub const FALLBACK_SHA256: &str =
    "266e86c0fd6f8975657fdd43f2ace931b7dd3b0a59021d5df12f7093bd090db8";

/// The signed manifest served at `OTA_MANIFEST_URL`. Its detached `.sig` is Ed25519
/// over the RAW bytes of this document exactly as served — so we verify the bytes
/// BEFORE JSON-parsing (no canonicalization ambiguity).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Manifest {
    pub schema: u32,
    pub version: String,
    #[serde(rename = "minBackend")]
    pub min_backend: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub released: String,
}

/// The on-disk `state.json`: which verified bundle is active.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct State {
    pub version: String,
    pub sha256: String,
}

/// Why a candidate manifest was refused. Every arm is a fail-closed outcome — the
/// caller leaves the current bundle untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OtaReject {
    BadSignature,
    BadPqSignature,
    BadJson(String),
    UnsupportedSchema(u32),
    BadSemver(String),
    Rollback { candidate: String, current: String },
    Stale { age_secs: i64 },
    BackendTooOld { min: String, backend: String },
    TooLarge { size: u64 },
}

impl std::fmt::Display for OtaReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OtaReject::BadSignature => write!(f, "manifest Ed25519 signature verification failed"),
            OtaReject::BadPqSignature => {
                write!(f, "manifest ML-DSA-65 signature verification failed")
            }
            OtaReject::BadJson(e) => write!(f, "manifest JSON parse error: {e}"),
            OtaReject::UnsupportedSchema(s) => write!(f, "unsupported manifest schema {s}"),
            OtaReject::BadSemver(v) => write!(f, "unparseable version \"{v}\""),
            OtaReject::Rollback { candidate, current } => {
                write!(
                    f,
                    "rollback refused: candidate {candidate} <= current {current}"
                )
            }
            OtaReject::Stale { age_secs } => write!(f, "manifest too old ({age_secs}s)"),
            OtaReject::BackendTooOld { min, backend } => {
                write!(f, "backend {backend} < required minBackend {min}")
            }
            OtaReject::TooLarge { size } => write!(f, "archive too large ({size} bytes)"),
        }
    }
}

/// Schema versions this binary understands. A newer schema → refuse (fail-closed)
/// rather than misinterpret fields.
const SUPPORTED_SCHEMA: u32 = 1;

/// Verify an Ed25519 detached signature (`sig`, 64 raw bytes) over `raw` with the given
/// 32-byte verifying key. Pure. Any malformed input → false (never panics). Uses
/// `verify_strict` to reject the known malleability / weak-key edge cases.
pub fn verify_sig(vk_bytes: &[u8; 32], raw: &[u8], sig: &[u8]) -> bool {
    use ed25519_dalek::{Signature, VerifyingKey};
    let vk = match VerifyingKey::from_bytes(vk_bytes) {
        Ok(k) => k,
        Err(_) => return false,
    };
    let sig = match Signature::from_slice(sig) {
        Ok(s) => s,
        Err(_) => return false,
    };
    vk.verify_strict(raw, &sig).is_ok()
}

/// Verify an ML-DSA-65 (FIPS 204) detached signature (`sig`, 3,309 raw bytes) over `raw`
/// with the given 1,952-byte verifying key using empty context (`b""`, matching Node
/// `crypto.sign(null, raw, privKey)`). Pure; malformed input returns false.
pub fn verify_mldsa65_sig(
    pk_bytes: &[u8; fips204::ml_dsa_65::PK_LEN],
    raw: &[u8],
    sig: &[u8],
) -> bool {
    use fips204::ml_dsa_65;
    use fips204::traits::{SerDes, Verifier};
    let Ok(pk) = ml_dsa_65::PublicKey::try_from_bytes(*pk_bytes) else {
        return false;
    };
    let Ok(sig_arr): Result<[u8; ml_dsa_65::SIG_LEN], _> = sig.try_into() else {
        return false;
    };
    pk.verify(raw, &sig_arr, &[])
}

/// Parse a `major.minor.patch[.rev]` core, ignoring any `-prerelease`/`+build` suffix.
/// A 3-part version `2.1.23` parses as `(2, 1, 23, 0)` so JS-only OTA hotfixes on top of
/// `2.1.23` can use `2.1.23.1`, `2.1.23.2`, …, while a subsequent native release `2.1.24`
/// (`(2, 1, 24, 0)`) automatically supersedes every `2.1.23.x` cached OTA.
pub fn parse_semver(s: &str) -> Option<(u64, u64, u64, u64)> {
    let core = s.trim().split(['-', '+']).next().unwrap_or("");
    let mut it = core.split('.');
    let a = it.next()?.parse().ok()?;
    let b = it.next()?.parse().ok()?;
    let c = it.next()?.parse().ok()?;
    let d = match it.next() {
        None => 0,
        Some(v) => v.parse().ok()?,
    };
    if it.next().is_some() {
        return None; // 5+ segments are invalid
    }
    Some((a, b, c, d))
}

/// Parse an RFC 3339 timestamp (e.g. `2026-07-09T00:00:00Z`) to unix seconds.
fn released_unix(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s.trim())
        .ok()
        .map(|dt| dt.timestamp())
}

/// The whole trust decision, pure. Order matters: BOTH hybrid signatures FIRST (Ed25519
/// AND ML-DSA-65 over raw bytes, before any JSON parse), then structural + policy gates.
/// `now_unix` and both pinned keys are injected so this is deterministic and unit-testable.
///
/// - `raw` / `ed25519_sig` / `mldsa65_sig`: the manifest bytes exactly as served and both
///   detached signatures (`manifest.json.sig` + `manifest.json.mldsa65.sig`).
/// - `current_version`: the active bundle's version (floored at `CARGO_PKG_VERSION`).
/// - `backend_version`: this binary's version (`CARGO_PKG_VERSION`).
#[allow(clippy::result_large_err, clippy::too_many_arguments)]
pub fn evaluate_manifest(
    vk_bytes: &[u8; 32],
    mldsa65_pk_bytes: &[u8; fips204::ml_dsa_65::PK_LEN],
    raw: &[u8],
    ed25519_sig: &[u8],
    mldsa65_sig: &[u8],
    now_unix: i64,
    current_version: &str,
    backend_version: &str,
) -> Result<Manifest, OtaReject> {
    // 1. Hybrid signatures over the RAW bytes — BOTH must pass before JSON parsing.
    if !verify_sig(vk_bytes, raw, ed25519_sig) {
        return Err(OtaReject::BadSignature);
    }
    if !verify_mldsa65_sig(mldsa65_pk_bytes, raw, mldsa65_sig) {
        return Err(OtaReject::BadPqSignature);
    }
    // 2. Parse.
    let m: Manifest = serde_json::from_slice(raw).map_err(|e| OtaReject::BadJson(e.to_string()))?;
    // 3. Schema.
    if m.schema != SUPPORTED_SCHEMA {
        return Err(OtaReject::UnsupportedSchema(m.schema));
    }
    // 4. Rollback: candidate must be strictly newer than the active version.
    let cand = parse_semver(&m.version).ok_or_else(|| OtaReject::BadSemver(m.version.clone()))?;
    let cur = parse_semver(current_version)
        .ok_or_else(|| OtaReject::BadSemver(current_version.to_string()))?;
    if cand <= cur {
        return Err(OtaReject::Rollback {
            candidate: m.version.clone(),
            current: current_version.to_string(),
        });
    }
    // 5. Freshness (anti-freeze). A missing/garbage `released` is treated as infinitely
    //    old → rejected.
    let rel = released_unix(&m.released).unwrap_or(i64::MIN);
    let age = now_unix.saturating_sub(rel);
    if age > OTA_MAX_AGE_SECS {
        return Err(OtaReject::Stale { age_secs: age });
    }
    // 6. Backend compat.
    let min =
        parse_semver(&m.min_backend).ok_or_else(|| OtaReject::BadSemver(m.min_backend.clone()))?;
    let backend = parse_semver(backend_version)
        .ok_or_else(|| OtaReject::BadSemver(backend_version.to_string()))?;
    if min > backend {
        return Err(OtaReject::BackendTooOld {
            min: m.min_backend.clone(),
            backend: backend_version.to_string(),
        });
    }
    // 7. Size cap (before any download).
    if m.size > OTA_MAX_BYTES {
        return Err(OtaReject::TooLarge { size: m.size });
    }
    Ok(m)
}

/// Constant-time-ish check that `bytes` hash to the expected lowercase-hex SHA-256.
/// (The hash is integrity, not a secret; a plain compare is fine, but we lowercase the
/// expected string so `AB…` == `ab…`.)
pub fn verify_archive_hash(bytes: &[u8], expected_hex: &str) -> bool {
    use sha2::{Digest, Sha256};
    let got = Sha256::digest(bytes);
    hex::encode(got).eq_ignore_ascii_case(expected_hex.trim())
}

/// Decompress a `.tar.zst` archive fully into memory: `path -> bytes`. Nothing touches
/// disk. Rejects path traversal (absolute paths, `..`, drive/UNC-ish) so a hostile
/// archive can't reference outside the virtual root. `index.html` is expected at the
/// Decompress a `.tar.zst` archive fully into memory (`path -> bytes`) under the default
/// anti-bomb ceilings ([`OTA_MAX_DECOMPRESSED_BYTES`], [`OTA_MAX_ENTRY_BYTES`],
/// [`OTA_MAX_ENTRIES`]). Nothing touches disk. Rejects path traversal (absolute paths,
/// `..`, drive/UNC-ish) so a hostile archive can't reference outside the virtual root.
/// `index.html` is expected at the archive root (the build tars the `dist/` CONTENTS,
/// not the `dist/` dir).
pub fn extract_tar_zst(bytes: &[u8]) -> Result<std::collections::HashMap<String, bytes::Bytes>, String> {
    extract_tar_zst_with_limits(
        bytes,
        OTA_MAX_DECOMPRESSED_BYTES,
        OTA_MAX_ENTRY_BYTES,
        OTA_MAX_ENTRIES,
    )
}

/// Bounded `.tar.zst` extractor enforcing:
/// - `max_total`: total decompressed tar stream byte cap (via `Read::take(max_total + 1)`
///   on the `zstd::stream::read::Decoder`, aborting immediately on byte `max_total + 1`),
/// - `max_entry`: per-entry decompressed byte cap (via `entry.take(max_entry + 1)`), and
/// - `max_entries`: maximum tar entry count (regular + non-regular headers).
pub fn extract_tar_zst_with_limits(
    bytes: &[u8],
    max_total: u64,
    max_entry: u64,
    max_entries: usize,
) -> Result<std::collections::HashMap<String, bytes::Bytes>, String> {
    use std::io::Read;

    struct TotalCapReader<R> {
        inner: std::io::Take<R>,
        max_total: u64,
        read_total: u64,
    }

    impl<R: Read> Read for TotalCapReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.read_total = self.read_total.saturating_add(n as u64);
            if self.read_total > self.max_total {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "decompressed OTA stream exceeds maximum total size ({} bytes)",
                        self.max_total
                    ),
                ));
            }
            Ok(n)
        }
    }

    let decoder = zstd::stream::read::Decoder::new(bytes).map_err(|e| format!("zstd: {e}"))?;
    let capped_decoder = TotalCapReader {
        inner: decoder.take(max_total.saturating_add(1)),
        max_total,
        read_total: 0,
    };
    let mut archive = tar::Archive::new(capped_decoder);
    let mut out = std::collections::HashMap::new();
    let entries = archive.entries().map_err(|e| format!("tar entries: {e}"))?;
    let mut entry_count: usize = 0;
    for entry in entries {
        entry_count = entry_count.saturating_add(1);
        if entry_count > max_entries {
            return Err(format!(
                "archive exceeds maximum entry count ({max_entries})"
            ));
        }
        let mut entry = entry.map_err(|e| format!("tar entry: {e}"))?;
        // Serve ONLY regular files. Symlinks/hardlinks/directories/devices carry no bytes
        // we serve (and a symlink's "path" is its link name, never followed since we
        // extract to memory) — skip them explicitly for defense-in-depth + clarity rather
        // than relying on read_to_end returning 0 bytes for them.
        if entry.header().entry_type() != tar::EntryType::Regular {
            continue;
        }
        let declared_size = entry.size();
        if declared_size > max_entry {
            return Err(format!(
                "tar entry exceeds maximum entry size ({declared_size} > {max_entry} bytes)"
            ));
        }
        let path = entry.path().map_err(|e| format!("tar path: {e}"))?;
        let rel = normalize_entry_path(&path.to_string_lossy())
            .ok_or_else(|| format!("unsafe archive path: {}", path.to_string_lossy()))?;
        // Directories (empty rel) and non-file entries carry no bytes we serve.
        if rel.is_empty() {
            continue;
        }
        let mut buf = Vec::new();
        (&mut entry)
            .take(max_entry.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| format!("tar read: {e}"))?;
        if (buf.len() as u64) > max_entry {
            return Err(format!(
                "tar entry '{rel}' exceeds maximum entry size ({max_entry} bytes)"
            ));
        }
        out.insert(rel, bytes::Bytes::from(buf));
    }
    if out.is_empty() {
        return Err("archive contained no files".into());
    }
    Ok(out)
}

/// Reduce a tar entry path to a safe forward-slash relative key, or None if it escapes
/// the root. Rejects absolute paths and any `..` component; strips a leading `./`.
pub fn normalize_entry_path(raw: &str) -> Option<String> {
    let raw = raw.replace('\\', "/");
    // Absolute (`/x`), UNC (`//host`), or anything with a `:` (Windows drive `C:`, or a
    // scheme) — none of which a legitimate relative web-asset path ever has.
    if raw.starts_with('/') || raw.starts_with("//") || raw.contains(':') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return None, // refuse traversal outright (don't try to resolve)
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

/// Atomically persist a verified archive, then point `state.json` at it, then prune.
/// `ota_dir` is created if missing. Temp-write + rename is the codebase's durability
/// pattern (cf. wallet/storage.rs) — an interrupted write leaves the prior state intact,
/// and state.json is only swapped AFTER the archive it names is fully on disk.
pub fn stage_verified_archive(
    ota_dir: &std::path::Path,
    version: &str,
    sha256: &str,
    bytes: &[u8],
) -> Result<(), String> {
    crate::paths::ensure_app_subdir(ota_dir).map_err(|e| format!("mkdir ota: {e}"))?;
    // 1. archive: confined random-suffixed temp + atomic rename.
    let archive = ota_dir.join(format!("ros-{version}.tar.zst"));
    crate::paths::write_atomic_confined(&archive, bytes, false)
        .map_err(|e| format!("stage archive: {e}"))?;
    // 2. state.json: confined random-suffixed temp + rename, only after the archive is in place.
    let state = State {
        version: version.to_string(),
        sha256: sha256.to_string(),
    };
    let data = serde_json::to_vec(&state).map_err(|e| format!("serialize state: {e}"))?;
    let spath = ota_dir.join("state.json");
    crate::paths::write_atomic_confined(&spath, &data, false)
        .map_err(|e| format!("stage state: {e}"))?;
    // 3. keep current + the newest other (rollback), drop the rest.
    prune_archives(ota_dir, version);
    Ok(())
}

/// Keep `ros-<keep>.tar.zst` plus the single newest OTHER archive (for rollback); delete
/// the rest. Best-effort (ignores fs errors).
pub fn prune_archives(ota_dir: &std::path::Path, keep: &str) {
    let keep_file = format!("ros-{keep}.tar.zst");
    let mut others: Vec<(String, std::path::PathBuf)> = Vec::new();
    let Ok(rd) = std::fs::read_dir(ota_dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with("ros-") && name.ends_with(".tar.zst") && name != keep_file {
            others.push((name, e.path()));
        }
    }
    // Newest-versioned "other" first; keep it, remove the rest.
    others.sort_by(|a, b| archive_version_key(&b.0).cmp(&archive_version_key(&a.0)));
    for (_, path) in others.into_iter().skip(1) {
        let _ = crate::paths::remove_confined_file(&path);
    }
}

/// (major,minor,patch,rev) parsed from a `ros-X.Y.Z[.R].tar.zst` filename; unparseable → zeros.
fn archive_version_key(filename: &str) -> (u64, u64, u64, u64) {
    let v = filename
        .strip_prefix("ros-")
        .and_then(|s| s.strip_suffix(".tar.zst"))
        .unwrap_or("");
    parse_semver(v).unwrap_or((0, 0, 0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    // Deterministic hybrid test keypairs (fixed seeds — no rng, reproducible). Distinct
    // from the pinned production keys; evaluate_manifest takes both keys as params.
    struct TestKeys {
        ed_sk: SigningKey,
        ed_vk: [u8; 32],
        pq_sk: fips204::ml_dsa_65::PrivateKey,
        pq_pk: [u8; fips204::ml_dsa_65::PK_LEN],
    }

    impl TestKeys {
        fn sign_both(&self, raw: &[u8]) -> ([u8; 64], [u8; fips204::ml_dsa_65::SIG_LEN]) {
            use fips204::traits::Signer as PqSigner;
            let ed = self.ed_sk.sign(raw).to_bytes();
            let pq = self.pq_sk.try_sign_with_seed(&[0u8; 32], raw, &[]).unwrap();
            (ed, pq)
        }
    }

    fn test_keys() -> TestKeys {
        use fips204::traits::{KeyGen, SerDes};
        let ed_sk = SigningKey::from_bytes(&[7u8; 32]);
        let ed_vk = ed_sk.verifying_key().to_bytes();
        let (pq_pub, pq_sk) = fips204::ml_dsa_65::KG::keygen_from_seed(&[7u8; 32]);
        let pq_pk = pq_pub.into_bytes();
        TestKeys {
            ed_sk,
            ed_vk,
            pq_sk,
            pq_pk,
        }
    }

    fn manifest_json(version: &str, min_backend: &str, released: &str, size: u64) -> Vec<u8> {
        format!(
            r#"{{"schema":1,"version":"{version}","minBackend":"{min_backend}","url":"https://ros.rip/ota/ros-{version}.tar.zst","sha256":"{}","size":{size},"released":"{released}"}}"#,
            "0".repeat(64)
        )
        .into_bytes()
    }

    // A fixed "now": 2026-07-09T12:00:00Z.
    const NOW: i64 = 1_783_598_400;
    const FRESH: &str = "2026-07-09T00:00:00Z";

    #[test]
    fn accepts_a_well_formed_hybrid_signed_manifest() {
        let k = test_keys();
        let raw = manifest_json("2.4.0", "2.0.0", FRESH, 8_000_000);
        let (ed_sig, pq_sig) = k.sign_both(&raw);
        let m = evaluate_manifest(&k.ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0")
            .unwrap();
        assert_eq!(m.version, "2.4.0");
    }

    #[test]
    fn accepts_4_part_hotfix_version_over_native_release() {
        let k = test_keys();
        let raw = manifest_json("2.1.23.1", "2.1.23", FRESH, 8_000_000);
        let (ed_sig, pq_sig) = k.sign_both(&raw);
        let m = evaluate_manifest(
            &k.ed_vk,
            &k.pq_pk,
            &raw,
            &ed_sig,
            &pq_sig,
            NOW,
            "2.1.23",
            "2.1.23",
        )
        .unwrap();
        assert_eq!(m.version, "2.1.23.1");
        // Native 2.1.24 supersedes 2.1.23.1.
        let r = evaluate_manifest(
            &k.ed_vk,
            &k.pq_pk,
            &raw,
            &ed_sig,
            &pq_sig,
            NOW,
            "2.1.24",
            "2.1.24",
        );
        assert!(matches!(r, Err(OtaReject::Rollback { .. })));
    }

    #[test]
    fn rejects_a_bad_ed25519_signature_before_parsing() {
        let k = test_keys();
        let raw = manifest_json("2.4.0", "2.0.0", FRESH, 8_000_000);
        let (mut ed_sig, pq_sig) = k.sign_both(&raw);
        ed_sig[0] ^= 0xff; // flip a byte
        assert_eq!(
            evaluate_manifest(&k.ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0"),
            Err(OtaReject::BadSignature)
        );
    }

    #[test]
    fn rejects_a_bad_mldsa65_signature_even_when_ed25519_is_valid() {
        let k = test_keys();
        let raw = manifest_json("2.4.0", "2.0.0", FRESH, 8_000_000);
        let (ed_sig, mut pq_sig) = k.sign_both(&raw);
        pq_sig[0] ^= 0xff; // flip a byte in PQ signature
        assert_eq!(
            evaluate_manifest(&k.ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0"),
            Err(OtaReject::BadPqSignature)
        );
        // Truncated PQ signature also rejected.
        assert_eq!(
            evaluate_manifest(&k.ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig[..100], NOW, "2.3.0", "2.0.0"),
            Err(OtaReject::BadPqSignature)
        );
    }

    #[test]
    fn rejects_wrong_key() {
        use fips204::traits::{KeyGen, SerDes};
        let k = test_keys();
        let other_ed_vk = SigningKey::from_bytes(&[9u8; 32])
            .verifying_key()
            .to_bytes();
        let (other_pq_pub, _) = fips204::ml_dsa_65::KG::keygen_from_seed(&[9u8; 32]);
        let other_pq_pk = other_pq_pub.into_bytes();
        let raw = manifest_json("2.4.0", "2.0.0", FRESH, 8_000_000);
        let (ed_sig, pq_sig) = k.sign_both(&raw);
        assert_eq!(
            evaluate_manifest(&other_ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0"),
            Err(OtaReject::BadSignature)
        );
        assert_eq!(
            evaluate_manifest(&k.ed_vk, &other_pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0"),
            Err(OtaReject::BadPqSignature)
        );
    }

    #[test]
    fn rejects_valid_json_with_bad_sig_before_trusting_fields() {
        // Even perfectly-formed JSON is refused if the sig is wrong — the fields are
        // never trusted.
        let k = test_keys();
        let raw = manifest_json("9.9.9", "0.0.0", FRESH, 1);
        let ed_sig = [0u8; 64];
        let pq_sig = [0u8; fips204::ml_dsa_65::SIG_LEN];
        assert_eq!(
            evaluate_manifest(&k.ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0"),
            Err(OtaReject::BadSignature)
        );
    }

    #[test]
    fn rejects_rollback_and_equal_version() {
        let k = test_keys();
        for v in ["2.3.0", "2.2.9", "1.0.0"] {
            let raw = manifest_json(v, "2.0.0", FRESH, 10);
            let (ed_sig, pq_sig) = k.sign_both(&raw);
            let r = evaluate_manifest(&k.ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0");
            assert!(
                matches!(r, Err(OtaReject::Rollback { .. })),
                "{v} must be refused"
            );
        }
    }

    #[test]
    fn rejects_stale_manifest() {
        let k = test_keys();
        // released 40 days before NOW → older than the 30-day window.
        let raw = manifest_json("2.4.0", "2.0.0", "2026-05-30T12:00:00Z", 10);
        let (ed_sig, pq_sig) = k.sign_both(&raw);
        assert!(matches!(
            evaluate_manifest(&k.ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0"),
            Err(OtaReject::Stale { .. })
        ));
    }

    #[test]
    fn rejects_backend_too_old() {
        let k = test_keys();
        let raw = manifest_json("2.4.0", "2.1.0", FRESH, 10);
        let (ed_sig, pq_sig) = k.sign_both(&raw);
        assert!(matches!(
            evaluate_manifest(&k.ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0"),
            Err(OtaReject::BackendTooOld { .. })
        ));
        // equal minBackend == backend is fine.
        let raw = manifest_json("2.4.0", "2.0.0", FRESH, 10);
        let (ed_sig, pq_sig) = k.sign_both(&raw);
        assert!(
            evaluate_manifest(&k.ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0")
                .is_ok()
        );
    }

    #[test]
    fn rejects_oversize() {
        let k = test_keys();
        let raw = manifest_json("2.4.0", "2.0.0", FRESH, OTA_MAX_BYTES + 1);
        let (ed_sig, pq_sig) = k.sign_both(&raw);
        assert!(matches!(
            evaluate_manifest(&k.ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0"),
            Err(OtaReject::TooLarge { .. })
        ));
    }

    #[test]
    fn rejects_unsupported_schema() {
        let k = test_keys();
        let raw = br#"{"schema":2,"version":"2.4.0","minBackend":"2.0.0","url":"x","sha256":"00","size":1,"released":"2026-07-09T00:00:00Z"}"#.to_vec();
        let (ed_sig, pq_sig) = k.sign_both(&raw);
        assert!(matches!(
            evaluate_manifest(&k.ed_vk, &k.pq_pk, &raw, &ed_sig, &pq_sig, NOW, "2.3.0", "2.0.0"),
            Err(OtaReject::UnsupportedSchema(2))
        ));
    }

    #[test]
    fn semver_parsing() {
        assert_eq!(parse_semver("2.4.0"), Some((2, 4, 0, 0)));
        assert_eq!(parse_semver("2.4.0.1"), Some((2, 4, 0, 1)));
        assert_eq!(parse_semver(" 2.4.0-beta.1 "), Some((2, 4, 0, 0)));
        assert_eq!(parse_semver("2.4.0+build5"), Some((2, 4, 0, 0)));
        assert_eq!(parse_semver("2.4"), None);
        assert_eq!(parse_semver("2.4.0.1.5"), None);
        assert_eq!(parse_semver("x.y.z"), None);
        assert!((2, 1, 24, 0) > (2, 1, 23, 99));
        assert!((2, 1, 23, 1) > (2, 1, 23, 0));
    }

    #[test]
    fn archive_hash_check() {
        use sha2::{Digest, Sha256};
        let bytes = b"hello ripley";
        let good = hex::encode(Sha256::digest(bytes));
        assert!(verify_archive_hash(bytes, &good));
        assert!(verify_archive_hash(bytes, &good.to_uppercase()));
        assert!(!verify_archive_hash(bytes, &"0".repeat(64)));
    }

    #[test]
    fn path_normalization_rejects_traversal() {
        assert_eq!(
            normalize_entry_path("index.html").as_deref(),
            Some("index.html")
        );
        assert_eq!(
            normalize_entry_path("./assets/app.js").as_deref(),
            Some("assets/app.js")
        );
        assert_eq!(normalize_entry_path("a//b/./c").as_deref(), Some("a/b/c"));
        assert_eq!(normalize_entry_path("../etc/passwd"), None);
        assert_eq!(normalize_entry_path("assets/../../x"), None);
        assert_eq!(normalize_entry_path("/abs/path"), None);
        assert_eq!(normalize_entry_path("C:\\win"), None);
    }

    // ---- Golden fixture: a real bundle signed by BOTH pinned production keys (Ed25519
    // + ML-DSA-65 via Node.js node:crypto), verifying cross-implementation interop
    // end-to-end: verify (pinned Ed25519 + pinned ML-DSA-65) -> hash -> in-memory extract
    // -> the index.html the ros:// handler will serve. ------------------------------------
    const FIX_MANIFEST: &[u8] = include_bytes!("../../tests/fixtures/ota/manifest.json");
    const FIX_SIG: &[u8] = include_bytes!("../../tests/fixtures/ota/manifest.json.sig");
    const FIX_PQ_SIG: &[u8] = include_bytes!("../../tests/fixtures/ota/manifest.json.mldsa65.sig");
    const FIX_ARCHIVE: &[u8] = include_bytes!("../../tests/fixtures/ota/ros-2.0.0.tar.zst");

    #[test]
    fn pinned_mldsa65_pubkey_matches_fingerprint() {
        assert!(verify_archive_hash(
            &OTA_UPDATE_MLDSA65_PUBKEY,
            OTA_UPDATE_MLDSA65_PUBKEY_SHA256
        ));
    }

    #[test]
    fn golden_fixture_verifies_end_to_end_with_both_pinned_keys() {
        // "now" = the manifest's own released time + 1h, so the freshness gate passes
        // regardless of the wall clock when the suite runs.
        let m_preview: Manifest = serde_json::from_slice(FIX_MANIFEST).unwrap();
        let now = released_unix(&m_preview.released).unwrap() + 3600;

        // Verify with BOTH pinned production keys — proves Node.js ML-DSA-65 & Ed25519
        // signers interoperate byte-for-byte with Rust ed25519-dalek + fips204.
        let m = evaluate_manifest(
            &OTA_UPDATE_PUBKEY,
            &OTA_UPDATE_MLDSA65_PUBKEY,
            FIX_MANIFEST,
            FIX_SIG,
            FIX_PQ_SIG,
            now,
            "1.0.0",
            "2.0.0",
        )
        .expect("golden fixture must verify against both pinned keys");
        assert_eq!(m.version, "2.0.0");

        // Archive bytes hash to the manifest's sha256.
        assert!(verify_archive_hash(FIX_ARCHIVE, &m.sha256));

        // Decompresses in memory and contains the SPA entry point.
        let map = extract_tar_zst(FIX_ARCHIVE).unwrap();
        assert!(map.contains_key("index.html"));
        assert!(String::from_utf8_lossy(&map["index.html"]).contains("RipleyOS"));
    }

    #[test]
    fn golden_fixture_tamper_is_rejected() {
        let mut bad = FIX_MANIFEST.to_vec();
        // flip a byte in the middle of the manifest → signature no longer matches.
        let mid = bad.len() / 2;
        bad[mid] ^= 0x01;
        let now = released_unix(
            &serde_json::from_slice::<Manifest>(FIX_MANIFEST)
                .unwrap()
                .released,
        )
        .unwrap()
            + 3600;
        assert_eq!(
            evaluate_manifest(
                &OTA_UPDATE_PUBKEY,
                &OTA_UPDATE_MLDSA65_PUBKEY,
                &bad,
                FIX_SIG,
                FIX_PQ_SIG,
                now,
                "1.0.0",
                "2.0.0",
            ),
            Err(OtaReject::BadSignature)
        );
        // Flipping a byte in the PQ sig alone also fails closed.
        let mut bad_pq = FIX_PQ_SIG.to_vec();
        bad_pq[10] ^= 0x01;
        assert_eq!(
            evaluate_manifest(
                &OTA_UPDATE_PUBKEY,
                &OTA_UPDATE_MLDSA65_PUBKEY,
                FIX_MANIFEST,
                FIX_SIG,
                &bad_pq,
                now,
                "1.0.0",
                "2.0.0",
            ),
            Err(OtaReject::BadPqSignature)
        );
    }

    #[test]
    fn bundled_fallback_matches_pinned_hash() {
        // The ACTUAL shipped fallback (resources/ros-fallback.tar.zst) must match the
        // pinned FALLBACK_SHA256 the loader re-checks at runtime — this is what guards a
        // stale hash after the fallback is rebuilt at release time.
        const FALLBACK: &[u8] = include_bytes!("../../resources/ros-fallback.tar.zst");
        assert!(verify_archive_hash(FALLBACK, FALLBACK_SHA256));
        // And it must decompress + carry index.html (so it can actually serve as ROS).
        let map = extract_tar_zst(FALLBACK).unwrap();
        assert!(map.contains_key("index.html"));
    }

    #[test]
    fn tar_zst_roundtrip_in_memory() {
        // Build a tiny .tar.zst in memory, then extract it.
        let mut tar_buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar_buf);
            for (name, body) in [("index.html", &b"<h1>ros</h1>"[..]), ("assets/x.js", b"1")] {
                let mut h = tar::Header::new_gnu();
                h.set_size(body.len() as u64);
                h.set_cksum();
                b.append_data(&mut h, name, body).unwrap();
            }
            b.finish().unwrap();
        }
        let zst = zstd::stream::encode_all(&tar_buf[..], 3).unwrap();
        let map = extract_tar_zst(&zst).unwrap();
        assert_eq!(
            map.get("index.html").map(|v| &v[..]),
            Some(&b"<h1>ros</h1>"[..])
        );
        assert_eq!(map.get("assets/x.js").map(|v| &v[..]), Some(&b"1"[..]));
    }

    #[test]
    fn stage_persists_atomically_and_prunes_to_two() {
        let dir = std::env::temp_dir().join("ripley-ota-test-stage");
        let _ = std::fs::remove_dir_all(&dir);

        // Stage v2.0.0 → archive + state written; state round-trips.
        stage_verified_archive(&dir, "2.0.0", "aa", b"archive-200").unwrap();
        let st: State =
            serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert_eq!((st.version.as_str(), st.sha256.as_str()), ("2.0.0", "aa"));
        assert_eq!(
            std::fs::read(dir.join("ros-2.0.0.tar.zst")).unwrap(),
            b"archive-200"
        );

        // Stage v2.1.0 → keeps current + previous (2 archives).
        stage_verified_archive(&dir, "2.1.0", "bb", b"archive-210").unwrap();
        assert!(dir.join("ros-2.1.0.tar.zst").exists());
        assert!(dir.join("ros-2.0.0.tar.zst").exists());

        // Stage v2.2.0 → prune drops the oldest (2.0.0), keeps 2.2.0 + 2.1.0.
        stage_verified_archive(&dir, "2.2.0", "cc", b"archive-220").unwrap();
        assert!(dir.join("ros-2.2.0.tar.zst").exists());
        assert!(dir.join("ros-2.1.0.tar.zst").exists());
        assert!(
            !dir.join("ros-2.0.0.tar.zst").exists(),
            "oldest should be pruned"
        );

        // No leftover temp files (atomic rename cleaned up).
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            !names.iter().any(|n| n.ends_with(".tmp")),
            "temp files left: {names:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_tar_zst_with_limits_aborts_on_decompression_bombs() {
        fn build_zst_archive(files: &[(&str, &[u8])]) -> Vec<u8> {
            let mut tar_buf = Vec::new();
            {
                let mut b = tar::Builder::new(&mut tar_buf);
                for (name, body) in files {
                    let mut h = tar::Header::new_gnu();
                    h.set_size(body.len() as u64);
                    h.set_cksum();
                    b.append_data(&mut h, name, *body).unwrap();
                }
                b.finish().unwrap();
            }
            zstd::stream::encode_all(&tar_buf[..], 3).unwrap()
        }

        // 1. Per-entry cap: 2 MiB zero-filled entry compresses to <200 bytes, rejected by 64 KiB entry limit.
        let zero_2mb = vec![0u8; 2 * 1024 * 1024];
        let single_bomb = build_zst_archive(&[("index.html", &zero_2mb)]);
        assert!(
            single_bomb.len() < 4096,
            "compressed bomb should be tiny, got {}",
            single_bomb.len()
        );
        let err_entry =
            extract_tar_zst_with_limits(&single_bomb, 8 * 1024 * 1024, 64 * 1024, 64).unwrap_err();
        assert!(
            err_entry.contains("maximum entry size"),
            "unexpected per-entry error: {err_entry}"
        );

        // 2. Total decompressed stream cap: 4 entries × 64 KiB = 256 KiB payload (> 128 KiB total cap),
        //    each individually within the 96 KiB per-entry cap.
        let chunk = vec![b'A'; 64 * 1024];
        let total_bomb = build_zst_archive(&[
            ("index.html", &chunk),
            ("a.js", &chunk),
            ("b.js", &chunk),
            ("c.js", &chunk),
        ]);
        let err_total =
            extract_tar_zst_with_limits(&total_bomb, 128 * 1024, 96 * 1024, 64).unwrap_err();
        assert!(
            err_total.contains("exceeds maximum total size"),
            "unexpected total-cap error: {err_total}"
        );

        // 3. Entry-count cap: 5 tiny files rejected when max_entries == 4.
        let count_bomb = build_zst_archive(&[
            ("index.html", b"1"),
            ("a.js", b"1"),
            ("b.js", b"1"),
            ("c.js", b"1"),
            ("d.js", b"1"),
        ]);
        let err_count =
            extract_tar_zst_with_limits(&count_bomb, 1024 * 1024, 64 * 1024, 4).unwrap_err();
        assert!(
            err_count.contains("maximum entry count"),
            "unexpected entry-count error: {err_count}"
        );

        // 4. Same archive succeeds when limits accommodate it.
        let ok = extract_tar_zst_with_limits(&count_bomb, 1024 * 1024, 64 * 1024, 5).unwrap();
        assert_eq!(ok.len(), 5);
    }
}
