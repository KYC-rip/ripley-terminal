//! Signed over-the-air updates for the RipleyOS UI bundle.
//!
//! - [`ota`]: the trust core — manifest structs, the pinned Ed25519 key, and the pure
//!   verification pipeline (signature → rollback → freshness → backend-compat → size →
//!   content-hash) plus `.tar.zst` in-memory extraction. All decision logic is pure and
//!   unit-tested; see `docs/ota-signed-updates.md`.
//! - [`protocol`]: the `ros://` in-memory content handler.
//!
//! This module owns the launch-time glue: pick the bundle to load (verified cache, else
//! the bundled fallback), re-verify it, and hand the caller a ready [`protocol::RosBundle`].

pub mod ota;
pub mod protocol;

use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use tauri::AppHandle;

enum BundleState {
    Loading,
    Ready(Arc<protocol::RosBundle>),
    Failed,
}

/// Deferred holder for the verified on-device ROS bundle.
///
/// Unpacking + SHA-256 verifying the `.tar.zst` bundle is CPU-bound. Spawning
/// `load_bundle_at_launch()` on a background thread and publishing the result
/// into `BundleSlot` lets `.setup()` create the WebView window immediately without
/// blocking the UI thread; the `ros://` protocol handler waits (bounded) on the
/// slot until ready (or wakes immediately if integrity verification failed).
pub struct BundleSlot {
    inner: Mutex<BundleState>,
    cv: Condvar,
}

impl BundleSlot {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(BundleState::Loading),
            cv: Condvar::new(),
        }
    }

    pub fn set(&self, bundle: protocol::RosBundle) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *g = BundleState::Ready(Arc::new(bundle));
        self.cv.notify_all();
    }

    pub fn set_failed(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *g = BundleState::Failed;
        self.cv.notify_all();
    }

    pub fn get_timeout(&self, timeout: std::time::Duration) -> Option<Arc<protocol::RosBundle>> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match &*g {
                BundleState::Ready(b) => return Some(Arc::clone(b)),
                BundleState::Failed => return None,
                BundleState::Loading => {
                    let rem = deadline.saturating_duration_since(std::time::Instant::now());
                    if rem.is_zero() {
                        return None;
                    }
                    let (next, res) = self
                        .cv
                        .wait_timeout(g, rem)
                        .unwrap_or_else(|e| e.into_inner());
                    g = next;
                    if res.timed_out() {
                        return match &*g {
                            BundleState::Ready(b) => Some(Arc::clone(b)),
                            _ => None,
                        };
                    }
                }
            }
        }
    }
}

impl Default for BundleSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// Semver of the bundle actually loaded into RAM at launch (`CARGO_PKG_VERSION` for bundled
/// fallback, or `state.version` if a cached OTA was loaded). Lets manual `check_ros_update`
/// report `updated: true` ("staged for next launch") when a background check staged a newer
/// archive during this session instead of falsely claiming the running UI is already current.
static LAUNCHED_SEMVER: OnceLock<String> = OnceLock::new();

/// The fallback ROS bundle, embedded in the signed binary at build time (so it is always
/// present and covered by the native build provenance — the root of trust). At load its
/// bytes are re-checked against [`ota::FALLBACK_SHA256`].
const FALLBACK_ARCHIVE: &[u8] = include_bytes!("../../resources/ros-fallback.tar.zst");

/// `app_data_dir()/ota` — where verified update archives + `state.json` live.
fn ota_dir(app: &AppHandle) -> Result<PathBuf, String> {
    crate::paths::data_dir(app).map(|d| d.join("ota"))
}

