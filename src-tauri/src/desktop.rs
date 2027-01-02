// Release-mode layout computation of the deeply-nested async commands (e.g.
// prepare_transfer's tx_deadline(async { match { …await? } }) watchdog) exceeds the
// default query depth of 128. Raise it so `cargo tauri build` (release) compiles —
// dev builds compute shallower layouts and didn't surface this.

mod agent;
mod android_chain;
mod boot;
mod commands;
#[cfg(target_os = "macos")]
mod dns_filter;
pub mod migration;
pub mod nostr_signer;
pub mod paths;
mod tor;
mod updater;
#[cfg(target_os = "macos")]
pub mod vpn_macos;
mod wallet;

use tauri::{AppHandle, Emitter, Manager};

/// Where remote RipleyOS lives in the beta phase. Session B (signed-OTA) replaces
/// this with the verified local `ros://local/index.html` bundle — this constant is
/// the single line that changes.
const ROS_REMOTE_URL: &str = "https://app.ros.rip";

/// Dev-build default for `ui_mode=ros`: the local ripley-os dev server (vite,
/// pinned :5174 — the classic renderer's dev server is pinned :5173/devUrl).
/// `ROS_URL` still overrides both defaults.
const ROS_DEV_URL: &str = "http://localhost:5174";

static RENDERER_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static BOOT_LOGS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::VecDeque<(String, String, String)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::VecDeque::with_capacity(64)));

fn is_console_log_source(source: &str) -> bool {
    !matches!(
        source,
        "SYNC_DATA"
            | "TOR_STATUS"
            | "BALANCE_DATA"
            | "WALLET_STATE"
            | "PROXY_STATUS"
            | "SHORTCUT"
            | "DEEP_LINK"
            | "SHARE_INBOX"
    ) && !source.starts_with("BROWSER_")
        && !source.starts_with("XAPP_")
}

/// Emit a log event to the frontend console (same format as Electron's core-log).
pub fn emit_log(app: &AppHandle, source: &str, level: &str, message: &str) {
    // Mirror app-console logs to stdout so they're visible when running headless /
    // via the dev server (the emit below only reaches the frontend window). Skip
    // the high-frequency SYNC_DATA/TOR_STATUS machine channels to avoid spam.
    if source != "SYNC_DATA" && source != "TOR_STATUS" && source != "BALANCE_DATA" {
        println!("[{}/{}] {}", source, level, message);
    }
    if !RENDERER_READY.load(std::sync::atomic::Ordering::Acquire) && is_console_log_source(source) {
        if let Ok(mut q) = BOOT_LOGS.lock() {
            if q.len() >= 64 {
                q.pop_front();
            }
            q.push_back((source.to_string(), level.to_string(), message.to_string()));
        }
    }
    let _ = app.emit(
        "core-log",
        serde_json::json!({
            "source": source,
            "level": level,
            "message": message,
        }),
    );
}

/// Replay early startup logs (such as warm-cached Tor bootstrap) once RipleyOS's
/// `core-log` listener has attached (`android_renderer_ready`).
pub(crate) fn flush_boot_logs(app: &AppHandle) {
    RENDERER_READY.store(true, std::sync::atomic::Ordering::Release);
    let drained: Vec<(String, String, String)> = BOOT_LOGS
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default();
    for (source, level, message) in drained {
        let _ = app.emit(
            "core-log",
            serde_json::json!({
                "source": source,
                "level": level,
                "message": message,
            }),
        );
    }
}

/// Push a balance update to the frontend (piconero). Piggybacked on core-log with
/// source "BALANCE_DATA" (same workaround as sync status), message "total|unlocked".
/// The renderer maps this to a BALANCE_CHANGED event.
pub fn emit_balance(app: &AppHandle, total: u64, unlocked: u64) {
    let _ = app.emit(
        "core-log",
        serde_json::json!({
            "source": "BALANCE_DATA",
            "level": "info",
            "message": format!("{}|{}", total, unlocked),
        }),
    );
}

/// Emit sync status through the core-log channel (workaround for custom events
/// not reaching JS listeners from background tokio tasks in Tauri v2).
pub fn emit_sync_status(
    app: &AppHandle,
    status: &str,
    height: u64,
    daemon_height: u64,
    percent: f64,
    node_label: &str,
    scan_start: u64,
) {
    // Fields: status|height|daemon_height|percent|node|scan_start. scan_start is the
    // height this sync began from (restore baseline) so the UI can show progress
    // RELATIVE to the restore range, not to the whole chain.
    let _ = app.emit("core-log", serde_json::json!({
        "source": "SYNC_DATA",
        "level": "info",
        "message": format!("{}|{}|{}|{:.1}|{}|{}", status, height, daemon_height, percent, node_label, scan_start),
    }));
}

/// Serve bundled desktop Linux runtime images (`unkernel.wasm`, `alpine.erofs`,
/// `toolbox.erofs.00`..`05`) directly from `resource_dir()/linux/` on demand so
/// `RosBundle` never holds 35 MiB of VM images in startup RAM, while Desktop boots
/// Alpine & Privacy Toolbox offline in <300ms (still SHA-256 & Ed25519 verified in JS).
fn resolve_bundled_linux_asset(
    app: &AppHandle,
    uri: &str,
) -> Option<updater::protocol::RosResponse> {
    let clean = uri.split(['?', '#']).next().unwrap_or("");
    let rel = clean
        .strip_prefix("ros://localhost/")
        .or_else(|| clean.strip_prefix("ros://local/"))
        .or_else(|| clean.strip_prefix("http://ros.localhost/"))
        .or_else(|| clean.strip_prefix("https://ros.localhost/"))?;
    let leaf = rel.trim_start_matches('/').strip_prefix("linux/")?;
    if leaf.is_empty()
        || leaf.starts_with('.')
        || leaf.contains('/')
        || leaf.contains('\\')
        || leaf.contains("..")
        || !leaf
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return None;
    }
    let is_wasm = leaf.ends_with(".wasm");
    let is_erofs = leaf.ends_with(".erofs")
        || leaf
            .rsplit_once(".erofs.")
            .is_some_and(|(_, ext)| !ext.is_empty() && ext.chars().all(|c| c.is_ascii_digit()));
    if !is_wasm && !is_erofs {
        return None;
    }
    let path = app.path().resource_dir().ok()?.join("linux").join(leaf);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() > 32 * 1024 * 1024
    {
        return None;
    }
    let body = std::fs::read(&path).ok()?;
    Some(updater::protocol::RosResponse {
        status: 200,
        content_type: if is_wasm {
            "application/wasm"
        } else {
            "application/octet-stream"
        },
        body: bytes::Bytes::from(body),
    })
}

pub(crate) fn is_app_foreground() -> bool {
    true
}

