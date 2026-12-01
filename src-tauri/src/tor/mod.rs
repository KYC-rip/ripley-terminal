use std::sync::Arc;
use tokio::sync::RwLock;

use arti_client::{TorClient, TorClientConfig};
use tauri::AppHandle;
use tor_rtcompat::PreferredRuntime;

mod socks;
pub use socks::socks_port;
mod transport;
pub use transport::{
    reset_socks_batch_stats, take_socks_batch_summary, ArtiTransport, SocksTransport,
};
// tor_get/socks_get route HTTPS GETs (nodes.json, price) over Tor / an external
// SOCKS proxy with TLS; tor_http is the shared hyper-over-arti helper.
#[allow(unused_imports)]
pub use transport::{
    parse_url, socks_get, socks_get_capped, socks_get_with_headers, tor_get, tor_get_capped,
    tor_get_with_headers, tor_http, tor_request_with_headers,
};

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
}

struct TorInner {
    status: TorStatus,
    client: Option<TorClient<PreferredRuntime>>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub enum TorStatus {
    Disconnected,
    Bootstrapping { percent: u8 },
    Connected,
    Error { message: String },
}

impl TorState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(TorInner {
                status: TorStatus::Disconnected,
                client: None,
            })),
        }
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
                while let Some(status) = events.next().await {
                    let percent = (status.as_frac() * 100.0).round() as u8;
                    {
                        let mut g = inner.write().await;
                        if matches!(g.status, TorStatus::Bootstrapping { .. }) {
                            g.status = TorStatus::Bootstrapping { percent };
                        }
                    }
                    emit_tor_status(&app_clone, "bootstrapping", Some(percent), None);
                    if status.ready_for_traffic() {
                        break;
                    }
                }
            });

            let result = tokio::time::timeout(BOOTSTRAP_TIMEOUT, client.bootstrap()).await;
            progress.abort();

            match result {
                Ok(Ok(())) => {
                    let mut inner = self.inner.write().await;
                    inner.client = Some(client);
                    inner.status = TorStatus::Connected;
                    drop(inner);
                    // Bring up the loopback SOCKS proxy (once) so the native ROS
                    // browser can route over these same Tor circuits when the user
                    // picks "tor" routing. Best-effort — never blocks connect().
                    if let Err(e) = socks::ensure(self.inner.clone()).await {
                        log::warn!("[tor-socks] proxy start failed: {e}");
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

        let msg = if let Some(perm) = permanent_err {
            perm
        } else {
            format!("Tor bootstrap failed after {MAX_ATTEMPTS} attempts: {last_err}")
        };
        {
            let mut inner = self.inner.write().await;
            inner.status = TorStatus::Error {
                message: msg.clone(),
            };
        }
        emit_tor_status(app, "error", None, Some(&msg));
        log::error!("{msg}");
        Err(msg)
    }

    /// Get the arti TorClient for making connections.
    /// Used by the daemon RPC transport to route requests through Tor.
    pub async fn get_client(&self) -> Option<TorClient<PreferredRuntime>> {
        self.inner.read().await.client.clone()
    }

    pub async fn disconnect(&self) {
        let mut inner = self.inner.write().await;
        inner.client = None;
        inner.status = TorStatus::Disconnected;
        log::info!("Tor disconnected");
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
}