/// Read the active-bundle pointer, if any.
fn read_state(app: &AppHandle) -> Option<ota::State> {
    let path = ota_dir(app).ok()?.join("state.json");
    let raw = crate::paths::read_confined_bytes(&path).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// True when a cached OTA `version` is strictly newer than this native binary's own
/// bundled fallback (`CARGO_PKG_VERSION`). Upgrading the native app (e.g. `2.1.23` ->
/// `2.1.24`) automatically supersedes older cached OTAs (e.g. `2.1.23.1`) instead of
/// leaving the user stuck on stale cached JS.
fn is_newer_than_bundled(candidate: &str) -> bool {
    match (
        ota::parse_semver(candidate),
        ota::parse_semver(env!("CARGO_PKG_VERSION")),
    ) {
        (Some(c), Some(b)) => c > b,
        _ => false,
    }
}

/// Resolve-at-launch + re-verify (runbook §5.2–5.3). Returns a ready in-memory bundle:
///
/// 1. If `state.json` names a cached archive strictly newer than this binary's bundled
///    fallback (`CARGO_PKG_VERSION`), read it and re-hash against `state.sha256` — this
///    closes the TOCTOU/tamper window between the download-time check and now. On any
///    mismatch, read error, or native-upgrade supersession, fall through to the fallback.
/// 2. Otherwise (or on cache failure) use the binary-embedded fallback, re-checked
///    against the pinned [`ota::FALLBACK_SHA256`].
///
/// A `None` return means even the fallback failed its own integrity check — the binary
/// itself is compromised; the caller should refuse to load ROS (fail closed).
pub fn load_bundle_at_launch(app: &AppHandle) -> Option<protocol::RosBundle> {
    if let (Ok(dir), Some(state)) = (ota_dir(app), read_state(app)) {
        if !is_newer_than_bundled(&state.version) {
            log::info!(
                "[ota] native bundle v{} supersedes cached OTA v{} — using bundled fallback",
                env!("CARGO_PKG_VERSION"),
                state.version
            );
            let _ = crate::paths::remove_confined_file(&dir.join("state.json"));
        } else {
            let path = dir.join(format!("ros-{}.tar.zst", state.version));
            match crate::paths::read_confined_bytes(&path) {
                Ok(bytes) if ota::verify_archive_hash(&bytes, &state.sha256) => {
                    match protocol::RosBundle::from_archive(&bytes) {
                        Ok(b) => {
                            log::info!("[ota] loaded verified cache bundle v{}", state.version);
                            let _ = LAUNCHED_SEMVER.set(state.version.clone());
                            return Some(b);
                        }
                        Err(e) => log::warn!(
                            "[ota] cache archive v{} unreadable ({e}) — using fallback",
                            state.version
                        ),
                    }
                }
                Ok(_) => log::warn!("[ota] cache archive hash mismatch — using fallback"),
                Err(e) => log::warn!("[ota] cache archive missing ({e}) — using fallback"),
            }
            // The cached archive named by state.json is gone/corrupt: drop the stale pointer
            // so status + the rollback gate reflect the fallback and the updater re-fetches
            // that version instead of treating it as already-installed.
            let _ = crate::paths::remove_confined_file(&dir.join("state.json"));
        }
    }

    // Bundled fallback (first run, offline, or a bad cache).
    if !ota::verify_archive_hash(FALLBACK_ARCHIVE, ota::FALLBACK_SHA256) {
        log::error!("[ota] bundled fallback failed its pinned hash — refusing to load ROS");
        return None;
    }
    match protocol::RosBundle::from_archive(FALLBACK_ARCHIVE) {
        Ok(b) => {
            log::info!("[ota] loaded bundled fallback ({} files)", b.len());
            let _ = LAUNCHED_SEMVER.set(env!("CARGO_PKG_VERSION").to_string());
            Some(b)
        }
        Err(e) => {
            log::error!("[ota] bundled fallback is corrupt ({e}) — refusing to load ROS");
            None
        }
    }
}

/// The currently active bundle version for status reporting: the cached state version
/// when strictly newer than the native bundled fallback, else `"fallback"`.
pub fn active_version(app: &AppHandle) -> String {
    read_state(app)
        .map(|s| s.version)
        .filter(|v| is_newer_than_bundled(v))
        .unwrap_or_else(|| "fallback".to_string())
}

/// Current version for the rollback gate, RECONCILED with reality: the cached state
/// version only if its archive is present, hashes to `state.sha256`, AND is strictly
/// newer than `CARGO_PKG_VERSION`; otherwise `CARGO_PKG_VERSION` (the bundled fallback's
/// floor). That way native `2.1.23` only accepts OTAs `> 2.1.23` (e.g. `2.1.23.1`), and a
/// lost/corrupt cache still allows re-fetching that newer OTA. Pure (no side effects).
fn current_semver(app: &AppHandle) -> String {
    if let (Ok(dir), Some(state)) = (ota_dir(app), read_state(app)) {
        if is_newer_than_bundled(&state.version) {
            let path = dir.join(format!("ros-{}.tar.zst", state.version));
            if let Ok(bytes) = crate::paths::read_confined_bytes(&path) {
                if ota::verify_archive_hash(&bytes, &state.sha256) {
                    return state.version;
                }
            }
        }
    }
    env!("CARGO_PKG_VERSION").to_string()
}

/// The manifest URL to check. Pinned to `ota::OTA_MANIFEST_URL` in release; a DEV-ONLY
/// `OTA_MANIFEST_URL` env var overrides it in debug builds (local test servers), ignored
/// + warned in release — same posture as the ROS_URL dev-gate (a shipped wallet must
/// never fetch updates from an attacker-chosen origin; the pinned signature key limits
/// blast radius anyway, but we don't even try a foreign host).
fn manifest_url() -> String {
    #[cfg(debug_assertions)]
    if let Ok(u) = std::env::var("OTA_MANIFEST_URL") {
        let u = u.trim();
        if !u.is_empty() {
            log::warn!("[ota] using dev OTA_MANIFEST_URL override: {u}");
            return u.to_string();
        }
    }
    #[cfg(not(debug_assertions))]
    if let Ok(u) = std::env::var("OTA_MANIFEST_URL") {
        if !u.trim().is_empty() {
            println!("[ota/warn] OTA_MANIFEST_URL ignored in release build (dev-only override)");
        }
    }
    ota::OTA_MANIFEST_URL.to_string()
}

/// The archive URL to download, derived from the PINNED manifest URL's directory rather
/// than the server-controlled `manifest.url` field — so the download origin is pinned to
/// the same trusted host as the manifest, and a (signed) manifest can't redirect the
/// fetch to an arbitrary host. e.g. `…/ota/manifest.json` → `…/ota/ros-<version>.tar.zst`.
fn archive_url_for(manifest_url: &str, version: &str) -> String {
    let base = manifest_url
        .rsplit_once('/')
        .map(|(b, _)| b)
        .unwrap_or(manifest_url);
    format!("{base}/ros-{version}.tar.zst")
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Result of an update check (serialized to the renderer).
#[derive(Debug, Clone, serde::Serialize)]
pub struct CheckResult {
    /// A newer bundle was verified + staged (applies next launch).
    pub updated: bool,
    /// Already on the newest signed bundle.
    pub up_to_date: bool,
    /// The staged version (when `updated`) or the current version (when `up_to_date`).
    pub version: Option<String>,
    /// Present on any failure; the current bundle is left untouched (fail-closed).
    pub error: Option<String>,
}

impl CheckResult {
    fn updated(v: String) -> Self {
        Self {
            updated: true,
            up_to_date: false,
            version: Some(v),
            error: None,
        }
    }
    fn up_to_date(v: String) -> Self {
        Self {
            updated: false,
            up_to_date: true,
            version: Some(v),
            error: None,
        }
    }
    fn err(e: String) -> Self {
        Self {
            updated: false,
            up_to_date: false,
            version: None,
            error: Some(e),
        }
    }
}

/// Fetch → verify → download → hash → atomically stage a newer signed bundle (runbook
/// §5.1). Applies on the NEXT launch. Every failure is fail-closed: the current cache /
/// state is left untouched. The server is never trusted — the signature is checked over
/// the raw manifest bytes before parsing, and the archive against the manifest hash.
pub async fn check_and_stage_update(app: &AppHandle) -> CheckResult {
    use crate::commands::system::proxied_get_bytes;
    use std::time::Duration;

    // 1. manifest + hybrid detached sigs (Ed25519 + ML-DSA-65; routed via onion in Tor mode).
    let m_url = manifest_url();
    let manifest_raw =
        match proxied_get_bytes(app, &m_url, Duration::from_secs(45), Some(1 << 20)).await {
            Ok(b) => b,
            // Over Tor/SOCKS, `http_over_stream` maps HTTP 404 (empty OTA bucket before
            // the first release) to `Err("HTTP 404 ...")`. Treat cleanly as up to date.
            Err(e) if e.contains("HTTP 404") => {
                log::info!("OTA manifest not published yet (404); staying on bundled RipleyOS");
                return CheckResult::up_to_date(current_semver(app));
            }
            Err(e) => return CheckResult::err(format!("manifest fetch failed: {e}")),
        };
    // If the OTA endpoint isn't published yet, static hosts return an HTML SPA fallback
    // (`<!doctype html>...`) instead of a JSON manifest. Treat cleanly as no update yet
    // rather than failing with a noisy signature cap error on every launch.
    let first_non_ws = manifest_raw.iter().copied().find(|b| !b.is_ascii_whitespace());
    if first_non_ws != Some(b'{') {
        log::info!("OTA manifest endpoint not published yet (non-JSON response); staying on bundled RipleyOS");
        return CheckResult::up_to_date(current_semver(app));
    }
    let sig_url = format!("{m_url}.sig");
    let sig = match proxied_get_bytes(app, &sig_url, Duration::from_secs(45), Some(4096)).await {
        Ok(b) => b,
        Err(e) => return CheckResult::err(format!("Ed25519 signature fetch failed: {e}")),
    };
    let pq_sig_url = format!("{m_url}.mldsa65.sig");
    let pq_sig =
        match proxied_get_bytes(app, &pq_sig_url, Duration::from_secs(45), Some(8192)).await {
            Ok(b) => b,
            Err(e) => return CheckResult::err(format!("ML-DSA-65 signature fetch failed: {e}")),
        };

    // 2. Hybrid verify + gate (pure; both pinned keys + injected clock/current/backend).
    let current = current_semver(app);
    let manifest = match ota::evaluate_manifest(
        &ota::OTA_UPDATE_PUBKEY,
        &ota::OTA_UPDATE_MLDSA65_PUBKEY,
        &manifest_raw,
        &sig,
        &pq_sig,
        now_unix(),
        &current,
        env!("CARGO_PKG_VERSION"),
    ) {
        Ok(m) => m,
        // "not newer" isn't an error — we're already current on disk, UNLESS this archive was
        // staged after launch during the current session (running RAM bundle is still older).
        Err(ota::OtaReject::Rollback { .. }) => {
            if let Some(launched) = LAUNCHED_SEMVER.get() {
                if let (Some(cur_v), Some(run_v)) =
                    (ota::parse_semver(&current), ota::parse_semver(launched))
                {
                    if cur_v > run_v {
                        return CheckResult::updated(current);
                    }
                }
            }
            return CheckResult::up_to_date(current);
        }
        Err(e) => return CheckResult::err(e.to_string()),
    };

    // 3. Download the archive from the PINNED origin (derived from the manifest URL, not
    //    the manifest's own `url` field), generous timeout (5 min for ~23 MiB over Tor) +
    //    hard size cap; verify its hash.
    let archive_url = archive_url_for(&m_url, &manifest.version);
    let archive = match proxied_get_bytes(
        app,
        &archive_url,
        Duration::from_secs(300),
        Some(ota::OTA_MAX_BYTES),
    )
    .await
    {
        Ok(b) => b,
        Err(e) => return CheckResult::err(format!("archive download failed: {e}")),
    };
    if !ota::verify_archive_hash(&archive, &manifest.sha256) {
        return CheckResult::err("archive sha256 does not match the signed manifest".into());
    }

    // 4. Atomically stage; applies next launch.
    let dir = match ota_dir(app) {
        Ok(d) => d,
        Err(e) => return CheckResult::err(format!("ota dir unavailable: {e}")),
    };
    if let Err(e) =
        ota::stage_verified_archive(&dir, &manifest.version, &manifest.sha256, &archive)
    {
        return CheckResult::err(format!("staging failed: {e}"));
    }
    log::info!(
        "[ota] staged verified bundle v{} (applies next launch)",
        manifest.version
    );
    CheckResult::updated(manifest.version)
}

/// Boot-time OTA check helper: lets the window paint first, then in Tor mode waits up to
/// 90s for Arti Tor to finish bootstrapping before fetching the manifest (instead of a
/// blind 8s sleep that routinely raced Tor bootstrap).
pub async fn wait_for_network_then_check(app: &AppHandle) -> CheckResult {
    use std::time::Duration;
    use tauri::Manager;

    tokio::time::sleep(Duration::from_secs(5)).await;
    if crate::wallet::scanner::read_routing_mode(app) == "tor" {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        while tokio::time::Instant::now() < deadline {
            if app.state::<crate::tor::TorState>().get_client().await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    check_and_stage_update(app).await
}

/// Status for the Settings UI.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ChannelStatus {
    /// The bundle that will load (cached version, or "fallback").
    pub active_version: String,
    /// Where ROS loads from: "beta" (app.ros.rip) or "ota" (ros://local).
    pub source: String,
}

/// Manual "check for updates now" (Settings). Verifies + stages a newer bundle; the
/// result reports updated / up-to-date / error without mutating the running UI.
#[tauri::command]
pub async fn check_ros_update(app: AppHandle) -> Result<CheckResult, String> {
    Ok(check_and_stage_update(&app).await)
}

/// Current OTA channel status for the Settings UI.
#[tauri::command]
pub async fn ros_channel_status(app: AppHandle) -> Result<ChannelStatus, String> {
    Ok(ChannelStatus {
        active_version: active_version(&app),
        source: crate::commands::config::read_ros_source(&app),
    })
}

#[cfg(test)]
mod bundle_slot_tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Duration;

    #[test]
    fn bundle_slot_wakes_immediately_on_ready_and_failure() {
        let slot = Arc::new(BundleSlot::new());
        let writer = Arc::clone(&slot);
        let t = std::thread::spawn(move || {
            let mut m = HashMap::new();
            m.insert("index.html".to_string(), b"ok".to_vec());
            writer.set(protocol::RosBundle::from_map(m));
        });
        let got = slot.get_timeout(Duration::from_secs(5)).expect("bundle ready");
        assert_eq!(got.len(), 1);
        t.join().unwrap();

        let failed = Arc::new(BundleSlot::new());
        let fwriter = Arc::clone(&failed);
        let t2 = std::thread::spawn(move || {
            fwriter.set_failed();
        });
        let start = std::time::Instant::now();
        assert!(failed.get_timeout(Duration::from_secs(5)).is_none());
        assert!(start.elapsed() < Duration::from_secs(2));
        t2.join().unwrap();
    }
}