/// Work around WebKitGTK instability on Wayland sessions.
///
///  * `WEBKIT_DISABLE_DMABUF_RENDERER=1` — avoids the fragile dmabuf FD-passing
///    path between WebKitGTK and Wayland compositors (KWin / Mesa / NVIDIA).
///  * `WEBKIT_DISABLE_COMPOSITING_MODE=1` — self-healing fallback enabled ONLY
///    when a prior WebProcess/wallet-session failure marker exists on disk, so
///    healthy hosts keep GPU compositing while crashing hosts drop into safe
///    software compositing automatically on next launch.
///  * `GDK_BACKEND=x11` — stays NVIDIA+Wayland+XWayland-gated to avoid the
///    NVIDIA Wayland EGL startup segfault without degrading non-NVIDIA Wayland.
///
/// The WebKit bubblewrap sandbox is NEVER disabled. Every explicit user env var
/// choice is left intact.
#[cfg(target_os = "linux")]
fn configure_linux_webview_environment() {
    let wayland_session = std::env::var("XDG_SESSION_TYPE")
        .map(|session| session.eq_ignore_ascii_case("wayland"))
        .unwrap_or(false)
        || std::env::var_os("WAYLAND_DISPLAY").is_some();

    if !wayland_session {
        return;
    }

    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }

    // Self-healing software compositing fallback: only engage if a prior
    // session failure marker is present on disk and the user didn't override.
    if std::env::var_os("WEBKIT_DISABLE_COMPOSITING_MODE").is_none() {
        if let Some(dir) = paths::early_data_dir() {
            if wallet::session_guard::load_failure(&dir).is_some() {
                std::env::set_var("WEBKIT_DISABLE_COMPOSITING_MODE", "1");
                eprintln!("[linux] Prior session failure marker detected; enabling WEBKIT_DISABLE_COMPOSITING_MODE=1 fallback");
            }
        }
    }

    let nvidia_loaded = std::path::Path::new("/proc/driver/nvidia/version").exists()
        || std::path::Path::new("/sys/module/nvidia").exists();
    if !nvidia_loaded {
        return;
    }

    // `DISPLAY` is provided by XWayland on normal KDE/GNOME Wayland sessions.
    // Do not force X11 without it: a Wayland-only environment should retain its
    // user-selected backend rather than fail with an opaque display error.
    let xwayland_available = std::env::var_os("DISPLAY")
        .map(|display| !display.is_empty())
        .unwrap_or(false);
    if std::env::var_os("GDK_BACKEND").is_none() && xwayland_available {
        std::env::set_var("GDK_BACKEND", "x11");
        eprintln!("[linux] NVIDIA + Wayland detected; using XWayland for WebKitGTK stability");
    } else if !xwayland_available {
        eprintln!("[linux] NVIDIA + Wayland detected but no XWayland display is available; keeping the configured GDK backend");
    }
}

/// Timestamp (unix seconds) of the last WebProcess-death recovery, preventing
/// duplicate failure markers from rapid back-to-back signals. 0 = never recovered.
#[cfg(target_os = "linux")]
static WEBPROCESS_LAST_RECOVERY_SECS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Number of automatic reloads performed for dead WebKitWebProcesses in this
/// process lifetime, capped to prevent infinite reload loops on persistent crashes.
#[cfg(target_os = "linux")]
static WEBPROCESS_AUTO_RELOADS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

#[cfg(target_os = "linux")]
const MAX_WEBPROCESS_AUTO_RELOADS: u32 = 2;

/// Claim the recovery slot for a WebProcess termination (15 s dedup window).
#[cfg(target_os = "linux")]
fn claim_webprocess_recovery() -> bool {
    use std::sync::atomic::Ordering;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    loop {
        let prev = WEBPROCESS_LAST_RECOVERY_SECS.load(Ordering::Acquire);
        if now.saturating_sub(prev) < 15 {
            return false;
        }
        if WEBPROCESS_LAST_RECOVERY_SECS
            .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
    }
}

