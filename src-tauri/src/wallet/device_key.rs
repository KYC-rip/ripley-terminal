//! Device-bound keys for the "watch tier": the encrypted output cache and the
//! persisted view pairs (boot-time view-only sync). Tier model:
//!
//!   watch tier  — output cache + view key   → gated by THESE keys
//!   spend tier  — spend key + mnemonic      → gated by the user's password, always
//!
//! TWO device keys, deliberately different backends:
//!
//! * CACHE key — random 32 bytes in a 0600 file next to the app data. Chosen so
//!   that sealing the cache NEVER triggers an OS keychain prompt (macOS shows a
//!   scary ACL password dialog, and unsigned/dev builds re-prompt every rebuild —
//!   users who never opted into anything must never see that). A key file beside
//!   the data defeats grep/backup-tool exposure, not a full-disk attacker — still
//!   strictly better than the historical plaintext cache, at zero UX cost.
//!
//! * WATCH key — the OS keychain (macOS Keychain / Windows Credential Manager /
//!   Linux secret-service), loaded LAZILY: only when the user enables sync-at-
//!   launch (the prompt then has obvious context) or at boot after they already
//!   consented. The view key deserves the stronger backend: keychain material is
//!   only released to this app in an unlocked session, so a cold-seized disk
//!   doesn't yield it. Denied/unavailable → the watch store REFUSES to write
//!   (encrypt-or-don't-write, never plaintext) and enabling fails with a clear
//!   error instead of silently degrading.
//!
//! Subkeys are HKDF-SHA256-derived with distinct info strings, so no AEAD context
//! ever reuses a raw root key.

use std::io::{Read, Write};
#[cfg(all(not(debug_assertions), not(target_os = "android")))]
use std::path::Path;
use std::sync::Mutex;

use hkdf::Hkdf;
use rand::RngCore;
use sha2::Sha256;
use tauri::AppHandle;
use zeroize::Zeroizing;

#[cfg(not(target_os = "android"))]
const KEYRING_SERVICE: &str = "ripley-terminal";
#[cfg(not(target_os = "android"))]
const KEYRING_ENTRY: &str = "watch-key-v1";
const CACHE_KEY_FILE: &str = "device.key";
#[cfg(all(not(debug_assertions), not(target_os = "android")))]
const WATCH_KEY_SLOT_FILE: &str = "watch-key.slot";
#[cfg(not(target_os = "android"))]
const MAX_WATCH_KEY_SLOT: u32 = 64;

/// File-backed root for the cache key. Loaded once at boot; `None` before init,
/// `Some(Some(k))` when loaded, `Some(None)` if the filesystem refused us.
/// Guarded by a `Mutex` (rather than `OnceLock`) so `duress_wipe_all` can zeroize
/// the 32-byte key in RAM immediately.
static FILE_KEY: Mutex<Option<Option<Zeroizing<[u8; 32]>>>> = Mutex::new(None);

/// Keychain-backed root for the watch key. Lazily populated by
/// `ensure_watch_key` (user-action or consented-boot); a failed/denied attempt
/// stays None and advances to a fresh keychain slot for the next retry, so a
/// one-off Deny does not permanently strand the feature.
static WATCH_ROOT: Mutex<Option<Zeroizing<[u8; 32]>>> = Mutex::new(None);

fn get_file_key_clone() -> Option<Zeroizing<[u8; 32]>> {
    FILE_KEY
        .lock()
        .ok()
        .and_then(|g| g.as_ref().and_then(|opt| opt.clone()))
}

