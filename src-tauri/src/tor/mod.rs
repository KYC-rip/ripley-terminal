use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::RwLock;

use arti_client::{TorClient, TorClientConfig};
use rand::RngCore;
use tauri::AppHandle;
use tor_rtcompat::PreferredRuntime;
use zeroize::Zeroizing;

mod socks;
#[allow(unused_imports)]
pub use socks::{
    auth_socks_port, clear_embed_tab_domain, is_tor_ready, set_browser_win_domain,
    set_embed_domain, set_embed_tab_domain, socks_port, stop_all_embed_webview_listeners,
    stop_all_listeners as stop_all_socks_listeners, stop_webview_listener, webview_socks_port,
};
mod transport;
pub use transport::{
    reset_socks_batch_stats, take_socks_batch_summary, ArtiTransport, SocksTransport,
};
// tor_get/socks_get route HTTPS GETs (nodes.json, price) over Tor / an external
// SOCKS proxy with TLS; tor_http is the shared hyper-over-arti helper.
#[allow(unused_imports)]
pub use transport::{
    parse_url, socks_get, socks_get_capped, socks_get_with_headers, tor_get, tor_get_capped,
    tor_get_with_headers, tor_http, tor_request_full, tor_request_full_with_timeout,
    tor_request_with_headers,
};

/// Maximum number of domain/scope-isolated `TorClient` handles cached in the LRU pool.
const MAX_ISOLATED_SCOPES: usize = 32;

/// Surface Tor bootstrap status to the renderer's status chip. Piggybacks on
/// core-log with source="TOR_STATUS" because Tauri v2 custom events don't reach
/// JS from background tokio tasks (same workaround as SYNC_DATA). The renderer
/// parses the message as "status|percent|message".
fn emit_tor_status(app: &AppHandle, status: &str, percent: Option<u8>, message: Option<&str>) {
    crate::emit_log(
        app,
        "TOR_STATUS",
        "info",
        &format!(
            "{}|{}|{}",
            status,
            percent.unwrap_or(0),
            message.unwrap_or("")
        ),
    );
}

/// Tor state manager using arti-client (pure Rust Tor implementation).
/// Replaces the bundled Tor binary entirely — no subprocess, no 61MB binary.
pub struct TorState {
    inner: Arc<RwLock<TorInner>>,
    launch_token: Zeroizing<String>,
}

pub(crate) struct TorInner {
    pub(crate) status: TorStatus,
    /// Primary `TorClient` reserved for Monero daemon RPCs (`ArtiTransport`) and `tor_circuit`.
    pub(crate) client: Option<TorClient<PreferredRuntime>>,
    /// Dedicated `isolated_client()` for `ros_native_fetch` / `proxied_get` / `openalias`
    /// so general web/API traffic NEVER shares circuits with Monero wallet RPCs or WebViews.
    pub(crate) fetch_client: Option<TorClient<PreferredRuntime>>,
    /// Bounded LRU of per-scope `isolated_client()` instances (`main`, `xapp`, `browser:<domain>`, …).
    pub(crate) scoped_clients: VecDeque<(String, TorClient<PreferredRuntime>)>,
    /// Per-launch 128-bit secret token (32 lowercase hex chars) required by RFC 1929 SOCKS5 auth.
    pub(crate) launch_token: Zeroizing<String>,
}