/// Watch the main webview's WebKitWebProcess for unexpected termination.
///
/// Uses webkit2gtk's safe typed `web-process-terminated` signal (handles
/// SIGABRT/SIGSEGV crashes, SIGKILL, and OOM kills). On termination we
/// synchronously persist the wallet-session failure marker BEFORE reloading so
/// the reloaded UI immediately observes it and skips auto-replaying the wallet
/// flow, capped at [`MAX_WEBPROCESS_AUTO_RELOADS`] reloads per process lifetime.
#[cfg(target_os = "linux")]
fn install_webview_crash_watch(app: &tauri::App) {
    use std::sync::atomic::Ordering;
    use tauri::Manager;
    use webkit2gtk::{WebProcessTerminationReason, WebViewExt};

    let Some(webview) = MAIN_WINDOW_LABELS
        .iter()
        .find_map(|label| app.get_webview(label))
    else {
        log::warn!("[webview] no main webview yet — crash watch NOT installed (call after window build)");
        return;
    };

    let app_handle: AppHandle = app.handle().clone();
    if let Err(e) = webview.with_webview(move |platform_webview| {
        let wv = platform_webview.inner();
        wv.connect_web_process_terminated(move |web_view, reason| {
            if reason == WebProcessTerminationReason::TerminatedByApi {
                return;
            }
            if !claim_webprocess_recovery() {
                return;
            }
            let reason_text = match reason {
                WebProcessTerminationReason::Crashed => "WebKitWebProcess crashed",
                WebProcessTerminationReason::ExceededMemoryLimit => {
                    "WebKitWebProcess exceeded memory limit (OOM)"
                }
                _ => "WebKitWebProcess terminated unexpectedly",
            };
            log::error!("[webview] {reason_text} — recording failure marker");

            // Persist synchronously BEFORE reloading so the reloaded renderer
            // immediately reads the marker via `get_wallet_session_failure`.
            if let Ok(dir) = crate::paths::data_dir(&app_handle) {
                let state = crate::wallet::session_guard::record_failure(&dir, reason_text);
                crate::emit_log(
                    &app_handle,
                    "Wallet",
                    "error",
                    &format!(
                        "💥 The web content process terminated ({reason_text}). Consecutive failures: {}. Reloading interface — use recovery if the wallet does not resume.",
                        state.consecutive_failures
                    ),
                );
            }

            let prior_reloads = WEBPROCESS_AUTO_RELOADS.fetch_add(1, Ordering::AcqRel);
            if prior_reloads < MAX_WEBPROCESS_AUTO_RELOADS {
                web_view.reload();
            } else {
                log::error!(
                    "[webview] auto-reload cap ({MAX_WEBPROCESS_AUTO_RELOADS}) reached; leaving recovery to next launch"
                );
            }
        });
        log::info!("[webview] WebProcess termination watch installed on main window");
    }) {
        log::warn!("[webview] failed to attach WebProcess termination watch: {e}");
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Initialize Portable Mode BEFORE spawning any threads, configuring Linux
    // WebView env, or building Tauri so env mutations are single-threaded and
    // host app dirs are captured before any XDG overrides take effect.
    paths::init_portable_mode();

    #[cfg(target_os = "linux")]
    configure_linux_webview_environment();

    // Install a process-wide rustls crypto provider (ring) BEFORE any TLS is
    // used. Adding tokio-rustls (for TLS-over-Tor) left rustls without an
    // unambiguous default provider, which made the clearnet transport
    // (simple-request) panic on every connection — surfacing as "all nodes
    // failed" even for nodes that are perfectly reachable.
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();

    let builder = tauri::Builder::default();
    #[cfg(target_os = "macos")]
    let builder = builder.menu(build_macos_menu);
    let builder = builder.on_menu_event(handle_app_menu_event);
    let app = builder
        // macOS: closing the main window via its titlebar traffic-light button HIDES it
        // and the app stays in the Dock, so reopening (Dock click or Window → Show Ripley Terminal)
        // gives back RipleyOS intact even when child webviews (`ros-embed`, `xapp`) are attached.
        // Cmd+W is routed to RipleyOS ("ros-close-active") so it closes the active in-OS window
        // instead of hiding the native host window. Cmd+Q / Quit still exit.
        .on_window_event(|window, event| {
            #[cfg(target_os = "macos")]
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if is_main_window(window.label()) {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (window, event);
        })
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        // Local OS notifications (no push): the ROS renderer calls
        // plugin:notification|notify for background notices. Capability-gated to
        // the ROS webviews (ros_remote / ros_local) only.
        .plugin(tauri_plugin_notification::init())
        // The ros:// protocol: the sole content source for the OTA (ros_source=ota) ROS
        // window. Serves the in-memory, on-device-verified bundle loaded off-thread into
        // `BundleSlot`. We attach the app CSP to HTML responses ourselves so the bundle is
        // always sandboxed (script-src 'self', object-src 'none', …) regardless of whether
        // Tauri injects its config CSP into a manually-registered scheme.
        .register_uri_scheme_protocol("ros", |ctx, request| {
            let uri = request.uri().to_string();
            let mut resp = match ctx
                .app_handle()
                .try_state::<std::sync::Arc<updater::BundleSlot>>()
                .and_then(|slot| slot.get_timeout(std::time::Duration::from_secs(30)))
            {
                Some(bundle) => bundle.resolve(&uri),
                None => updater::protocol::RosResponse {
                    status: 503,
                    content_type: "text/plain",
                    body: bytes::Bytes::from_static(b"ROS bundle not loaded"),
                },
            };
            if resp.status == 404 {
                if let Some(linux_resp) = resolve_bundled_linux_asset(ctx.app_handle(), &uri) {
                    resp = linux_resp;
                }
            }
            let mut builder = tauri::http::Response::builder()
                .status(resp.status)
                .header(tauri::http::header::CONTENT_TYPE, resp.content_type);
            if resp.content_type == "text/html" {
                builder = builder
                    .header("Content-Security-Policy", updater::protocol::csp_for_uri(&uri));
            }
            builder
                .body(std::borrow::Cow::<'static, [u8]>::Owned(resp.body.to_vec()))
                .unwrap_or_else(|_| {
                    tauri::http::Response::new(std::borrow::Cow::Borrowed(&b""[..]))
                })
        })
        .setup(|app| {
            // Portable Mode fail-closed initialization MUST run FIRST — before
            // WalletState, agent::gateway::load_config, NativeLocalAiState, or
            // any background task can read/write disk or touch Tauri scopes.
            if paths::is_portable() {
                wallet::device_key::init_file_key_strict(app.handle())?;
                paths::apply_portable_scopes(app)?;
            }

            // OS-level deep links (ripley:// for "Sign in with Ripley", plus monero:/
            // xmr402: opened outside the app). The plugin captures the URI; we forward
            // each one to the frontend as a DEEP_LINK core-log line, which native.ts
            // routes to the right wallet flow (osHandleSiwr / osHandleXmr402 / send).
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                let dl_app = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    for url in event.urls() {
                        crate::emit_log(&dl_app, "DEEP_LINK", "info", url.as_str());
                    }
                });
                // Cold start: a URL that LAUNCHED the app is available via get_current()
                // (the on_open_url listener above only fires for links received while
                // running). Emit it on a delay — at setup() the webview isn't up yet, so
                // its DEEP_LINK listener would miss an immediate emit. A short wait lets
                // the frontend mount first (mirrors the Tor bootstrap spawn below).
                if let Ok(Some(urls)) = app.deep_link().get_current() {
                    let boot = app.handle().clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                        for url in urls {
                            crate::emit_log(&boot, "DEEP_LINK", "info", url.as_str());
                        }
                    });
                }
            }

            // Initialize wallet state manager
            let wallet_state = wallet::WalletState::new(app.handle().clone())?;
            app.manage(wallet_state);

            // Initialize Tor client
            let tor_state = tor::TorState::new();
            app.manage(tor_state);
            app.manage(commands::linux_net::LinuxNetState::new());

            // Background sync pool ("Sync all wallets")
            app.manage(wallet::SyncPool::new());

            // Agent gateway (loopback HTTP server for autonomous agents). Loaded from
            // config; auto-started only if the user previously enabled it. Spending is
            // gated by an armed transfer grant, so a cold/locked wallet is read-only.
            let agent_cfg = agent::gateway::load_config(&app.handle());
            let agent_enabled = agent_cfg.enabled;
            app.manage(agent::AgentGatewayState::new(agent_cfg));
            if agent_enabled {
                let h = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let _ = agent::gateway::start(h).await;
                });
            }

            // Native Local AI owns one process-wide llama.cpp backend and keeps the
            // selected GGUF model resident between turns. The ROS capability exposes
            // only fixed model ids and lifecycle commands—never paths or executables.
            app.manage(commands::local_ai::NativeLocalAiState::new()?);

            // Bootstrap Tor at startup — but ONLY if the user's routing mode is Tor.
            // The wallet scanner connects Tor lazily on first use; a hosted RipleyOS
            // renderer never runs the scanner, so without this its native fetches
            // (window.__rosNative → ros_native_fetch) sit at "Tor not connected".
            // Respects the user's choice (clearnet/custom → we don't force Tor);
            // arti's bootstrap is idempotent, so it won't fight the lazy path.
            let tor_boot = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                // In `custom` SOCKS mode (e.g. Qubes/Whonix), Tor runs OUTSIDE the app and
                // direct outbound TCP to Tor guards is blocked by design (no Tor-over-Tor).
                // Never bootstrap embedded arti in `custom` mode — all .onion and clearnet
                // traffic routes through the configured SOCKS5h proxy instead.
                if crate::wallet::scanner::read_routing_mode(&tor_boot) == "custom" {
                    log::info!("[tor] custom SOCKS routing active — skipping embedded arti bootstrap");
                    return;
                }
                // Otherwise (tor/clearnet), bootstrap embedded arti so .onion domains
                // (first-party api.kyc.rip and explicit onions) work without leaking DNS.
                let _ = crate::wallet::scanner::ensure_tor(&tor_boot).await;
            });

            // The main window is built HERE, not declared in tauri.conf.json, so its
            // URL follows the persisted `ui_mode`: "classic" → the bundled legacy
            // renderer (full `default` capability — local-context only), "ros" →
            // remote RipleyOS, which the URL-scoped `ros_remote` capability limits
            // to the wallet invoke surface (no fs/shell/dialog/core:default).
            // Built AFTER every manage() above so an early IPC call finds its state.
            let ui_mode = commands::config::seed_first_launch_ui_mode(app.handle())
                .unwrap_or_else(|| commands::config::upgrade_legacy_classic_ui_mode(app.handle()));
            let boot_app = commands::config::read_boot_app(app.handle());
            // Within ros mode, `ros_source` selects WHERE the UI comes from: "ota" =
            // on-device verified ros://local bundle + signed OTA updates (default, same
            // as Android — zero CDN trust / zero clearnet leak at launch), "beta" =
            // opt-in remote app.ros.rip (falls back to local bundle when offline).
            let ros_source = commands::config::read_ros_source(app.handle());
            // ROS_URL is a DEV-ONLY override. In release it is IGNORED (with a loud
            // warning if set): a shipped wallet must never be pointed at an
            // attacker-chosen origin via an env var — that origin would inherit the
            // ros_remote wallet-command surface. Release ROS mode is always the pinned
            // app.ros.rip (Session B: the local ros:// bundle).
            let ros_override = std::env::var("ROS_URL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            #[cfg(not(debug_assertions))]
            let ros_override: Option<String> = {
                if let Some(u) = &ros_override {
                    println!("[UI/warn] ROS_URL={u} ignored in release build (dev-only override)");
                }
                None
            };
            let classic_url = || tauri::WebviewUrl::App("index.html".into());
            // The OTA (ros://) window uses a DISTINCT label so the broad local `default`
            // capability (windows:["main"]) cannot reach it — a ros:// page is local
            // context, so a shared "main" label would leak fs/shell to the untrusted
            // bundle (verified empirically). Only the actually-loaded ros:// window is
            // "ros"; any fallback to the classic renderer stays "main" (it needs default).
            let mut window_label: &str = "main";
            let boot_routing_mode = crate::wallet::scanner::read_routing_mode(app.handle());
            // Beta mode in a release build with no override: is app.ros.rip reachable right now? If not (offline
            // first run, or Tor/Custom routing where an unproxied clearnet probe must never leak), the verified
            // on-device bundle boots instead of a dead window (boot.rs).
            let remote_ok = !(ui_mode == "ros"
                && ros_source != "ota"
                && ros_override.is_none()
                && !cfg!(debug_assertions))
                || (boot_routing_mode == "clearnet" && boot::remote_reachable(ROS_REMOTE_URL));
            if ui_mode == "ros" && ros_source != "ota" && !remote_ok {
                println!("[UI/warn] {ROS_REMOTE_URL} unreachable at launch — booting the on-device RipleyOS bundle");
            }
            // Dev-only ROS_URL override (always None in release) bypasses the local bundle
            // so `tauri dev` with a live Vite server works without mutating config.json.
            let window_url = if ros_override.is_none() && boot::wants_bundle(&ui_mode, &ros_source, remote_ok) {
                // Stable path: load + SHA-256 verify + zstd-unpack the on-device bundle OFF
                // the main thread into a `BundleSlot` (mirroring Android) so `.setup()`
                // creates the window immediately instead of blocking the UI thread for the
                // full 22+ MB hash and 50+ MB decompression. The `ros://` protocol handler
                // waits bounded on the slot (and wakes immediately with 503 fail-closed if
                // integrity verification fails).
                let slot = std::sync::Arc::new(updater::BundleSlot::new());
                app.manage(slot.clone());
                let bundle_boot = app.handle().clone();
                std::thread::spawn(move || match updater::load_bundle_at_launch(&bundle_boot) {
                    Some(bundle) => slot.set(bundle),
                    None => {
                        println!("[ota/error] no loadable ROS bundle — failing ros:// closed");
                        slot.set_failed();
                    }
                });
                let local_boot_url = match boot_app.as_deref() {
                    Some(app_id) => format!("ros://local/{app_id}"),
                    None => "ros://local/index.html".to_string(),
                };
                match local_boot_url.parse::<tauri::Url>() {
                    Ok(u) => {
                        window_label = "ros";
                        tauri::WebviewUrl::CustomProtocol(u)
                    }
                    Err(e) => {
                        println!("[ota/error] bad ros:// url ({e}) — booting classic");
                        classic_url()
                    }
                }
            } else if ui_mode == "ros" {
                // Beta path: remote app.ros.rip in production; dev builds default to the
                // local ripley-os dev server (:5174). ROS_URL overrides either.
                let default_ros =
                    if cfg!(debug_assertions) { ROS_DEV_URL } else { ROS_REMOTE_URL };
                let raw_base = ros_override.clone().unwrap_or_else(|| default_ros.to_string());
                let raw = match boot_app.as_deref() {
                    Some(app_id) => format!("{}/{}", raw_base.trim_end_matches('/'), app_id),
                    None => raw_base.clone(),
                };
                match raw.parse::<tauri::Url>() {
                    Ok(u) => {
                        // Any non-production origin (the dev default, or a ROS_URL
                        // override) won't match the static ros_remote capability — so
                        // re-grant the SAME permission set for that origin at runtime
                        // (parse the shipped file and swap the URL, so the two surfaces
                        // can never drift).
                        if raw_base != ROS_REMOTE_URL {
                            println!("[UI/warn] loading RipleyOS from non-production origin {raw_base}");
                            let mut cap: serde_json::Value =
                                serde_json::from_str(include_str!("../capabilities/ros_remote.json"))
                                    .expect("ros_remote.json is valid JSON");
                            cap["identifier"] = serde_json::json!("ros-remote-override");
                            cap["remote"]["urls"] = serde_json::json!([raw_base]);
                            app.handle().add_capability(cap.to_string())?;
                        }
                        tauri::WebviewUrl::External(u)
                    }
                    Err(e) => {
                        // A broken URL must not brick the app — boot classic instead.
                        println!("[UI/error] invalid ROS url \"{raw}\" ({e}) — falling back to classic");
                        classic_url()
                    }
                }
            } else {
                classic_url()
            };
            let is_local_dev_external = matches!(
                &window_url,
                tauri::WebviewUrl::External(u)
                    if matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
            );
            #[allow(unused_mut)]
            let mut main_win = tauri::WebviewWindowBuilder::new(app, window_label, window_url)
                .title("Ripley Terminal")
                .inner_size(1200.0, 800.0)
                .min_inner_size(900.0, 600.0);
            #[cfg(not(target_os = "macos"))]
            if let Some(dir) = paths::webview_dir("main") {
                main_win = main_win.data_directory(dir);
            }
            // Route main_win external traffic (WebSockets, external media/fetches) through an
            // isolated loopback Tor SOCKS5 proxy or the user's custom proxy when startup config
            // selects "tor" or "custom". Custom protocols (`ros://local`, `ipc://`) are handled
            // in-process by WKURLSchemeHandler / WebKitGTK URI schemes / WebView2 WebResourceRequested
            // before network proxying, so shell loading and Tauri IPC remain unaffected.
            if !is_local_dev_external {
                let main_proxy = match boot_routing_mode.as_str() {
                    "tor" => match app
                        .state::<tor::TorState>()
                        .ensure_webview_proxy("main")
                    {
                        Ok(port) => format!("socks5://127.0.0.1:{port}").parse::<tauri::Url>().ok(),
                        Err(e) => {
                            log::warn!(
                                "[tor-socks] main_win proxy bind failed ({e}); failing closed"
                            );
                            "socks5://127.0.0.1:1".parse::<tauri::Url>().ok()
                        }
                    },
                    "custom" => {
                        let raw_px = crate::wallet::scanner::read_proxy_address(app.handle());
                        commands::system::normalize_webview_proxy_url(&raw_px)
                            .or_else(|| "socks5://127.0.0.1:1".parse::<tauri::Url>().ok())
                    }
                    _ => None,
                };
                if let Some(pu) = main_proxy {
                    main_win = main_win.proxy_url(pu);
                }
            }
            main_win.build()?;

            // Linux: watch the WebKitWebProcess for unexpected termination
            // (crash / OOM kill) AFTER the main window is built so the webview
            // exists. Persists a failure marker synchronously before reloading.
            #[cfg(target_os = "linux")]
            install_webview_crash_watch(app);

            if let Some(root) = paths::portable_root() {
                #[cfg(target_os = "macos")]
                let note = " (macOS note: main WKWebView cache/localStorage remains in macOS container; all auxiliary windows use ephemeral stores and all wallet/Tor/KV/AI/VPN-profile/OTA state is portable)";
                #[cfg(target_os = "windows")]
                let note = " (Windows note: host HKLM/HKCU WebView2 policies, if configured, override per-webview data directories per Microsoft WebView2 spec)";
                #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                let note = "";
                emit_log(
                    app.handle(),
                    "System",
                    "info",
                    &format!(
                        "📦 Portable Mode active ({}) — all wallet, Tor, AI, and app state stored in {}{}",
                        paths::portable_trigger().unwrap_or("portable"),
                        root.display(),
                        note
                    ),
                );
            }

            // Watch tier boot: use persisted view keys to start a view-only scan
            // before a wallet is unlocked. This needs the watch key from the OS
            // keychain. On first use, explain that request in our own words before
            // macOS presents its generic Keychain password dialog.
            let watch_boot = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};

                // Portable Mode never touches the host OS keychain and forces Watch Sync off.
                if paths::is_portable() {
                    return;
                }

                // File-backed cache key: no prompts, safe unconditionally.
                wallet::device_key::init_file_key(&watch_boot);
                if !crate::wallet::scanner::read_config_bool(&watch_boot, "watchSync") {
                    return;
                }

                // A recently-failed wallet session (crashed WebProcess or fatal
                // unlock/open failure) must not auto-trigger wallet work at boot;
                // after repeated failures retry at most once per 24 h.
                if let Ok(dir) = paths::data_dir(&watch_boot) {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    if !wallet::session_guard::boot_scan_allowed(&dir, now) {
                        emit_log(
                            &watch_boot,
                            "Wallet",
                            "info",
                            "👁 Watch sync skipped at startup — the previous wallet session failed; resolve it on the recovery screen first.",
                        );
                        return;
                    }
                }

                // Give the desktop shell time to become visible before placing any
                // permission UI in front of it. This is intentionally a short grace
                // period rather than a renderer readiness dependency: the boot sync
                // path must work for both the local and remote ROS UIs.
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;

                if !crate::wallet::scanner::read_config_bool(&watch_boot, "watchSyncKeychainExplained") {
                    let continue_sync = watch_boot
                        .dialog()
                        .message(
                            "Watch Sync can update your balances and transaction history before you unlock a wallet.\n\nTo start it, Ripley Terminal needs access to its encrypted watch-only key in your macOS Keychain. It never reads your wallet password, recovery phrase, or spend key.\n\nmacOS may ask for your login Keychain password next.",
                        )
                        .title("Start Watch Sync")
                        .buttons(MessageDialogButtons::OkCancelCustom(
                            "Continue".into(),
                            "Not now".into(),
                        ))
                        .blocking_show();
                    if !continue_sync {
                        emit_log(
                            &watch_boot,
                            "Wallet",
                            "info",
                            "👁 Watch sync was skipped at startup — it will be offered again next launch.",
                        );
                        return;
                    }
                }

                if !wallet::device_key::ensure_watch_key(&watch_boot).await {
                    emit_log(&watch_boot, "Wallet", "warn",
                        "👁 Watch sync is enabled but the system keychain refused the key — skipping boot sync (re-enable in Settings ▸ Node to retry).");
                    return;
                }
                // Record the explanation only after Keychain access succeeded. If
                // macOS denies it, show the context again on the next launch.
                let _ = commands::config::set_config_bool(
                    &watch_boot,
                    "watchSyncKeychainExplained",
                    true,
                )
                .await;

                let Ok(data_dir) = paths::data_dir(&watch_boot) else {
                    log::warn!("[watch-sync] app data dir unavailable — skipping boot scan");
                    return;
                };
                let ids = wallet::storage::list_watch_ids(&data_dir);
                if !ids.is_empty() {
                    emit_log(&watch_boot, "Sync", "info", &format!(
                        "👁 Watch sync: starting view-only scan for {} wallet(s) before unlock…", ids.len()));
                    let pool = watch_boot.state::<wallet::SyncPool>();
                    for id in ids {
                        if let Some(vp) = wallet::storage::load_watch(&data_dir, &id) {
                            pool.start(&watch_boot, id, vp, 0).await;
                        }
                    }
                }
            });

            // Signed-OTA: only in ota mode, check the update channel in the background and
            // STAGE any newer verified bundle for the NEXT launch (never hot-swap — decision
            // #2). Best-effort + fail-closed; mirrors the Tor-boot spawn (short delay so the
            // window is up first, and Tor has a moment to bootstrap for the routed fetch).
            if ros_source == "ota" {
                let ota_boot = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let r = updater::wait_for_network_then_check(&ota_boot).await;
                    if let Some(e) = &r.error {
                        emit_log(&ota_boot, "OTA", "warn", &format!("update check failed: {e}"));
                    } else if r.updated {
                        emit_log(&ota_boot, "OTA", "info",
                            &format!("staged RipleyOS v{} — applies next launch", r.version.unwrap_or_default()));
                    } else {
                        emit_log(&ota_boot, "OTA", "info", "RipleyOS is up to date");
                    }
                });
            }

            log::info!("Ripley Terminal v2 initialized (ui_mode={ui_mode})");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::system::android_renderer_ready,
            commands::system::clipboard_write_image,
            commands::system::app_version,
            commands::system::get_desktop_reduced_motion,
            commands::system::capture_window_png,
            // Wallet lifecycle
            commands::wallet::create_wallet,
            commands::wallet::open_wallet,
            commands::wallet::close_wallet,
            commands::wallet::get_mnemonic,
            commands::wallet::get_wallet_keys,
            commands::wallet::sign_message,
            // Account operations
            commands::wallet::get_accounts,
            commands::wallet::create_account,
            commands::wallet::rename_account,
            commands::wallet::get_balance,
            commands::wallet::get_height,
            // Address operations
            commands::wallet::get_subaddresses,
            commands::wallet::find_address_owner,
            commands::wallet::create_subaddress,
            commands::wallet::set_subaddress_label,
            commands::wallet::estimate_fees,
            // Transaction operations
            commands::wallet::prepare_transfer,
            commands::wallet::relay_transfer,
            commands::wallet::sweep_all,
            commands::wallet::sweep_single,
            commands::wallet::reselect_node,
            commands::wallet::get_transactions,
            commands::wallet::get_outputs,
            // Offline (sign-only) spending
            commands::wallet::export_watch_only,
            commands::wallet::import_watch_only,
            commands::wallet::import_view_only,
            commands::wallet::inspect_seed,
            commands::wallet::export_unsigned_transfer,
            commands::wallet::sign_offline_transfer,
            commands::wallet::import_signed_transfer,
            // Proof operations
            commands::wallet::get_tx_key,
            commands::wallet::get_tx_proof,
            commands::wallet::sign_message,
            commands::wallet::check_tx_key,
            commands::wallet::check_tx_proof,
            // Sync
            commands::wallet::get_sync_status,
            // Wallet-session failure marker
            commands::wallet::get_wallet_session_failure,
            commands::wallet::record_wallet_session_failure,
            commands::wallet::clear_wallet_session_failure,
            commands::wallet::refresh,
            commands::wallet::set_vigil_hot,
            commands::wallet::verify_password,
            commands::wallet::change_wallet_password,
            commands::wallet::rescan,
            // Config
            commands::config::get_config,
            commands::config::save_config,
            commands::config::save_config_only,
            commands::config::watch_sync_set,
            commands::config::save_config_and_reload,
            commands::config::get_app_info,
            commands::config::reveal_path,
            commands::config::get_ui_mode,
            commands::config::set_ui_mode,
            updater::check_ros_update,
            updater::ros_channel_status,
            // Client-side metadata stores + system
            commands::kvstore::save_ghost_trade,
            commands::kvstore::get_ghost_trades,
            commands::kvstore::save_xmr402_payment,
            commands::kvstore::get_xmr402_payment,
            commands::kvstore::get_all_xmr402_payments,
            commands::ros_kv::ros_kv_load,
            commands::ros_kv::ros_kv_set,
            commands::ros_kv::ros_kv_remove,
            commands::ros_kv::ros_kv_clear,
            commands::system::select_background_image,
            commands::system::check_for_updates,
            commands::system::proxied_get,
            commands::system::agent_web_read,
            commands::system::resolve_openalias,
            commands::system::ros_native_fetch,
            commands::system::ros_native_fetch_bytes,
            commands::wallpaper::wallpaper_save,
            commands::wallpaper::wallpaper_url,
            commands::wallpaper::wallpaper_clear,
            commands::system::open_native_browser,
            commands::system::open_external_url,
            commands::system::browser_embed_open,
            commands::system::browser_embed_bounds,
            commands::system::browser_embed_navigate,
            commands::system::browser_embed_zoom,
            commands::system::browser_embed_visible,
            commands::system::browser_embed_history,
            commands::system::browser_embed_stop,
            commands::system::browser_embed_find,
            commands::system::browser_embed_clear_data,
            commands::system::browser_embed_close,
            commands::system::browser_embed_deliver_xmr402,
            commands::system::browser_embed_ext_configure,
            commands::system::browser_embed_ext_send,
            commands::xapp::xapp_open,
            commands::xapp::xapp_bounds,
            commands::xapp::xapp_navigate,
            commands::xapp::xapp_visible,
            commands::xapp::xapp_zoom,
            commands::xapp::xapp_history,
            commands::xapp::xapp_close,
            commands::xapp::xapp_bridge,
            commands::xapp::xapp_bridge_reply,
            commands::xapp::xapp_push,
            // Identity
            commands::identity::get_identities,
            commands::identity::save_identities,
            commands::identity::detect_legacy_wallets,
            commands::identity::create_identity,
            commands::identity::delete_identity,
            commands::identity::switch_identity,
            commands::identity::get_active_identity,
            commands::identity::rename_identity,
            // Tor
            commands::tor::get_tor_status,
            commands::tor::tor_circuit,
            commands::tor::restart_tor,
            // Linux Subsystem isolated Tor NetBackend (Phase A2, ROS windows only)
            commands::linux_net::linux_net_session_open,
            commands::linux_net::linux_net_session_close,
            commands::linux_net::linux_net_connect,
            commands::linux_net::linux_net_write,
            commands::linux_net::linux_net_close,
            // VPN (unprivileged client of the root-owned broker)
            commands::vpn::vpn_status,
            commands::vpn::vpn_probe_endpoints,
            commands::vpn::vpn_probe_exit_ip,
            commands::vpn::vpn_connect,
            commands::vpn::vpn_disconnect,
            commands::vpn::vpn_set_killswitch,
            commands::vpn::vpn_recover,
            commands::vpn::vpn_set_dns_filter,
            commands::vpn::vpn_cache_endpoints,
            commands::vpn::vpn_emergency_restore,
            commands::vpn::vpn_open_window,
            commands::vpn::vpn_set_locale,
            commands::vpn::vpn_profiles_load,
            commands::vpn::vpn_profiles_save,
            commands::vpn::vpn_profiles_clear,
            // Vigil (limit-order persistence)
            commands::vigil::vigil_save_strike_key,
            commands::vigil::vigil_get_strike_key,
            commands::vigil::vigil_delete_strike_key,
            commands::vigil::vigil_archive_strike_key,
            commands::vigil::vigil_save_session,
            commands::vigil::vigil_get_session,
            commands::vigil::vigil_clear_session,
            commands::vigil::fetch_price_history,
            // Transfer grants (EJECT autonomous sells)
            commands::transfer_grant::arm_transfer_grant,
            commands::transfer_grant::relay_transfer_grant,
            commands::transfer_grant::revoke_transfer_grant,
            commands::transfer_grant::revoke_all_transfer_grants,
            commands::transfer_grant::transfer_grant_status,
            commands::agent_gateway::agent_gateway_status,
            commands::agent_gateway::agent_gateway_set_config,
            commands::agent_gateway::agent_gateway_rotate_key,
            // Native Local AI (fixed, pinned GGUF registry)
            commands::local_ai::local_ai_status,
            commands::local_ai::local_ai_download,
            commands::local_ai::local_ai_load,
            commands::local_ai::local_ai_complete,
            commands::local_ai::local_ai_remove,
            commands::local_ai::local_ai_clear_all,
            // Sovereign full-device migration (LAN QR + offline .ripley-migrate)
            commands::migration::migration_export_bundle,
            commands::migration::migration_inspect_bundle,
            commands::migration::migration_import_bundle,
            commands::migration::migration_lan_start,
            commands::migration::migration_lan_stop,
            commands::migration::migration_lan_fetch,
            commands::migration::migration_lan_apply,
            commands::duress::duress_wipe_all,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");
    app.run(|app, event| {
        // Quit with a Local AI model loaded used to end in SIGABRT (see NativeLocalAiState::shutdown).
        if let tauri::RunEvent::Exit = event {
            if let Some(net) = app.try_state::<commands::linux_net::LinuxNetState>() {
                tauri::async_runtime::block_on(net.shutdown());
            }
            if let Some(state) = app.try_state::<commands::local_ai::NativeLocalAiState>() {
                let _unloaded = state.shutdown(std::time::Duration::from_secs(2));
                // Still generating after 2 s: skip ALL remaining process cleanup (atexit handlers, C++ static
                // destructors) rather than abort in ggml's. Last resort only — nothing else in the app needs that
                // cleanup: ros-kv writes are write+rename inside each command, so they are on disk already.
                #[cfg(unix)]
                if !_unloaded { unsafe { libc::_exit(0) }; }
            }
        }
        // macOS Dock click / app activation while the main window is hidden or minimized:
        // MUST use `app.get_window(label)`, NEVER `app.get_webview_window(label)` — Tauri v2's
        // `get_webview_window` returns `None` once any child webview (`ros-embed` / `xapp`) is
        // attached to the window (`window.is_webview_window() == false`), which left hidden
        // windows permanently unrestorable. Also ignore `has_visible_windows` so an open
        // auxiliary window (`vpn-control`) never blocks restoring the main window.
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            restore_main_window(app);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (app, event);
    });
}