/// Fail-closed initialization of the FILE key (used at the very top of `setup()`
/// in Portable Mode before any wallet/agent/AI state is created). Uses exclusive
/// creation (`create_new(true)` + `O_NOFOLLOW`, `0o600` on Unix) and re-reads via
/// `open_confined_read` on `AlreadyExists` — never overwriting an existing key and
/// never degrading to plaintext `.cache`.
pub fn init_file_key_strict(app: &AppHandle) -> Result<(), String> {
    if let Ok(guard) = FILE_KEY.lock() {
        if let Some(existing) = guard.as_ref() {
            return if existing.is_some() {
                Ok(())
            } else {
                Err("Portable device key failed to initialize".into())
            };
        }
    }
    let dir = crate::paths::data_dir(app)?;
    let path = dir.join(CACHE_KEY_FILE);
    let key = load_or_create_file_key_strict(&path, crate::paths::portable_root())?;
    let mut guard = FILE_KEY
        .lock()
        .map_err(|_| "Portable device key lock poisoned".to_string())?;
    if guard.is_none() {
        *guard = Some(Some(key));
    }
    if guard.as_ref().and_then(|v| v.as_ref()).is_some() {
        Ok(())
    } else {
        Err("Portable device key failed to initialize".into())
    }
}

/// Core race-free strict file-key loader/creator (`create_new(true)` + `O_NOFOLLOW`
/// + `0o600`, re-read via `open_confined_read` on `AlreadyExists`). Parameterized
/// on `portable_root` so unit tests can exercise both race-free creation and
/// symlink/hardlink refusal directly.
pub(crate) fn load_or_create_file_key_strict(
    path: &std::path::Path,
    portable_root: Option<&std::path::Path>,
) -> Result<Zeroizing<[u8; 32]>, String> {
    if let Some(root) = portable_root {
        crate::paths::verify_confined_path_under(root, path)?;
    }

    let mut fresh = Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng.fill_bytes(&mut *fresh);

    match crate::paths::create_new_confined_file_under(portable_root, path, true) {
        Ok(mut file) => {
            if portable_root.is_some() {
                crate::paths::check_open_file_identity(&file)?;
            }
            if let Err(e) = file.write_all(&fresh[..]).and_then(|()| file.sync_all()) {
                drop(file);
                if let Some(root) = portable_root {
                    let _ = crate::paths::remove_confined_file_under(root, path);
                } else {
                    let _ = std::fs::remove_file(path);
                }
                return Err(format!("write device.key failed: {e}"));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
            log::info!("cache device key created (strict exclusive)");
            Ok(fresh)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let mut file = if let Some(root) = portable_root {
                crate::paths::open_confined_read_under(root, path)?.0
            } else {
                crate::paths::open_confined_read(path)?.0
            };
            let mut bytes = Zeroizing::new(Vec::new());
            file.read_to_end(&mut bytes)
                .map_err(|re| format!("read existing device.key failed: {re}"))?;
            if bytes.len() != 32 {
                return Err(format!(
                    "device.key has invalid length {} (expected 32) — refusing to overwrite",
                    bytes.len()
                ));
            }
            let mut k = Zeroizing::new([0u8; 32]);
            k.copy_from_slice(&bytes);
            Ok(k)
        }
        Err(e) => Err(format!("create device.key failed: {e}")),
    }
}

/// Load (or create on first run) the FILE key. No prompts, no keychain — safe to
/// call unconditionally at startup. Idempotent. In Portable Mode delegates to
/// fail-closed `init_file_key_strict` so it never degrades to plaintext `.cache`.
pub fn init_file_key(app: &AppHandle) {
    if crate::paths::is_portable() {
        if let Err(e) = init_file_key_strict(app) {
            log::error!("[portable] strict device.key init failed: {e}");
        }
        return;
    }
    if FILE_KEY.lock().ok().is_some_and(|g| g.is_some()) {
        return;
    }
    let Ok(dir) = crate::paths::data_dir(app) else {
        log::warn!("cache device key skipped: app data dir unavailable");
        return;
    };
    let path = dir.join(CACHE_KEY_FILE);
    let loaded = load_or_create_file_key(&path);
    if let Ok(mut guard) = FILE_KEY.lock() {
        if guard.is_none() {
            *guard = Some(loaded);
        }
    }
}

fn load_or_create_file_key(path: &std::path::Path) -> Option<Zeroizing<[u8; 32]>> {
    if let Ok(bytes) = std::fs::read(path) {
        if bytes.len() == 32 {
            let mut k = Zeroizing::new([0u8; 32]);
            k.copy_from_slice(&bytes);
            return Some(k);
        }
        log::warn!(
            "cache device key file has unexpected length {}; regenerating",
            bytes.len()
        );
    }
    let mut k = Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng.fill_bytes(&mut *k);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::write(path, &k[..]) {
        log::warn!("cache device key write failed ({e}); cache stays plaintext");
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    log::info!("cache device key created");
    Some(k)
}

/// Load (or create) the keychain WATCH root. Call ONLY on a consent-backed path
/// (Enable click, or boot when watchSync is already on) — this is what can show
/// the OS keychain prompt. Blocking keyring work runs in spawn_blocking (it
/// panics inside tokio on Linux otherwise). Returns whether the key is ready.
pub async fn ensure_watch_key(app: &AppHandle) -> bool {
    // Portable Mode NEVER touches the host OS keychain and disables Watch Sync
    // unconditionally (checked before `#[cfg(debug_assertions)]` and before `keyring`).
    if crate::paths::is_portable() {
        return false;
    }
    if WATCH_ROOT.lock().map(|g| g.is_some()).unwrap_or(false) {
        return true;
    }

    // An ad-hoc macOS debug executable gets a new code-directory hash after
    // every Rust rebuild. Keychain ACLs therefore treat every hot-reloaded
    // binary as a new app and prompt again even after "Always Allow". Debug
    // builds use the stable 0600 device key with a distinct HKDF context; signed
    // production builds keep the stronger OS-keychain path below.
    #[cfg(debug_assertions)]
    {
        init_file_key(app);
        let Some(root) = get_file_key_clone() else {
            return false;
        };
        if let Ok(mut guard) = WATCH_ROOT.lock() {
            *guard = Some(root);
            log::info!("[watch-sync] debug build using file-backed watch root");
            return true;
        }
        return false;
    }

    #[cfg(all(not(debug_assertions), target_os = "android"))]
    {
        let loaded = crate::android_ensure_watch_key(app).await;
        match loaded {
            Some(k) => {
                if let Ok(mut g) = WATCH_ROOT.lock() {
                    *g = Some(k);
                }
                true
            }
            None => false,
        }
    }

    #[cfg(all(not(debug_assertions), not(target_os = "android")))]
    {
        let Ok(data_dir) = crate::paths::data_dir(app) else {
            log::warn!("[watch-sync] app data dir unavailable");
            return false;
        };
        let slot_path = data_dir.join(WATCH_KEY_SLOT_FILE);
        log::info!(
            "[watch-sync] ensure_watch_key using slot file {}",
            slot_path.display()
        );
        let loaded = tokio::task::spawn_blocking(move || load_or_create_keychain_key(&slot_path))
            .await
            .unwrap_or(None);
        match loaded {
            Some(k) => {
                if let Ok(mut g) = WATCH_ROOT.lock() {
                    *g = Some(k);
                }
                true
            }
            None => false,
        }
    }
}

#[cfg(all(not(debug_assertions), not(target_os = "android")))]
fn load_or_create_keychain_key(slot_path: &Path) -> Option<Zeroizing<[u8; 32]>> {
    let slot = read_watch_key_slot(slot_path);
    let entry_name = watch_key_entry_name(slot);
    log::info!("[watch-sync] loading keychain entry {entry_name} (slot {slot})");
    match load_or_create_keychain_key_for(&entry_name) {
        Some(k) => {
            log::info!("[watch-sync] keychain entry {entry_name} loaded");
            Some(k)
        }
        None => {
            // If the OS remembered a denied ACL for this keychain item, retrying the
            // exact same item can fail without a new prompt. Advance the slot so the
            // next explicit enable attempt uses a fresh keychain item and can ask
            // again. We do not immediately try the next slot here: one click should
            // produce at most one native keychain prompt.
            let next = slot.saturating_add(1).min(MAX_WATCH_KEY_SLOT);
            if next != slot {
                write_watch_key_slot(slot_path, next);
                log::info!("watch key: advanced retry slot to {next}");
            }
            None
        }
    }
}

#[cfg(all(not(debug_assertions), not(target_os = "android")))]
fn load_or_create_keychain_key_for(entry_name: &str) -> Option<Zeroizing<[u8; 32]>> {
    let entry = match keyring::Entry::new(KEYRING_SERVICE, entry_name) {
        Ok(e) => e,
        Err(e) => {
            log::warn!("[watch-sync] keychain entry {entry_name} unavailable ({e})");
            return None;
        }
    };
    match entry.get_secret() {
        Ok(bytes) if bytes.len() == 32 => {
            log::info!("[watch-sync] keychain read ok for {entry_name}");
            let mut k = Zeroizing::new([0u8; 32]);
            k.copy_from_slice(&bytes);
            Some(k)
        }
        Ok(bytes) => {
            // Wrong-sized secret = corrupt/foreign entry. Don't overwrite it (it may
            // belong to something else); treat the keychain as unavailable.
            log::warn!(
                "[watch-sync] keychain entry {entry_name} has unexpected length {}",
                bytes.len()
            );
            None
        }
        Err(keyring::Error::NoEntry) => {
            log::info!("[watch-sync] keychain entry {entry_name} missing; creating");
            let mut k = Zeroizing::new([0u8; 32]);
            rand::rngs::OsRng.fill_bytes(&mut *k);
            match entry.set_secret(&*k) {
                Ok(()) => {
                    log::info!("[watch-sync] created new keychain entry {entry_name}");
                    Some(k)
                }
                Err(e) => {
                    // Could not PERSIST the key → nothing encrypted with it would
                    // survive a restart. Refuse rather than strand data.
                    log::warn!("[watch-sync] keychain write failed for {entry_name}: {e:?}");
                    None
                }
            }
        }
        Err(e) => {
            // NoStorageAccess / PlatformFailure / user denied the ACL prompt.
            log::warn!("[watch-sync] keychain read failed for {entry_name}: {e:?}");
            None
        }
    }
}

#[cfg(not(target_os = "android"))]
fn watch_key_entry_name(slot: u32) -> String {
    if slot == 0 {
        KEYRING_ENTRY.to_string()
    } else {
        format!("{KEYRING_ENTRY}-retry-{slot}")
    }
}

#[cfg(all(not(debug_assertions), not(target_os = "android")))]
fn read_watch_key_slot(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(|slot| slot.min(MAX_WATCH_KEY_SLOT))
        .unwrap_or(0)
}

#[cfg(all(not(debug_assertions), not(target_os = "android")))]
fn write_watch_key_slot(path: &Path, slot: u32) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::write(path, slot.to_string()) {
        log::warn!(
            "[watch-sync] failed to write retry slot {} ({e})",
            path.display()
        );
    } else {
        log::info!("[watch-sync] wrote retry slot {slot} to {}", path.display());
    }
}

/// HKDF-SHA256 subkey with a domain-separating info string.
fn subkey(root: &[u8; 32], info: &[u8]) -> Option<Zeroizing<[u8; 32]>> {
    let hk = Hkdf::<Sha256>::new(None, &root[..]);
    let mut out = Zeroizing::new([0u8; 32]);
    hk.expand(info, &mut *out).ok()?;
    Some(out)
}

/// Key for the encrypted output cache (file-key root — never prompts).
/// None → cache stays plaintext (legacy).
pub fn cache_key() -> Option<Zeroizing<[u8; 32]>> {
    let root = get_file_key_clone()?;
    subkey(&root, b"ripley/cache-v1")
}

/// Key for the persisted view pairs (keychain root — consent-gated, lazy).
/// None → watch store refuses to write and boot sync is skipped.
pub fn watch_key() -> Option<Zeroizing<[u8; 32]>> {
    let g = WATCH_ROOT.lock().ok()?;
    let root = g.as_ref()?;
    subkey(root, b"ripley/watch-v1")
}

/// Key for persisted VPN profile bundles. Profiles contain WireGuard private
/// keys, so they use the consent-gated keychain root and a separate AEAD domain
/// from wallet watch data. None means "refuse to persist", never plaintext.
pub fn vpn_profiles_key() -> Option<Zeroizing<[u8; 32]>> {
    let g = WATCH_ROOT.lock().ok()?;
    let root = g.as_ref()?;
    subkey(root, b"ripley/vpn-profiles-v1")
}

/// Derive the dedicated Portable Mode VPN profiles subkey from a 32-byte `FILE_KEY`
/// root (pure helper for unit tests and `ensure_vpn_profiles_key`).
pub(crate) fn portable_vpn_profiles_subkey(root: &[u8; 32]) -> Option<Zeroizing<[u8; 32]>> {
    subkey(root, b"ripley-terminal:vpn-profiles-portable:v1")
}

/// Ensure the encryption key for `vpn/profiles.v1` is ready:
/// - Standard mode: uses the OS-keychain-backed `ensure_watch_key()` + `vpn_profiles_key()` (unchanged).
/// - Portable Mode: derives a dedicated HKDF-SHA256 subkey from the validated
///   fail-closed portable `FILE_KEY` (`info = b"ripley-terminal:vpn-profiles-portable:v1"`),
///   never touching the host OS keychain.
pub async fn ensure_vpn_profiles_key(app: &AppHandle) -> Option<Zeroizing<[u8; 32]>> {
    if crate::paths::is_portable() {
        init_file_key_strict(app).ok()?;
        let root = get_file_key_clone()?;
        return portable_vpn_profiles_subkey(&root);
    }
    if !ensure_watch_key(app).await {
        return None;
    }
    vpn_profiles_key()
}

/// Zeroize resident `WATCH_ROOT` (and `FILE_KEY` when `wipe_file_key` is true) in RAM,
/// and delete any persisted OS Keychain Watch-Sync credentials (`duress_wipe_all`).
pub async fn purge_watch_and_file_keys(wipe_file_key: bool) {
    if let Ok(mut g) = WATCH_ROOT.lock() {
        *g = None;
    }
    if wipe_file_key {
        if let Ok(mut g) = FILE_KEY.lock() {
            *g = None;
        }
    }
    #[cfg(not(target_os = "android"))]
    if !crate::paths::is_portable() {
        let _ = tokio::task::spawn_blocking(|| {
            for slot in 0..=MAX_WATCH_KEY_SLOT {
                let name = watch_key_entry_name(slot);
                if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, &name) {
                    let _ = entry.delete_credential();
                }
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_file_key_creates_exclusively_and_rereads_without_overwrite() {
        let base = std::env::temp_dir().join(format!(
            "ripley-devkey-test-{}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let canon = std::fs::canonicalize(&base).unwrap();
        let key_path = canon.join("device.key");

        let k1 = load_or_create_file_key_strict(&key_path, Some(&canon)).unwrap();
        let k2 = load_or_create_file_key_strict(&key_path, Some(&canon)).unwrap();
        assert_eq!(&*k1, &*k2, "second call must re-read existing key, never overwrite");

        // Wrong-sized existing file must fail closed (not regenerate/overwrite).
        let bad_path = canon.join("bad.key");
        std::fs::write(&bad_path, b"short").unwrap();
        assert!(load_or_create_file_key_strict(&bad_path, Some(&canon)).is_err());

        // Unix FIFO at device.key must fail immediately (non-blocking) without hanging!
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let fifo_path = canon.join("fifo.key");
            let c_fifo = std::ffi::CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            assert!(load_or_create_file_key_strict(&fifo_path, Some(&canon)).is_err());
        }

        // Portable VPN profile subkey is domain-separated from cache subkey.
        let cache_k = subkey(&k1, b"ripley/cache-v1").unwrap();
        let vpn_k = portable_vpn_profiles_subkey(&k1).unwrap();
        assert_ne!(&*cache_k, &*vpn_k);

        let _ = std::fs::remove_dir_all(&base);
    }
}