impl TorInner {
    pub(crate) fn get_or_create_scoped_client(
        &mut self,
        scope: &str,
    ) -> Option<TorClient<PreferredRuntime>> {
        let base = self.client.as_ref()?.clone();
        if let Some(pos) = self.scoped_clients.iter().position(|(k, _)| k == scope) {
            let entry = self.scoped_clients.remove(pos)?;
            let client = entry.1.clone();
            self.scoped_clients.push_back(entry);
            return Some(client);
        }
        let iso = base.isolated_client();
        if self.scoped_clients.len() >= MAX_ISOLATED_SCOPES {
            self.scoped_clients.pop_front();
        }
        self.scoped_clients.push_back((scope.to_string(), iso.clone()));
        Some(iso)
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub enum TorStatus {
    Disconnected,
    Bootstrapping { percent: u8 },
    Connected,
    Error { message: String },
}

fn generate_launch_token() -> Zeroizing<String> {
    let mut raw = Zeroizing::new([0u8; 16]);
    rand::rngs::OsRng.fill_bytes(&mut *raw);
    Zeroizing::new(hex::encode(*raw))
}

impl TorState {
    pub fn new() -> Self {
        let token = generate_launch_token();
        Self {
            inner: Arc::new(RwLock::new(TorInner {
                status: TorStatus::Disconnected,
                client: None,
                fetch_client: None,
                scoped_clients: VecDeque::with_capacity(MAX_ISOLATED_SCOPES),
                launch_token: token.clone(),
            })),
            launch_token: token,
        }
    }

    /// Return an RFC 1929 authenticated loopback SOCKS5 URL (`socks5://<scope>:<token>@127.0.0.1:<port>`)
    /// backed by a per-scope `TorClient::isolated_client()`.
    #[allow(dead_code)]
    pub fn authenticated_socks_url(&self, scope: &str) -> Result<String, String> {
        let port = socks::ensure_auth_listener(self.inner.clone())?;
        Ok(format!(
            "socks5://{scope}:{}@127.0.0.1:{port}",
            self.launch_token.as_str()
        ))
    }

    /// Bind (or reuse) an isolated ephemeral loopback SOCKS5 listener for a WebView surface
    /// (`"main"`, `"xapp"`, `"browser-embed"`, `"browser-win"`, `"android-webview"`).
    pub fn ensure_webview_proxy(&self, scope: &str) -> Result<u16, String> {
        socks::ensure_webview_listener(self.inner.clone(), scope)
    }

    pub async fn get_status(&self) -> TorStatus {
        self.inner.read().await.status.clone()
    }

    /// Bootstrap the Tor network connection using arti-client.
    ///
    /// After connecting, the daemon RPC transport (simple-request) can be
    /// configured to route through Tor by using arti's SOCKS proxy or
    /// by using the TorClient directly for stream isolation.
    pub async fn connect(&self, app: &AppHandle) -> Result<(), String> {
        use std::time::Duration;
        // arti's `bootstrap()` retries internally FOREVER, so without a ceiling a
        // slow/blocked network sits in "Bootstrapping…" with no error and no
        // recovery. Bound each attempt and retry a few times with a fresh client
        // (a wedged one won't recover), then surface a real error.
        const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(75);
        const MAX_ATTEMPTS: u32 = 3;

        let runtime =
            PreferredRuntime::current().map_err(|e| format!("Tor needs an async runtime: {e}"))?;

        let portable = crate::paths::is_portable();
        let mut last_err = String::from("unknown");
        let mut permanent_err: Option<String> = None;
        for attempt in 1..=MAX_ATTEMPTS {
            {
                let mut inner = self.inner.write().await;
                inner.status = TorStatus::Bootstrapping { percent: 0 };
            }
            let note = (attempt > 1).then(|| format!("retry {attempt}/{MAX_ATTEMPTS}"));
            emit_tor_status(app, "bootstrapping", Some(0), note.as_deref());

            // Build TorClientConfig: Android has no $HOME/XDG directory and its
            // /data/user/0 parent permissions trip fs-mistrust, so point Arti explicitly
            // at the app-private data/cache directories inside the UID sandbox.
            #[cfg(target_os = "android")]
            let tor_config = {
                use tauri::Manager;
                let data_dir = app
                    .path()
                    .app_data_dir()
                    .map_err(|e| format!("Tor data dir unavailable: {e}"))?
                    .join("arti-state");
                let cache_dir = app
                    .path()
                    .app_cache_dir()
                    .unwrap_or_else(|_| data_dir.with_file_name("arti-cache"))
                    .join("arti-cache");
                let _ = std::fs::create_dir_all(&data_dir);
                let _ = std::fs::create_dir_all(&cache_dir);
                let mut builder = TorClientConfig::builder();
                builder
                    .storage()
                    .state_dir(tor_config_path::CfgPath::new_literal(data_dir))
                    .cache_dir(tor_config_path::CfgPath::new_literal(cache_dir))
                    .permissions()
                    .dangerously_trust_everyone();
                builder
                    .build()
                    .map_err(|e| format!("Tor config build failed: {e}"))?
            };
            #[cfg(not(target_os = "android"))]
            let tor_config = if portable {
                let state_dir = crate::paths::arti_state_dir()
                    .ok_or_else(|| "Portable Tor state dir unavailable".to_string())?;
                let cache_dir = crate::paths::arti_cache_dir()
                    .ok_or_else(|| "Portable Tor cache dir unavailable".to_string())?;
                // Audit both Arti subtrees BEFORE calling Arti/fs-mistrust/SQLite:
                // Arti's fs-mistrust follows symlinks on `dir.sqlite3`/`dir.lock`, so
                // reject any pre-planted symlink, reparse point, hardlink, or unsafe
                // permissions up front (fail-closed, permanent error).
                if let Err(e) = crate::paths::audit_confined_tree(&state_dir)
                    .and_then(|()| crate::paths::audit_confined_tree(&cache_dir))
                {
                    permanent_err = Some(format!(
                        "Portable Tor directory failed confinement/permission checks (Arti requires a private POSIX filesystem like LUKS2/ext4, not FAT32/exFAT): {e}"
                    ));
                    break;
                }
                match arti_client::config::TorClientConfigBuilder::from_directories(
                    &state_dir, &cache_dir,
                )
                .build()
                {
                    Ok(cfg) => cfg,
                    Err(e) => {
                        let (is_perm, formatted) =
                            classify_tor_error_chain(&e, "Tor config build failed", true);
                        if is_perm {
                            permanent_err = Some(formatted);
                        } else {
                            last_err = formatted;
                        }
                        break;
                    }
                }
            } else {
                TorClientConfig::default()
            };

            // Recover from mass-disabled guard sets (`TooManyIndeterminateFailures` across
            // >=75% of sampled guards or <3 usable guards left after transient offline/VPN
            // disruptions) BEFORE Arti loads `guards.json` into `tor-guardmgr`.
            maybe_heal_arti_guards(app, portable);

            // Fresh UNBOOTSTRAPPED client each attempt so we can stream progress
            // to the UI (first run can take 30-120s).
            let client = match TorClient::with_runtime(runtime.clone())
                .config(tor_config)
                .create_unbootstrapped()
            {
                Ok(c) => c,
                Err(e) => {
                    let (is_perm, formatted) =
                        classify_tor_error_chain(&e, "client init failed", portable);
                    if is_perm {
                        permanent_err = Some(formatted);
                    } else {
                        last_err = formatted;
                    }
                    break;
                }
            };

            // Forward bootstrap progress to the UI until traffic-ready.
            let mut events = client.bootstrap_events();
            let inner = self.inner.clone();
            let app_clone = app.clone();
            let progress = tokio::spawn(async move {
                use futures::StreamExt;
                let mut last_logged_milestone: u8 = 0;
                while let Some(status) = events.next().await {
                    let percent = (status.as_frac() * 100.0).round() as u8;
                    {
                        let mut g = inner.write().await;
                        if matches!(g.status, TorStatus::Bootstrapping { .. }) {
                            g.status = TorStatus::Bootstrapping { percent };
                        }
                    }
                    emit_tor_status(&app_clone, "bootstrapping", Some(percent), None);
                    let milestone = (percent / 25) * 25;
                    if (25..100).contains(&milestone) && milestone > last_logged_milestone {
                        last_logged_milestone = milestone;
                        crate::emit_log(
                            &app_clone,
                            "Tor",
                            "info",
                            &format!("🧅 Tor bootstrap {percent}%…"),
                        );
                    }
                    if status.ready_for_traffic() {
                        break;
                    }
                }
            });

            let result = tokio::time::timeout(BOOTSTRAP_TIMEOUT, client.bootstrap()).await;
            progress.abort();

            match result {
                Ok(Ok(())) => {
                    let fetch_iso = client.isolated_client();
                    let mut inner = self.inner.write().await;
                    inner.fetch_client = Some(fetch_iso);
                    inner.scoped_clients.clear();
                    inner.client = Some(client);
                    inner.status = TorStatus::Connected;
                    drop(inner);
                    socks::set_tor_ready(true);
                    // Bring up the RFC 1929 authenticated loopback SOCKS5 listener (and on
                    // Android, the dedicated WebView listener) once Tor is traffic-ready.
                    if let Err(e) = socks::ensure_auth_listener(self.inner.clone()) {
                        log::warn!("[tor-socks] auth proxy start failed: {e}");
                    }
                    #[cfg(target_os = "android")]
                    if let Err(e) =
                        socks::ensure_webview_listener(self.inner.clone(), "android-webview")
                    {
                        log::warn!("[tor-socks] android webview proxy start failed: {e}");
                    }
                    #[cfg(target_os = "android")]
                    crate::android_sync_proxy(app);
                    emit_tor_status(app, "connected", Some(100), None);
                    log::info!("Tor connected via arti (pure Rust) on attempt {attempt}");
                    return Ok(());
                }
                Ok(Err(e)) => {
                    let (is_perm, formatted) =
                        classify_tor_error_chain(&e, "bootstrap error", portable);
                    if is_perm {
                        permanent_err = Some(formatted);
                        break;
                    }
                    last_err = formatted;
                }
                Err(_) => last_err = format!("timed out after {}s", BOOTSTRAP_TIMEOUT.as_secs()),
            }
            log::warn!("Tor bootstrap attempt {attempt}/{MAX_ATTEMPTS} failed: {last_err}");
            if attempt < MAX_ATTEMPTS {
                emit_tor_status(
                    app,
                    "bootstrapping",
                    Some(0),
                    Some(&format!("attempt {attempt} failed; retrying…")),
                );
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }

        socks::set_tor_ready(false);
        let msg = if let Some(perm) = permanent_err {
            perm
        } else {
            format!("Tor bootstrap failed after {MAX_ATTEMPTS} attempts: {last_err}")
        };
        {
            let mut inner = self.inner.write().await;
            inner.client = None;
            inner.fetch_client = None;
            inner.scoped_clients.clear();
            inner.status = TorStatus::Error {
                message: msg.clone(),
            };
        }
        emit_tor_status(app, "error", None, Some(&msg));
        log::error!("{msg}");
        Err(msg)
    }

    /// Get the primary arti `TorClient` for Monero daemon RPCs (`ArtiTransport`) and `tor_circuit`.
    pub async fn get_client(&self) -> Option<TorClient<PreferredRuntime>> {
        self.inner.read().await.client.clone()
    }

    /// Get the isolated `TorClient` dedicated to `ros_native_fetch` / web / API requests
    /// (separate circuits from Monero wallet RPCs, `XApp`, and `Browser`).
    pub async fn get_fetch_client(&self) -> Option<TorClient<PreferredRuntime>> {
        let existing = self.inner.read().await.fetch_client.clone();
        if existing.is_some() {
            return existing;
        }
        let mut inner = self.inner.write().await;
        if inner.fetch_client.is_none() {
            if let Some(base) = inner.client.as_ref() {
                inner.fetch_client = Some(base.isolated_client());
            }
        }
        inner.fetch_client.clone()
    }

    /// Get or derive a scope-isolated `TorClient` from the bounded LRU pool.
    #[allow(dead_code)]
    pub async fn get_scoped_client(&self, scope: &str) -> Option<TorClient<PreferredRuntime>> {
        self.inner.write().await.get_or_create_scoped_client(scope)
    }

    /// Re-bind the authenticated loopback SOCKS5 listener (and Android's WebView listener)
    /// whenever Arti is already connected. Needed when switching `routingMode` from
    /// `"clearnet"`/`"custom"` back to `"tor"` without tearing down the live `TorClient`.
    pub async fn ensure_socks_listeners_if_connected(&self) -> bool {
        let connected = {
            let inner = self.inner.read().await;
            matches!(inner.status, TorStatus::Connected) && inner.client.is_some()
        };
        if !connected {
            return false;
        }
        socks::set_tor_ready(true);
        if let Err(e) = socks::ensure_auth_listener(self.inner.clone()) {
            log::warn!("[tor-socks] auth proxy re-bind failed: {e}");
        }
        #[cfg(target_os = "android")]
        if let Err(e) = socks::ensure_webview_listener(self.inner.clone(), "android-webview") {
            log::warn!("[tor-socks] android webview proxy re-bind failed: {e}");
        }
        true
    }

    pub async fn disconnect(&self) {
        socks::set_tor_ready(false);
        socks::stop_all_listeners(true);
        let mut inner = self.inner.write().await;
        inner.client = None;
        inner.fetch_client = None;
        inner.scoped_clients.clear();
        inner.status = TorStatus::Disconnected;
        log::info!("Tor disconnected");
    }

    /// Switch Arti into low-power `DormantMode::Soft` when Android is backgrounded or screen-off
    /// (halting preemptive circuit building and idle directory traffic while still waking
    /// transparently on demand), and back to `DormantMode::Normal` on foreground resume.
    #[cfg(target_os = "android")]
    pub async fn set_dormant(&self, dormant: bool) {
        let client = self.inner.read().await.client.clone();
        if let Some(c) = client {
            let mode = if dormant {
                arti_client::DormantMode::Soft
            } else {
                arti_client::DormantMode::Normal
            };
            c.set_dormant(mode);
            log::debug!("Arti Tor dormant mode -> {mode:?}");
        }
    }

    /// Reconnect Arti cleanly after an OS network transition (e.g. Android Wi-Fi ↔ cellular)
    /// when a client was already connected or bootstrapping.
    #[cfg(target_os = "android")]
    pub async fn refresh_after_network_change(&self, app: &AppHandle) {
        let should_reconnect = {
            let inner = self.inner.read().await;
            matches!(
                inner.status,
                TorStatus::Connected | TorStatus::Bootstrapping { .. } | TorStatus::Error { .. }
            )
        };
        if !should_reconnect {
            return;
        }
        self.disconnect().await;
        let _ = self.connect(app).await;
    }
}

/// Inspect an Arti `guards.json` document and clear `"disabled"` flags ONLY when a
/// guard set is exhausted by mass indeterminate failures (`usable < 3` or `>= 75%`
/// of sampled guards disabled). Preserves all sampled guard identities and `confirmed`
/// guard pinning so normal Tor guard-rotation resistance remains intact.
pub(crate) fn heal_exhausted_guards_json(raw: &str) -> Option<(String, usize, usize)> {
    let mut root: serde_json::Value = serde_json::from_str(raw).ok()?;
    let sets = root.as_object_mut()?;
    let mut healed_total = 0usize;
    let mut affected_set_total = 0usize;

    for (_set_name, set_val) in sets.iter_mut() {
        let Some(guards) = set_val
            .as_object_mut()
            .and_then(|o| o.get_mut("guards"))
            .and_then(|g| g.as_array_mut())
        else {
            continue;
        };
        let set_total = guards.len();
        if set_total == 0 {
            continue;
        }
        let mut set_disabled = 0usize;
        let mut set_usable = 0usize;
        for g in guards.iter() {
            let is_disabled = g.get("disabled").is_some_and(|v| !v.is_null());
            let is_unlisted = g.get("unlisted_since").is_some_and(|v| !v.is_null());
            if is_disabled {
                set_disabled += 1;
            }
            if !is_disabled && !is_unlisted {
                set_usable += 1;
            }
        }
        if set_disabled > 0 && (set_usable < 3 || set_disabled * 4 >= set_total * 3) {
            let mut cleared_in_set = 0usize;
            for g in guards.iter_mut() {
                if let Some(obj) = g.as_object_mut() {
                    if obj.get("disabled").is_some_and(|v| !v.is_null()) {
                        obj.remove("disabled");
                        cleared_in_set += 1;
                    }
                }
            }
            if cleared_in_set > 0 {
                healed_total += cleared_in_set;
                affected_set_total += set_total;
            }
        }
    }

    if healed_total == 0 {
        return None;
    }
    let out = serde_json::to_string_pretty(&root).ok()?;
    Some((out, healed_total, affected_set_total))
}

fn arti_guards_candidate_paths(app: &AppHandle, portable: bool) -> Vec<std::path::PathBuf> {
    #[cfg(target_os = "android")]
    let base_opt = {
        use tauri::Manager;
        let _ = portable;
        app.path().app_data_dir().ok().map(|d| d.join("arti-state"))
    };
    #[cfg(not(target_os = "android"))]
    let base_opt = {
        let _ = app;
        if portable {
            crate::paths::arti_state_dir()
        } else {
            directories::ProjectDirs::from("org", "torproject", "Arti")
                .map(|p| p.data_local_dir().to_path_buf())
        }
    };
    match base_opt {
        Some(base) => vec![
            base.join("state").join("guards.json"),
            base.join("guards.json"),
        ],
        None => Vec::new(),
    }
}

fn write_healed_guards_atomic(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing non-regular guards.json",
        ));
    }
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing guards.json parent")
    })?;
    let tmp = parent.join(format!("guards.json.heal-{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(content.as_bytes())?;
    f.sync_all()?;
    drop(f);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn maybe_heal_arti_guards(app: &AppHandle, portable: bool) {
    for path in arti_guards_candidate_paths(app, portable) {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some((patched, healed, total)) = heal_exhausted_guards_json(&raw) else {
            continue;
        };
        match write_healed_guards_atomic(&path, &patched) {
            Ok(()) => {
                crate::emit_log(
                    app,
                    "Tor",
                    "info",
                    &format!(
                        "🧅 Recovered {healed}/{total} disabled Tor guards after transient network disruption"
                    ),
                );
            }
            Err(e) => {
                log::warn!("[tor] failed to write healed guards.json: {e}");
            }
        }
    }
}

fn is_permission_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("mistrust")
        || lower.contains("fs_mistrust")
        || lower.contains("fspermissions")
        || lower.contains("permission")
        || lower.contains("bad owner")
        || lower.contains("group-writable")
        || lower.contains("world-writable")
        || lower.contains("world writable")
        || lower.contains("group writable")
        || lower.contains("insecure")
        || lower.contains("not private")
        || lower.contains("read-only file system")
        || lower.contains("readonlyfilesystem")
}

/// Classify an Arti config/client/bootstrap error by walking its ENTIRE `source()`
/// chain (checking `std::io::ErrorKind::PermissionDenied` / `ReadOnlyFilesystem`
/// as well as Display + Debug text at every link). In Portable Mode, permission
/// and `fs-mistrust` failures are permanent and surface an actionable diagnostic.
pub(crate) fn classify_tor_error_chain(
    err: &(dyn std::error::Error + 'static),
    prefix: &str,
    portable: bool,
) -> (bool, String) {
    let mut chain_parts = Vec::new();
    let mut is_perm = false;
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        let disp = e.to_string();
        if chain_parts.last().map(String::as_str) != Some(disp.as_str()) {
            chain_parts.push(disp.clone());
        }
        if portable && !is_perm {
            if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
                if matches!(
                    io_err.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) {
                    is_perm = true;
                }
            }
            if !is_perm && (is_permission_text(&disp) || is_permission_text(&format!("{e:?}"))) {
                is_perm = true;
            }
        }
        cur = e.source();
    }
    let summary = format!("{prefix}: {}", chain_parts.join(": "));
    if portable && is_perm {
        (
            true,
            format!(
                "Portable Tor directory failed permission checks (Arti requires a private POSIX filesystem like LUKS2/ext4, not FAT32/exFAT): {summary}"
            ),
        )
    } else {
        (false, summary)
    }
}