/// The labels the RipleyOS / classic main window is built under (see `setup`): `ros` when the
/// verified ros:// bundle loads, `main` otherwise. Auxiliary windows (`vpn-control`, the
/// browser embed) are not main windows.
const MAIN_WINDOW_LABELS: [&str; 2] = ["main", "ros"];
fn is_main_window(label: &str) -> bool { MAIN_WINDOW_LABELS.contains(&label) }

#[cfg(target_os = "macos")]
fn restore_main_window(app: &AppHandle) {
    for label in MAIN_WINDOW_LABELS {
        if let Some(w) = app.get_window(label) {
            let _ = w.show();
            let _ = w.unminimize();
            let _ = w.set_focus();
        }
    }
}

/// Custom macOS application menu: preserves all standard App / Edit / View / Window items
/// (so WKWebView Cut/Copy/Paste/Undo/Select All keep working), removes `PredefinedMenuItem::close_window`
/// (`performClose:`) from File & Window so `Cmd+W` cannot accidentally vanish the host OS window,
/// routes `Cmd+W` to close auxiliary native windows or the focused in-OS RipleyOS window, and
/// adds `Window → Show Ripley Terminal` as an always-available restore entry.
#[cfg(target_os = "macos")]
fn build_macos_menu(app_handle: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{
        AboutMetadata, Menu, MenuItem, PredefinedMenuItem, Submenu, HELP_SUBMENU_ID,
        WINDOW_SUBMENU_ID,
    };

    let pkg_info = app_handle.package_info();
    let config = app_handle.config();
    let about_metadata = AboutMetadata {
        name: Some(pkg_info.name.clone()),
        version: Some(pkg_info.version.to_string()),
        copyright: config.bundle.copyright.clone(),
        authors: config.bundle.publisher.clone().map(|p| vec![p]),
        ..Default::default()
    };

    let app_menu = Submenu::with_items(
        app_handle,
        pkg_info.name.clone(),
        true,
        &[
            &PredefinedMenuItem::about(app_handle, None, Some(about_metadata))?,
            &PredefinedMenuItem::separator(app_handle)?,
            &PredefinedMenuItem::services(app_handle, None)?,
            &PredefinedMenuItem::separator(app_handle)?,
            &PredefinedMenuItem::hide(app_handle, None)?,
            &PredefinedMenuItem::hide_others(app_handle, None)?,
            &PredefinedMenuItem::show_all(app_handle, None)?,
            &PredefinedMenuItem::separator(app_handle)?,
            &PredefinedMenuItem::quit(app_handle, None)?,
        ],
    )?;

    let edit_menu = Submenu::with_items(
        app_handle,
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(app_handle, None)?,
            &PredefinedMenuItem::redo(app_handle, None)?,
            &PredefinedMenuItem::separator(app_handle)?,
            &PredefinedMenuItem::cut(app_handle, None)?,
            &PredefinedMenuItem::copy(app_handle, None)?,
            &PredefinedMenuItem::paste(app_handle, None)?,
            &PredefinedMenuItem::select_all(app_handle, None)?,
        ],
    )?;

    let view_menu = Submenu::with_items(
        app_handle,
        "View",
        true,
        &[&PredefinedMenuItem::fullscreen(app_handle, None)?],
    )?;

    let show_main = MenuItem::with_id(
        app_handle,
        "ros-show-main",
        "Show Ripley Terminal",
        true,
        None::<&str>,
    )?;
    let close_active = MenuItem::with_id(
        app_handle,
        "ros-close-active",
        "Close Window",
        true,
        Some("CmdOrCtrl+W"),
    )?;

    let window_menu = Submenu::with_id_and_items(
        app_handle,
        WINDOW_SUBMENU_ID,
        "Window",
        true,
        &[
            &show_main,
            &PredefinedMenuItem::separator(app_handle)?,
            &PredefinedMenuItem::minimize(app_handle, None)?,
            &PredefinedMenuItem::maximize(app_handle, None)?,
            &PredefinedMenuItem::separator(app_handle)?,
            &close_active,
            &PredefinedMenuItem::separator(app_handle)?,
            &PredefinedMenuItem::bring_all_to_front(app_handle, None)?,
        ],
    )?;

    let help_menu = Submenu::with_id_and_items(app_handle, HELP_SUBMENU_ID, "Help", true, &[])?;

    Menu::with_items(
        app_handle,
        &[&app_menu, &edit_menu, &view_menu, &window_menu, &help_menu],
    )
}

fn handle_app_menu_event(app: &AppHandle, event: tauri::menu::MenuEvent) {
    if commands::system::handle_browser_context_menu_event(app, event.id().as_ref()) {
        return;
    }
    #[cfg(target_os = "macos")]
    match event.id().as_ref() {
        "ros-show-main" => restore_main_window(app),
        "ros-close-active" => {
            // If an auxiliary native window (`vpn-control`, external browser popup) is focused,
            // close that auxiliary window; otherwise forward Cmd+W to RipleyOS so it closes the
            // focused in-OS window without ever hiding or closing the main host window.
            for (label, win) in app.windows() {
                if !is_main_window(&label) && win.is_focused().unwrap_or(false) {
                    let _ = win.close();
                    return;
                }
            }
            emit_log(app, "SHORTCUT", "info", "close-active");
        }
        _ => {}
    }
}

#[cfg(test)]
mod ipc_manifest_tests {
    /// Commands registered in `generate_handler!` but deliberately NOT in build.rs APP_COMMANDS.
    /// With an app manifest present, Tauri's IPC authority REJECTS an app command whose ACL does
    /// not resolve (tauri webview/mod.rs: `has_app_acl_manifest`): it needs an `allow-<cmd>`
    /// permission (generated from APP_COMMANDS) AND a grant in the window's capability. Every
    /// registered command is exposed today, so this is empty; add one here only with a reason.
    const NOT_EXPOSED: &[&str] = &[];