#[cfg(test)]
mod tor_portable_tests {
    use super::classify_tor_error_chain;
    use std::fmt;

    #[derive(Debug)]
    struct WrappedArtiErr {
        msg: &'static str,
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    }

    impl fmt::Display for WrappedArtiErr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.msg)
        }
    }

    impl std::error::Error for WrappedArtiErr {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.source
                .as_deref()
                .map(|e| e as &(dyn std::error::Error + 'static))
        }
    }

    #[test]
    fn portable_nested_permission_and_mistrust_errors_are_classified_permanent() {
        // Generic outer message wrapping a nested `io::ErrorKind::PermissionDenied`.
        let nested_io = WrappedArtiErr {
            msg: "persistent state storage failed",
            source: Some(Box::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "EACCES",
            ))),
        };
        let (perm, msg) = classify_tor_error_chain(&nested_io, "bootstrap error", true);
        assert!(perm, "nested PermissionDenied must be classified permanent");
        assert!(msg.contains("LUKS2/ext4"));
        assert!(msg.contains("EACCES"));

        // Mistrust error at outer level.
        let mistrust = WrappedArtiErr {
            msg: "fs-mistrust: directory is world-writable",
            source: None,
        };
        let (perm2, msg2) = classify_tor_error_chain(&mistrust, "client init failed", true);
        assert!(perm2);
        assert!(msg2.contains("FAT32/exFAT"));

        // Transient network error remains retryable.
        let net = WrappedArtiErr {
            msg: "circuit timed out",
            source: Some(Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "reset by peer",
            ))),
        };
        let (perm_net, msg_net) = classify_tor_error_chain(&net, "bootstrap error", true);
        assert!(!perm_net);
        assert!(msg_net.contains("circuit timed out"));

        // Standard mode leaves classification non-permanent.
        let (perm_std, _) = classify_tor_error_chain(&nested_io, "bootstrap error", false);
        assert!(!perm_std);
    }

    /// Exercise `classify_tor_error_chain` against a REAL `arti_client::Error` produced
    /// by `TorClient::create_unbootstrapped()` when `state_dir` is world-writable (`0o777`).
    #[cfg(all(unix, not(target_os = "android")))]
    #[tokio::test]
    async fn real_arti_fs_mistrust_error_is_classified_permanent() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "ripley-arti-mistrust-test-{}",
            rand::random::<u64>()
        ));
        let state_dir = base.join("arti-state");
        let cache_dir = base.join("arti-cache");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o777)).unwrap();

        let cfg = arti_client::config::TorClientConfigBuilder::from_directories(
            &state_dir, &cache_dir,
        )
        .build()
        .unwrap();
        let rt = tor_rtcompat::PreferredRuntime::current().unwrap();
        let res = arti_client::TorClient::with_runtime(rt)
            .config(cfg)
            .create_unbootstrapped();

        let _ = std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&base);

        // Unless ARTI_FS_DISABLE_PERMISSION_CHECKS is set in the test host env, Arti MUST
        // reject the 0o777 state_dir and our classifier MUST mark it permanent!
        if std::env::var_os("ARTI_FS_DISABLE_PERMISSION_CHECKS").is_none() {
            let err = res.err().expect("Arti must reject world-writable state_dir");
            let (perm, msg) = classify_tor_error_chain(&err, "client init failed", true);
            assert!(perm, "real Arti fs-mistrust error must be classified permanent; got: {msg}");
            assert!(msg.contains("LUKS2/ext4"));
        }
    }

    #[test]
    fn heals_mass_disabled_arti_guards_while_preserving_pinned_identities() {
        let mut guards = Vec::new();
        for i in 0..60 {
            guards.push(serde_json::json!({
                "id": {
                    "ed25519": format!("ed-key-{i}"),
                    "rsa": format!("{i:040x}"),
                },
                "orports": [format!("192.0.2.{}:443", (i % 200) + 1)],
                "added_at": "2026-03-13T14:33:10Z",
                "disabled": {
                    "type": "TooManyIndeterminateFailures",
                    "failure_ratio": 1.0,
                    "threshold_ratio": 0.7,
                },
                "confirmed_at": "2026-06-06T05:21:50Z",
                "unlisted_since": if i < 17 { serde_json::json!("2026-10-01T00:00:00Z") } else { serde_json::Value::Null },
            }));
        }
        let doc = serde_json::json!({
            "default": {
                "guards": guards,
                "confirmed": [{"ed25519": "ed-key-0", "rsa": format!("{:040x}", 0)}],
            },
            "restricted": {
                "guards": [],
                "confirmed": [],
            }
        });
        let raw = serde_json::to_string(&doc).unwrap();
        let (healed_json, healed, total) =
            super::heal_exhausted_guards_json(&raw).expect("60/60 disabled guards must heal");
        assert_eq!(healed, 60);
        assert_eq!(total, 60);

        let parsed: serde_json::Value = serde_json::from_str(&healed_json).unwrap();
        let after = parsed["default"]["guards"].as_array().unwrap();
        assert_eq!(after.len(), 60);
        assert!(after.iter().all(|g| g.get("disabled").is_none()));
        assert_eq!(after[0]["id"]["ed25519"], "ed-key-0");
        assert_eq!(parsed["default"]["confirmed"].as_array().unwrap().len(), 1);
        // Re-running on already healed JSON is a no-op.
        assert!(super::heal_exhausted_guards_json(&healed_json).is_none());
    }

    #[test]
    fn leaves_healthy_guard_sample_untouched() {
        let mut guards = Vec::new();
        for i in 0..20 {
            guards.push(serde_json::json!({
                "id": { "ed25519": format!("ed-{i}") },
                "orports": ["198.51.100.1:443"],
                "disabled": if i < 2 {
                    serde_json::json!({"type": "TooManyIndeterminateFailures"})
                } else {
                    serde_json::Value::Null
                },
                "unlisted_since": serde_json::Value::Null,
            }));
        }
        let doc = serde_json::json!({ "default": { "guards": guards, "confirmed": [] } });
        let raw = serde_json::to_string(&doc).unwrap();
        assert!(
            super::heal_exhausted_guards_json(&raw).is_none(),
            "2/20 disabled guards with 18 usable must NOT be modified"
        );
    }
}