    fn handler_commands() -> Vec<String> {
        let lib = include_str!("desktop.rs");
        let start = lib.find("generate_handler![").expect("handler list");
        let body = &lib[start..start + lib[start..].find(']').unwrap()];
        body.split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| t.starts_with("commands::"))
            .map(|t| t.rsplit("::").next().unwrap().to_string())
            .collect()
    }

    fn manifest_commands() -> Vec<String> {
        let build = include_str!("../build.rs");
        let start = build.find("APP_COMMANDS").unwrap();
        let body = &build[start..start + build[start..].find("];").unwrap()];
        body.lines()
            .map(str::trim)
            .filter(|l| l.starts_with('"'))
            .map(|l| l.trim_end_matches(',').trim_matches('"').to_string())
            .collect()
    }

    /// A command added to lib.rs but not to build.rs APP_COMMANDS is silently rejected at
    /// runtime in every window — that hid 18 commands for months. Make it a test failure.
    #[test]
    fn every_registered_command_is_listed_or_explicitly_unexposed() {
        let listed = manifest_commands();
        assert!(handler_commands().len() > 100 && listed.len() > 100, "parser found too few commands");
        let missing: Vec<_> = handler_commands()
            .into_iter()
            .filter(|c| !listed.contains(c) && !NOT_EXPOSED.contains(&c.as_str()))
            .collect();
        assert!(missing.is_empty(), "registered in lib.rs but not in build.rs APP_COMMANDS (rejected at runtime): {missing:?}");
    }

    /// A listed command still needs an `allow-` entry in the capability of each window
    /// that calls it; the wallet commands RipleyOS uses must be granted to both ROS windows.
    #[test]
    fn onboarding_and_watch_only_commands_are_granted_where_used() {
        for cap in [include_str!("../capabilities/default.json"), include_str!("../capabilities/ros_local.json"), include_str!("../capabilities/ros_remote.json")] {
            for perm in ["allow-create-wallet", "allow-inspect-seed", "allow-import-view-only", "allow-import-watch-only"] {
                assert!(cap.contains(&format!("\"{perm}\"")), "{perm} missing from a capability");
            }
        }
    }

    /// RipleyOS-only surface (platform/native.ts): both ROS windows, never the classic one.
    #[test]
    fn ros_only_commands_are_granted_to_both_ros_windows() {
        let ros_only = [
            "allow-android-renderer-ready",
            "allow-ros-native-fetch-bytes",
            "allow-app-version",
            "allow-get-desktop-reduced-motion",
            "allow-wallpaper-save",
            "allow-wallpaper-url",
            "allow-wallpaper-clear",
            "allow-linux-net-session-open",
            "allow-linux-net-session-close",
            "allow-linux-net-connect",
            "allow-linux-net-write",
            "allow-linux-net-close",
        ];
        for cap in [include_str!("../capabilities/ros_local.json"), include_str!("../capabilities/ros_remote.json")] {
            for perm in ros_only {
                assert!(cap.contains(&format!("\"{perm}\"")), "{perm} missing from a RipleyOS capability");
            }
        }
        let classic = include_str!("../capabilities/default.json");
        assert!(ros_only.iter().all(|p| !classic.contains(p)), "classic window granted a RipleyOS-only command");
    }

    /// Tauri applies a `windows`-scoped capability to EVERY webview in that window, child views
    /// included — the Browser's `ros-embed` and the X app's `xapp` are children of the ROS window.
    /// So the ROS capabilities name the window's own webview (`webviews`), never `windows`, and no
    /// capability grants anything to the child views (plans/x-app-xmradar.md R7).
    #[test]
    fn ros_capabilities_reach_only_the_ros_webview_never_its_child_views() {
        for (raw, own) in [
            (include_str!("../capabilities/default.json"), "main"),
            (include_str!("../capabilities/ros_local.json"), "ros"),
            (include_str!("../capabilities/ros_remote.json"), "main"),
        ] {
            let v: serde_json::Value = serde_json::from_str(raw).unwrap();
            assert!(v.get("windows").is_none(), "a ROS capability is window-scoped (reaches child webviews)");
            assert_eq!(v["webviews"], serde_json::json!([own]));
        }
        for raw in [
            include_str!("../capabilities/default.json"), include_str!("../capabilities/ros_local.json"),
            include_str!("../capabilities/ros_remote.json"), include_str!("../capabilities/vpn_control.json"),
        ] {
            assert!(!raw.contains("\"xapp\"") && !raw.contains("\"ros-embed\""), "a capability names a child webview");
        }
        // the one exception: the X view gets the XMRadar bridge — that command alone, on X pages alone
        let v: serde_json::Value = serde_json::from_str(include_str!("../capabilities/xapp_bridge.json")).unwrap();
        assert!(v.get("windows").is_none());
        assert_eq!(v["webviews"], serde_json::json!(["xapp"]));
        assert_eq!(v["permissions"], serde_json::json!(["allow-xapp-bridge"]));
        assert_eq!(v["local"], serde_json::json!(false));
        assert_eq!(v["remote"]["urls"], serde_json::json!(["https://x.com/*", "https://*.x.com/*", "https://twitter.com/*", "https://*.twitter.com/*"]));
    }

    /// The bridge's answers and the settings push come from RipleyOS only; the X view never gets them,
    /// and no RipleyOS view gets the page-side bridge call.
    #[test]
    fn xmradar_bridge_permissions_are_split_by_side() {
        for cap in [include_str!("../capabilities/default.json"), include_str!("../capabilities/ros_local.json"), include_str!("../capabilities/ros_remote.json")] {
            assert!(cap.contains("\"allow-xapp-bridge-reply\"") && cap.contains("\"allow-xapp-push\""));
            assert!(!cap.contains("\"allow-xapp-bridge\""), "a RipleyOS view can call the page-side bridge");
        }
        let x = include_str!("../capabilities/xapp_bridge.json");
        assert!(!x.contains("allow-xapp-bridge-reply") && !x.contains("allow-xapp-push"));
    }

    /// The X app's shell commands: every ROS view (classic + both RipleyOS) can drive it.
    #[test]
    fn xapp_commands_are_granted_to_the_ros_views() {
        for cap in [include_str!("../capabilities/default.json"), include_str!("../capabilities/ros_local.json"), include_str!("../capabilities/ros_remote.json")] {
            for perm in ["allow-xapp-open", "allow-xapp-bounds", "allow-xapp-navigate", "allow-xapp-visible", "allow-xapp-zoom", "allow-xapp-history", "allow-xapp-close"] {
                assert!(cap.contains(&format!("\"{perm}\"")), "{perm} missing from a capability");
            }
        }
    }

    /// Every command registered in android.rs must be listed in build.rs ANDROID_COMMANDS
    /// AND granted in permissions/android-terminal.toml so no Android IPC is silently denied.
    #[test]
    fn every_android_registered_command_is_listed_and_permitted() {
        let android_src = include_str!("android.rs");
        let start = android_src.find("generate_handler![").expect("android handler list") + "generate_handler![".len();
        let body = &android_src[start..start + android_src[start..].find(']').unwrap()];
        let registered: Vec<String> = body
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("//") && !l.starts_with("tauri::generate_handler"))
            .map(|l| l.trim_end_matches(',').rsplit("::").next().unwrap().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        let build = include_str!("../build.rs");
        let bstart = build.find("ANDROID_COMMANDS").expect("ANDROID_COMMANDS");
        let bbody = &build[bstart..bstart + build[bstart..].find("];").unwrap()];
        let listed: Vec<String> = bbody
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with('"'))
            .map(|l| l.trim_end_matches(',').trim_matches('"').to_string())
            .collect();
        let perm = include_str!("../permissions/android-terminal.toml");
        let permitted: Vec<String> = perm
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with('"'))
            .map(|l| l.trim_end_matches(',').trim_matches('"').to_string())
            .collect();
        assert!(registered.len() > 80 && listed.len() > 80, "android command parser found too few entries");
        let missing_build: Vec<_> = registered.iter().filter(|c| !listed.contains(c)).collect();
        let extra_build: Vec<_> = listed.iter().filter(|c| !registered.contains(c)).collect();
        let missing_perm: Vec<_> = registered.iter().filter(|c| !permitted.contains(c)).collect();
        let extra_perm: Vec<_> = permitted.iter().filter(|c| !registered.contains(c)).collect();
        assert!(missing_build.is_empty(), "in android.rs but missing from build.rs ANDROID_COMMANDS: {missing_build:?}");
        assert!(extra_build.is_empty(), "in build.rs ANDROID_COMMANDS but not registered in android.rs: {extra_build:?}");
        assert!(missing_perm.is_empty(), "in android.rs but missing from permissions/android-terminal.toml: {missing_perm:?}");
        assert!(extra_perm.is_empty(), "in permissions/android-terminal.toml but not registered in android.rs: {extra_perm:?}");
    }

    /// F-207 / F-204 / F-405 / Round 3 security invariants:
    /// - `migration_*`, `duress_wipe_all`, and mutating `agent_gateway_*` commands are
    ///   strictly prohibited in `ros_remote.json`.
    /// - `default.json` must never grant `fs:default` or `shell:default`.
    /// - `ros_local.json` retains `migration_*` (gated by native OS confirmation dialogs
    ///   in Rust) and `duress_wipe_all` (gated by the trusted local webview origin check;
    ///   intentionally no confirmation dialog, so a duress wipe stays silent).
    #[test]
    fn migration_excluded_from_remote_and_duress_plus_history_granted() {
        let remote = include_str!("../capabilities/ros_remote.json");
        let local = include_str!("../capabilities/ros_local.json");
        let default_cap = include_str!("../capabilities/default.json");
        assert!(
            !remote.contains("allow-migration-"),
            "ros_remote.json must NEVER grant migration_* commands"
        );
        assert!(
            !remote.contains("\"allow-duress-wipe-all\""),
            "ros_remote.json must NEVER grant duress_wipe_all"
        );
        assert!(
            !remote.contains("\"allow-agent-gateway-set-config\"")
                && !remote.contains("\"allow-agent-gateway-rotate-key\""),
            "ros_remote.json must NEVER grant mutating agent_gateway_* commands"
        );
        assert!(
            !default_cap.contains("\"fs:default\"") && !default_cap.contains("\"shell:default\""),
            "default.json must NEVER grant fs:default or shell:default"
        );
        assert!(
            local.contains("\"allow-migration-export-bundle\"")
                && local.contains("\"allow-migration-import-bundle\"")
                && local.contains("\"allow-duress-wipe-all\""),
            "ros_local.json must retain migration_* and duress_wipe_all commands"
        );
        for cap in [local, remote] {
            assert!(cap.contains("\"allow-browser-embed-history\""));
        }
    }
}
