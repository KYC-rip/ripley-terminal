// Production Native Android host for Ripley Terminal + RipleyOS (ROS).
// Reuses the same pure-Rust Monero wallet engine, Arti Tor stack, signed OTA
// bundle pipeline, disk KV store, and wallpaper store as desktop (`desktop.rs`),
// paired with Android-native SOLO boot, pinned Home Screen shortcuts, hardware
// Keystore watchSync, overlay Tor-routed WebView browser, and system Back/insets.

mod android_chain;
mod android_net;
mod android_policy;
mod boot;
pub mod migration;
pub mod nostr_signer;
pub mod paths;
mod tor;
mod updater;
mod wallet;
mod commands {
    pub mod config;
    pub mod duress;
    pub mod identity;
    pub mod kvstore;
    pub mod migration;
    pub mod ros_kv;
    pub mod tor;
    pub mod transfer_grant;
    pub mod wallet;
    pub mod wallpaper;
    pub mod system {
        pub use crate::android_net::*;
    }
}

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, OnceLock,
};

use base64::Engine as _;
use jni::objects::{JObject, JString};
use jni::JNIEnv;
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{
    plugin::{Builder as PluginBuilder, PluginHandle, TauriPlugin},
    AppHandle, Emitter, Manager, WebviewWindow,
};
use zeroize::Zeroizing;

include!(concat!(env!("OUT_DIR"), "/android_bundle.rs"));

/// Mobile ROS CSP over https://ros.localhost (`use_https_scheme(true)`).
/// HTTP goes through `ros_native_fetch`, WSS relays ride `ProxyController` in Tor mode,
/// and ROS's own `<meta>` CSP further narrows allowed hosts.
const MOBILE_CSP: &str = "default-src 'self'; \
script-src 'self' 'wasm-unsafe-eval'; \
worker-src 'self'; \
style-src 'self' 'unsafe-inline'; \
img-src 'self' data: blob: https: asset: http://asset.localhost https://asset.localhost; \
font-src 'self' data:; \
connect-src 'self' blob: ipc: http://ipc.localhost https://ipc.localhost https: wss:; \
media-src 'self' data: blob: https:; \
frame-src 'self' https:; \
object-src 'none'; \
base-uri 'none'; \
form-action 'self'; \
frame-ancestors 'none'";

const MOBILE_EXT_CSP: &str = "default-src 'self'; \
script-src 'self' 'wasm-unsafe-eval'; \
worker-src 'self' blob:; \
style-src 'self' 'unsafe-inline'; \
img-src 'self' data: blob: https: asset: http://asset.localhost https://asset.localhost; \
font-src 'self' data:; \
connect-src 'self' data: blob: ipc: http://ipc.localhost https://ipc.localhost https: wss:; \
media-src 'self' data: blob: https:; \
frame-src 'self' https:; \
object-src 'none'; \
base-uri 'none'; \
form-action 'self'; \
frame-ancestors 'self'";

static ANDROID_APP: OnceLock<AppHandle> = OnceLock::new();
static ANDROID_FOREGROUND: AtomicBool = AtomicBool::new(true);

pub(crate) fn is_app_foreground() -> bool {
    ANDROID_FOREGROUND.load(Ordering::SeqCst)
}
static RENDERER_READY: AtomicBool = AtomicBool::new(false);
static BOOT_LOGS: std::sync::LazyLock<
    Mutex<std::collections::VecDeque<(String, String, String)>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::VecDeque::with_capacity(64)));
static PENDING_SOLO_BOOT: Mutex<Option<String>> = Mutex::new(None);
static PENDING_DEEP_LINKS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static PENDING_SHARE_INBOX: Mutex<Vec<String>> = Mutex::new(Vec::new());
static WS_TUNNELED: AtomicBool = AtomicBool::new(false);

pub struct NativeIo(pub PluginHandle<tauri::Wry>);

fn io_plugin() -> TauriPlugin<tauri::Wry> {
    PluginBuilder::new("android-io")
        .setup(|app, api| {
            app.manage(NativeIo(api.register_android_plugin(
                "run.ripley.terminal",
                "NativeIoPlugin",
            )?));
            Ok(())
        })
        .build()
}

async fn run_native_io(app: &AppHandle, method: &str, args: Value) -> Result<Value, String> {
    let handle = app
        .try_state::<NativeIo>()
        .ok_or_else(|| "Android NativeIoPlugin not initialized".to_string())?
        .0
        .clone();
    let m = method.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        handle
            .run_mobile_plugin::<Value>(&m, args)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Android IO worker failed".to_string())?
}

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

/// Shared log/event emitter — identical signature to `desktop.rs` so all shared
/// wallet, scanner, Tor, and updater modules compile unchanged.
pub fn emit_log(app: &AppHandle, source: &str, level: &str, message: &str) {
    if source != "SYNC_DATA" && source != "TOR_STATUS" && source != "BALANCE_DATA" {
        println!("[{source}/{level}] {message}");
    }
    if !RENDERER_READY.load(Ordering::Acquire) && is_console_log_source(source) {
        if let Ok(mut q) = BOOT_LOGS.lock() {
            if q.len() >= 64 {
                q.pop_front();
            }
            q.push_back((source.to_string(), level.to_string(), message.to_string()));
        }
    }
    let _ = app.emit(
        "core-log",
        json!({
            "source": source,
            "level": level,
            "message": message,
        }),
    );
}

pub fn emit_balance(app: &AppHandle, total: u64, unlocked: u64) {
    let _ = app.emit(
        "core-log",
        json!({
            "source": "BALANCE_DATA",
            "level": "info",
            "message": format!("{total}|{unlocked}"),
        }),
    );
}

pub fn emit_sync_status(
    app: &AppHandle,
    status: &str,
    height: u64,
    daemon_height: u64,
    percent: f64,
    node_label: &str,
    scan_start: u64,
) {
    let _ = app.emit(
        "core-log",
        json!({
            "source": "SYNC_DATA",
            "level": "info",
            "message": format!("{status}|{height}|{daemon_height}|{percent:.1}|{node_label}|{scan_start}"),
        }),
    );
}

/// Normalize a custom proxy string for Android's `ProxyConfig.Builder.addProxyRule`.
/// Bare `host:port` (valid on desktop) is normalized to `socks5://host:port`, and
/// `socks5h://` is mapped to `socks5://` (Chromium SOCKS5 resolves DNS remotely).
fn normalize_webview_proxy(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("socks5h://") {
        return Some(format!("socks5://{rest}"));
    }
    if trimmed.contains("://") {
        return Some(trimmed.to_string());
    }
    Some(format!("socks5://{trimmed}"))
}

/// Synchronize Android's app-wide `androidx.webkit.ProxyController` with the current
/// routing mode (`tor` → Arti loopback SOCKS5, `custom` → user proxy, `clearnet` → clear).
/// In `tor` mode before Arti binds its SOCKS5 port, we fail closed via a dead local
/// loopback sink (`socks5://127.0.0.1:1`) so `*.localhost` (ROS + IPC) stays reachable
/// while external clearnet traffic cannot leak during Tor bootstrap.
pub async fn android_sync_proxy_now(app: &AppHandle) {
    let mode = wallet::scanner::read_routing_mode(app);
    let (proxy_url, is_sink): (Option<String>, bool) = match mode.as_str() {
        "tor" => {
            let port = tor::socks_port();
            if port > 0 {
                (Some(format!("socks5://127.0.0.1:{port}")), false)
            } else {
                (Some("socks5://127.0.0.1:1".to_string()), true)
            }
        }
        "custom" => {
            let addr = wallet::scanner::read_proxy_address(app);
            match normalize_webview_proxy(&addr) {
                Some(p) => (Some(p), false),
                None => (Some("socks5://127.0.0.1:1".to_string()), true),
            }
        }
        _ => (None, false),
    };
    let res = run_native_io(app, "applyProxy", json!({ "proxyUrl": proxy_url })).await;
    let applied = res
        .ok()
        .and_then(|v| v["applied"].as_bool())
        .unwrap_or(false);
    let tunneled = applied && proxy_url.is_some() && !is_sink;
    WS_TUNNELED.store(tunneled, Ordering::SeqCst);
    let status = if tunneled {
        mode.as_str()
    } else if mode == "clearnet" {
        "clearnet"
    } else if is_sink {
        "connecting"
    } else {
        "error"
    };
    emit_log(app, "PROXY_STATUS", "info", status);
}

pub fn android_sync_proxy(app: &AppHandle) {
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        android_sync_proxy_now(&handle).await;
    });
}

/// Synchronize the Android launcher icon & label (`<activity-alias>`) with the persisted
/// `bootApp` + `appIcon` settings (default ROS icon, auto-following startup app, or explicit override).
pub async fn android_sync_launcher_icon(app: &AppHandle) {
    let target = commands::config::read_effective_launcher_icon(app);
    let _ = run_native_io(app, "setAppIcon", json!({ "iconId": target })).await;
}

/// Hardware-backed Android Keystore watch root for `watchSync` view-only files
/// (called by `wallet::device_key::ensure_watch_key`).
pub async fn android_ensure_watch_key(app: &AppHandle) -> Option<Zeroizing<[u8; 32]>> {
    let res = run_native_io(app, "ensureWatchKey", json!({})).await.ok()?;
    let b64 = res["keyBase64"].as_str()?;
    let raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    if raw.len() != 32 {
        return None;
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&raw);
    Some(key)
}

/// Wipe Android hardware Keystore entries (biometric + watchSync + NIP-55), NIP-55 grants,
/// overlay WebViews, cookies, clipboard, and share cache (`duress_wipe_all`).
pub async fn android_duress_wipe(app: &AppHandle) {
    let _ = run_native_io(app, "duressWipe", json!({})).await;
}

fn local_url(url: &tauri::Url) -> bool {
    android_policy::trusted_location(
        url.scheme(),
        url.host_str().unwrap_or(""),
        url.port(),
        !url.username().is_empty() || url.password().is_some(),
    )
}

fn require_local(webview: &WebviewWindow) -> Result<(), String> {
    if webview.label() != "ros-android" || !local_url(&webview.url().map_err(|_| "no origin")?) {
        return Err("Untrusted origin".into());
    }
    Ok(())
}

fn queue_or_emit_deep_link(uri: String) {
    if RENDERER_READY.load(Ordering::SeqCst) {
        if let Some(app) = ANDROID_APP.get() {
            emit_log(app, "DEEP_LINK", "info", &uri);
            return;
        }
    }
    if let Ok(mut q) = PENDING_DEEP_LINKS.lock() {
        if q.len() < 16 {
            q.push(uri);
        }
    }
}

fn jstring_to_rust(env: &mut JNIEnv, s: JString) -> Option<String> {
    if s.is_null() {
        return None;
    }
    env.get_string(&s).ok().map(|js| js.into())
}

fn rust_to_jstring(env: &mut JNIEnv, s: &str) -> jni::sys::jstring {
    env.new_string(s)
        .map(|j| j.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

// ── JNI Callbacks from `run.ripley.terminal.Nip55Bridge` (NIP-55 Android Nostr Signer) ──

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_Nip55Bridge_nativeInspectVault(
    mut env: JNIEnv,
    _class: JObject,
    app_data_dir: JString,
    passcode: JString,
) -> jni::sys::jstring {
    let dir = match jstring_to_rust(&mut env, app_data_dir) {
        Some(d) if !d.is_empty() => std::path::PathBuf::from(d),
        _ => return rust_to_jstring(&mut env, r#"{"status":"error","error":"missing appDataDir"}"#),
    };
    let pass = jstring_to_rust(&mut env, passcode);
    let info = nostr_signer::inspect_vault(&dir, pass.as_deref());
    let out = serde_json::to_string(&info)
        .unwrap_or_else(|_| r#"{"status":"error","error":"serialize failed"}"#.to_string());
    rust_to_jstring(&mut env, &out)
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_Nip55Bridge_nativeCreateIdentity(
    mut env: JNIEnv,
    _class: JObject,
    app_data_dir: JString,
) -> jni::sys::jstring {
    let dir = match jstring_to_rust(&mut env, app_data_dir) {
        Some(d) if !d.is_empty() => std::path::PathBuf::from(d),
        _ => return rust_to_jstring(&mut env, r#"{"ok":false,"error":"missing appDataDir"}"#),
    };
    let out = match nostr_signer::create_identity_in_vault(&dir) {
        Ok(acc) => json!({ "ok": true, "account": acc }).to_string(),
        Err(e) => json!({ "ok": false, "error": e }).to_string(),
    };
    rust_to_jstring(&mut env, &out)
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_Nip55Bridge_nativeSignWithVault(
    mut env: JNIEnv,
    _class: JObject,
    app_data_dir: JString,
    passcode: JString,
    target_pubkey: JString,
    event_json: JString,
) -> jni::sys::jstring {
    let dir = match jstring_to_rust(&mut env, app_data_dir) {
        Some(d) if !d.is_empty() => std::path::PathBuf::from(d),
        _ => return rust_to_jstring(&mut env, r#"{"ok":false,"error":"missing appDataDir"}"#),
    };
    let pass = jstring_to_rust(&mut env, passcode);
    let target = jstring_to_rust(&mut env, target_pubkey);
    let ev = match jstring_to_rust(&mut env, event_json) {
        Some(s) => s,
        None => return rust_to_jstring(&mut env, r#"{"ok":false,"error":"missing event JSON"}"#),
    };
    let out = match nostr_signer::sign_with_vault(&dir, pass.as_deref(), target.as_deref(), &ev) {
        Ok(signed) => json!({
            "ok": true,
            "id": signed.id,
            "pubkey": signed.pubkey,
            "sig": signed.sig,
            "event": signed.event,
            "kind": signed.kind,
        })
        .to_string(),
        Err(e) => json!({ "ok": false, "error": e }).to_string(),
    };
    rust_to_jstring(&mut env, &out)
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_Nip55Bridge_nativeSignWithRawSk(
    mut env: JNIEnv,
    _class: JObject,
    sk_hex: JString,
    expected_pubkey: JString,
    event_json: JString,
) -> jni::sys::jstring {
    let sk = match jstring_to_rust(&mut env, sk_hex) {
        Some(s) => Zeroizing::new(s),
        None => return rust_to_jstring(&mut env, r#"{"ok":false,"error":"missing key"}"#),
    };
    let expected = jstring_to_rust(&mut env, expected_pubkey);
    let ev = match jstring_to_rust(&mut env, event_json) {
        Some(s) => s,
        None => return rust_to_jstring(&mut env, r#"{"ok":false,"error":"missing event JSON"}"#),
    };
    let out = match nostr_signer::sign_with_raw_sk(&sk, expected.as_deref(), &ev) {
        Ok(signed) => json!({
            "ok": true,
            "id": signed.id,
            "pubkey": signed.pubkey,
            "sig": signed.sig,
            "event": signed.event,
            "kind": signed.kind,
        })
        .to_string(),
        Err(e) => json!({ "ok": false, "error": e }).to_string(),
    };
    rust_to_jstring(&mut env, &out)
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_Nip55Bridge_nativeExportForKeystoreSeal(
    mut env: JNIEnv,
    _class: JObject,
    app_data_dir: JString,
    passcode: JString,
    target_pubkey: JString,
) -> jni::sys::jstring {
    let dir = match jstring_to_rust(&mut env, app_data_dir) {
        Some(d) if !d.is_empty() => std::path::PathBuf::from(d),
        _ => return rust_to_jstring(&mut env, r#"{"ok":false,"error":"missing appDataDir"}"#),
    };
    let pass = jstring_to_rust(&mut env, passcode);
    let target = jstring_to_rust(&mut env, target_pubkey);
    let out = match nostr_signer::export_for_keystore_seal(&dir, pass.as_deref(), target.as_deref()) {
        Ok((pk, sk)) => Zeroizing::new(
            json!({ "ok": true, "pubkey": pk, "sk": sk.as_str() }).to_string(),
        ),
        Err(e) => Zeroizing::new(json!({ "ok": false, "error": e }).to_string()),
    };
    rust_to_jstring(&mut env, &out)
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_Nip55Bridge_nativeNormalizePubkey(
    mut env: JNIEnv,
    _class: JObject,
    input: JString,
) -> jni::sys::jstring {
    let norm = jstring_to_rust(&mut env, input)
        .and_then(|s| nostr_signer::normalize_pubkey_hex(&s).ok())
        .unwrap_or_default();
    rust_to_jstring(&mut env, &norm)
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_Nip55Bridge_nativeHexToNpub(
    mut env: JNIEnv,
    _class: JObject,
    input: JString,
) -> jni::sys::jstring {
    let npub = jstring_to_rust(&mut env, input)
        .and_then(|s| nostr_signer::hex_to_npub(&s).ok())
        .unwrap_or_default();
    rust_to_jstring(&mut env, &npub)
}

// ── JNI Callbacks from `run.ripley.terminal.MainActivity` ──

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_MainActivity_nativeResume(
    _env: JNIEnv,
    _this: JObject,
) {
    ANDROID_FOREGROUND.store(true, Ordering::SeqCst);
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_MainActivity_nativeLock(
    _env: JNIEnv,
    _this: JObject,
) {
    ANDROID_FOREGROUND.store(false, Ordering::SeqCst);
}

/// Called from `MainActivity.onStop()` when the app genuinely leaves the foreground
/// (not transient permission/SAF/pin-shortcut dialogs). Locks any open Monero wallet
/// in memory and notifies ROS via `WALLET_STATE` so the UI re-prompts for passphrase.
#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_MainActivity_nativeBackgroundLock(
    _env: JNIEnv,
    _this: JObject,
) {
    ANDROID_FOREGROUND.store(false, Ordering::SeqCst);
    if let Some(app) = ANDROID_APP.get().cloned() {
        tauri::async_runtime::spawn(async move {
            if let Some(ws) = app.try_state::<wallet::WalletState>() {
                if !ws.is_locked().await {
                    ws.lock().await;
                    emit_log(
                        &app,
                        "WALLET_STATE",
                        "info",
                        r#"{"locked":true,"reason":"background"}"#,
                    );
                }
            }
        });
    }
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_MainActivity_nativeSetDormant(
    _env: JNIEnv,
    _this: JObject,
    dormant: jni::sys::jboolean,
) {
    let enter_dormant = dormant != 0;
    if let Some(app) = ANDROID_APP.get().cloned() {
        tauri::async_runtime::spawn(async move {
            if let Some(tor_state) = app.try_state::<tor::TorState>() {
                tor_state.set_dormant(enter_dormant).await;
            }
        });
    }
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_MainActivity_nativeNetworkChanged(
    _env: JNIEnv,
    _this: JObject,
) {
    if let Some(app) = ANDROID_APP.get().cloned() {
        tauri::async_runtime::spawn(async move {
            if let Some(tor_state) = app.try_state::<tor::TorState>() {
                tor_state.refresh_after_network_change(&app).await;
            }
        });
    }
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_MainActivity_nativeSetLaunchSoloApp(
    mut env: JNIEnv,
    _this: JObject,
    app_path: JString,
) {
    if let Some(raw) = jstring_to_rust(&mut env, app_path) {
        if let Some(clean) = commands::config::sanitize_solo_boot_path(&raw) {
            if let Ok(mut slot) = PENDING_SOLO_BOOT.lock() {
                *slot = Some(clean);
            }
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_MainActivity_nativeDeepLink(
    mut env: JNIEnv,
    _this: JObject,
    uri: JString,
) {
    if let Some(raw) = jstring_to_rust(&mut env, uri) {
        if !raw.is_empty() && raw.len() <= 4096 {
            queue_or_emit_deep_link(raw);
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_MainActivity_nativeShareInbox(
    mut env: JNIEnv,
    _this: JObject,
    payload: JString,
) {
    if let Some(raw) = jstring_to_rust(&mut env, payload) {
        // Up to ~12 MiB for base64-encoded shared image/file payload.
        if !raw.is_empty() && raw.len() <= 12 * 1024 * 1024 {
            if RENDERER_READY.load(Ordering::SeqCst) {
                if let Some(app) = ANDROID_APP.get() {
                    emit_log(app, "SHARE_INBOX", "info", &raw);
                    return;
                }
            }
            if let Ok(mut q) = PENDING_SHARE_INBOX.lock() {
                if q.len() < 8 {
                    q.push(raw);
                }
            }
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_MainActivity_nativeBrowserEvent(
    mut env: JNIEnv,
    _this: JObject,
    source: JString,
    message: JString,
) {
    if let (Some(src), Some(msg)) = (
        jstring_to_rust(&mut env, source),
        jstring_to_rust(&mut env, message),
    ) {
        if matches!(
            src.as_str(),
            "BROWSER_LOAD"
                | "BROWSER_URI"
                | "BROWSER_THEME"
                | "BROWSER_NEW_TAB"
                | "BROWSER_META"
                | "BROWSER_DOWNLOAD"
                | "BROWSER_TAB_HIBERNATED"
                | "DEEP_LINK"
                | "XAPP_LOAD"
                | "XAPP_URI"
                | "XAPP_EXTERNAL"
                | "XAPP_NOTE"
                | "XAPP_THEME"
        ) {
            if let Some(app) = ANDROID_APP.get() {
                emit_log(app, &src, "info", &msg);
            }
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_run_ripley_terminal_MainActivity_nativeXappBridge(
    mut env: JNIEnv,
    _this: JObject,
    id: jni::sys::jlong,
    request: JString,
) {
    if id <= 0 {
        return;
    }
    if let Some(req) = jstring_to_rust(&mut env, request) {
        if req.len() <= 16 * 1024 {
            if let Some(app) = ANDROID_APP.get() {
                let _ = app.emit_to(
                    tauri::EventTarget::webview("ros-android"),
                    "xapp-bridge",
                    json!({ "id": id, "request": req }),
                );
            }
        }
    }
}

// ── Android Host Commands ──

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeStatus {
    bridge_version: u32,
    platform: &'static str,
    abi: &'static str,
    app_version: &'static str,
    custody: &'static str,
    capabilities: Value,
}

#[tauri::command]
fn android_runtime_status(webview: WebviewWindow) -> Result<RuntimeStatus, String> {
    require_local(&webview)?;
    Ok(RuntimeStatus {
        bridge_version: 2,
        platform: "android",
        abi: std::env::consts::ARCH,
        app_version: env!("CARGO_PKG_VERSION"),
        custody: "sovereign",
        capabilities: json!({
            "bundledRos": true,
            "monero": true,
            "torRouting": true,
            "wsTunneled": WS_TUNNELED.load(Ordering::SeqCst),
            "browser": true,
            "browserMode": "overlay",
            "xApp": true,
            "vpnWindow": false,
            "classicUi": false,
            "keystore": true,
            "pinShortcut": true,
            "secureScreen": true,
            "appIcon": true,
            "nativeBiometric": true,
            "nativeShare": true,
            "xmradarApp": true,
            "homeLauncher": true,
            "deviceApps": true,
            "notificationListener": true,
            "backgroundLimits": true,
            "immersiveStatusBar": true,
            "systemWallpaper": true,
            "nativePreferences": true,
            "nativeClipboardText": true,
            "nativeNotifications": true,
            "nativeDocumentSave": true,
            "nativeWalletTestMode": false,
        }),
    })
}

#[tauri::command]
fn android_renderer_ready(app: AppHandle, webview: WebviewWindow) -> Result<(), String> {
    require_local(&webview)?;
    RENDERER_READY.store(true, Ordering::SeqCst);
    let boot_logs: Vec<(String, String, String)> = BOOT_LOGS
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default();
    for (source, level, message) in boot_logs {
        let _ = app.emit(
            "core-log",
            json!({
                "source": source,
                "level": level,
                "message": message,
            }),
        );
    }
    let drained: Vec<String> = PENDING_DEEP_LINKS
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default();
    for uri in drained {
        emit_log(&app, "DEEP_LINK", "info", &uri);
    }
    let shares: Vec<String> = PENDING_SHARE_INBOX
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default();
    for payload in shares {
        emit_log(&app, "SHARE_INBOX", "info", &payload);
    }
    android_sync_proxy(&app);
    Ok(())
}

#[tauri::command]
fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[tauri::command]
async fn android_clipboard_read(app: AppHandle, webview: WebviewWindow) -> Result<Value, String> {
    require_local(&webview)?;
    if !ANDROID_FOREGROUND.load(Ordering::SeqCst) {
        return Err("Clipboard read requires foreground Activity".into());
    }
    run_native_io(&app, "readClipboard", json!({})).await
}

#[tauri::command]
async fn android_clipboard_write(
    app: AppHandle,
    webview: WebviewWindow,
    text: String,
) -> Result<Value, String> {
    require_local(&webview)?;
    if !ANDROID_FOREGROUND.load(Ordering::SeqCst) {
        return Err("Clipboard write requires foreground Activity".into());
    }
    run_native_io(&app, "writeClipboard", json!({ "text": text })).await
}

#[tauri::command]
async fn android_save_export(
    app: AppHandle,
    webview: WebviewWindow,
    name: String,
    mime: Option<String>,
    base64: String,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(
        &app,
        "saveExport",
        json!({
            "name": name,
            "mime": mime.unwrap_or_else(|| "application/octet-stream".into()),
            "base64": base64,
        }),
    )
    .await
}

#[tauri::command]
async fn android_set_secure_screen(
    app: AppHandle,
    webview: WebviewWindow,
    enabled: bool,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "setSecureScreen", json!({ "enabled": enabled })).await
}

#[tauri::command]
async fn android_set_system_bars(
    app: AppHandle,
    webview: WebviewWindow,
    light: bool,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "setSystemBars", json!({ "light": light })).await
}

#[tauri::command]
async fn android_list_app_icons(app: AppHandle, webview: WebviewWindow) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "listAppIcons", json!({})).await
}

#[tauri::command]
async fn android_set_app_icon(
    app: AppHandle,
    webview: WebviewWindow,
    icon_id: String,
) -> Result<Value, String> {
    require_local(&webview)?;
    let clean = if icon_id.trim().eq_ignore_ascii_case("default") {
        "default".to_string()
    } else {
        commands::config::sanitize_boot_app_id(&icon_id)
            .ok_or_else(|| "Invalid icon id".to_string())?
    };
    run_native_io(&app, "setAppIcon", json!({ "iconId": clean })).await
}

#[tauri::command]
async fn android_set_immersive_status_bar(
    app: AppHandle,
    webview: WebviewWindow,
    enabled: bool,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "setImmersiveStatusBar", json!({ "enabled": enabled })).await
}

#[tauri::command]
async fn android_device_status(
    app: AppHandle,
    webview: WebviewWindow,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "getDeviceStatus", json!({})).await
}

#[tauri::command]
async fn android_home_launcher_status(
    app: AppHandle,
    webview: WebviewWindow,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "getHomeLauncherStatus", json!({})).await
}

#[tauri::command]
async fn android_set_home_launcher(
    app: AppHandle,
    webview: WebviewWindow,
    enabled: bool,
    prompt_default: Option<bool>,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(
        &app,
        "setHomeLauncherEnabled",
        json!({ "enabled": enabled, "promptDefault": prompt_default.unwrap_or(true) }),
    )
    .await
}

#[tauri::command]
async fn android_open_settings(
    app: AppHandle,
    webview: WebviewWindow,
    target: Option<String>,
) -> Result<Value, String> {
    require_local(&webview)?;
    let t = match target.as_deref().map(str::trim) {
        Some("home") => "home",
        Some("wifi") => "wifi",
        Some("network") => "network",
        Some("security") => "security",
        _ => "settings",
    };
    run_native_io(&app, "openAndroidSettings", json!({ "target": t })).await
}

#[tauri::command]
async fn android_set_lock_screen_prefs(
    app: AppHandle,
    webview: WebviewWindow,
    takeover: bool,
    rely_on_android_lock: Option<bool>,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(
        &app,
        "setLockScreenPrefs",
        json!({
            "takeover": takeover,
            "relyOnAndroidLock": rely_on_android_lock.unwrap_or(true),
        }),
    )
    .await
}

#[tauri::command]
async fn android_dismiss_keyguard(
    app: AppHandle,
    webview: WebviewWindow,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "dismissKeyguard", json!({})).await
}

#[tauri::command]
async fn android_set_system_wallpaper(
    app: AppHandle,
    webview: WebviewWindow,
    key: Option<String>,
    rev: Option<u64>,
    image_base64: Option<String>,
    fit: Option<String>,
    base_color: Option<String>,
    target: Option<String>,
) -> Result<Value, String> {
    require_local(&webview)?;
    let fit_norm = match fit.as_deref().map(str::trim) {
        Some("contain") => "contain",
        Some("center") => "center",
        Some("tile") => "tile",
        _ => "cover",
    };
    let target_norm = match target.as_deref().map(str::trim) {
        Some("system") => "system",
        Some("both") => "both",
        _ => "lock",
    };
    let bg = base_color
        .as_deref()
        .map(str::trim)
        .filter(|s| s.len() <= 16 && s.starts_with('#'))
        .unwrap_or("#080B14");

    if let (Some(k), Some(r)) = (key.as_deref(), rev) {
        if k.is_empty() || k.len() > 128 {
            return Err("invalid wallpaper key".into());
        }
        match commands::wallpaper::resolve_stored_file(&app, k, r)? {
            Some(path) => {
                return run_native_io(
                    &app,
                    "setSystemWallpaper",
                    json!({
                        "filePath": path.to_string_lossy(),
                        "fit": fit_norm,
                        "baseColor": bg,
                        "target": target_norm,
                        "deleteAfter": false,
                    }),
                )
                .await;
            }
            None if image_base64.is_none() => {
                return Ok(json!({ "ok": false, "reason": "missing_file" }));
            }
            None => {}
        }
    }

    let raw_b64 = image_base64
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing wallpaper source".to_string())?;
    let payload = raw_b64
        .split_once(";base64,")
        .map(|(_, rest)| rest)
        .unwrap_or(raw_b64);
    if payload.len() > 16 * 1024 * 1024 {
        return Err("wallpaper payload exceeds limit".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .map_err(|_| "invalid base64 wallpaper payload".to_string())?;
    if bytes.is_empty() || bytes.len() > 12 * 1024 * 1024 {
        return Err("wallpaper decoded size out of bounds".into());
    }
    let cache_dir = paths::cache_dir(&app)?;
    paths::ensure_app_subdir(&cache_dir).map_err(|e| format!("cache mkdir: {e}"))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let staging = cache_dir.join(format!("sys-wp-{nonce}.img"));
    paths::write_atomic_confined(&staging, &bytes, false)?;

    run_native_io(
        &app,
        "setSystemWallpaper",
        json!({
            "filePath": staging.to_string_lossy(),
            "fit": fit_norm,
            "baseColor": bg,
            "target": target_norm,
            "deleteAfter": true,
        }),
    )
    .await
}

#[tauri::command]
async fn android_list_device_apps(
    app: AppHandle,
    webview: WebviewWindow,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "listDeviceApps", json!({})).await
}

#[tauri::command]
async fn android_launch_device_app(
    app: AppHandle,
    webview: WebviewWindow,
    package_name: String,
    activity_name: Option<String>,
) -> Result<Value, String> {
    require_local(&webview)?;
    let pkg = package_name.trim();
    if pkg.is_empty() || pkg.len() > 200 || !pkg.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_') {
        return Err("Invalid package name".to_string());
    }
    let act = activity_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(a) = act {
        if a.len() > 256 || !a.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '$') {
            return Err("Invalid activity name".to_string());
        }
    }
    run_native_io(
        &app,
        "launchDeviceApp",
        json!({ "packageName": pkg, "activityName": act }),
    )
    .await
}

#[tauri::command]
async fn android_list_device_notifications(
    app: AppHandle,
    webview: WebviewWindow,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "listDeviceNotifications", json!({})).await
}

#[tauri::command]
async fn android_cancel_device_notification(
    app: AppHandle,
    webview: WebviewWindow,
    key: String,
) -> Result<Value, String> {
    require_local(&webview)?;
    let k = key.trim();
    if k.is_empty() || k.len() > 512 {
        return Err("Invalid notification key".to_string());
    }
    run_native_io(&app, "cancelDeviceNotification", json!({ "key": k })).await
}

#[tauri::command]
async fn android_notification_listener_status(
    app: AppHandle,
    webview: WebviewWindow,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "notificationListenerStatus", json!({})).await
}

#[tauri::command]
async fn android_open_notification_settings(
    app: AppHandle,
    webview: WebviewWindow,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "openNotificationListenerSettings", json!({})).await
}

#[tauri::command]
async fn android_background_status(
    app: AppHandle,
    webview: WebviewWindow,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "backgroundStatus", json!({})).await
}

#[tauri::command]
async fn android_request_battery_unrestricted(
    app: AppHandle,
    webview: WebviewWindow,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "requestBatteryUnrestricted", json!({})).await
}

#[tauri::command]
async fn android_request_notifications(
    app: AppHandle,
    webview: WebviewWindow,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "requestNotifications", json!({})).await
}

#[tauri::command]
async fn android_open_app_settings(
    app: AppHandle,
    webview: WebviewWindow,
    target: Option<String>,
) -> Result<Value, String> {
    require_local(&webview)?;
    let t = match target
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("battery") => "battery",
        Some("notifications") => "notifications",
        _ => "app_info",
    };
    run_native_io(&app, "openAppSettings", json!({ "target": t })).await
}

#[tauri::command]
async fn android_bio_status(app: AppHandle, webview: WebviewWindow) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "bioStatus", json!({})).await
}

#[tauri::command]
async fn android_bio_seal(
    app: AppHandle,
    webview: WebviewWindow,
    secret_base64: String,
    title: Option<String>,
    subtitle: Option<String>,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(
        &app,
        "bioSeal",
        json!({
            "secretBase64": secret_base64,
            "title": title.unwrap_or_else(|| "Biometric unlock".into()),
            "subtitle": subtitle,
        }),
    )
    .await
}

#[tauri::command]
async fn android_bio_unseal(
    app: AppHandle,
    webview: WebviewWindow,
    iv_base64: String,
    ct_base64: String,
    title: Option<String>,
    subtitle: Option<String>,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(
        &app,
        "bioUnseal",
        json!({
            "ivBase64": iv_base64,
            "ctBase64": ct_base64,
            "title": title.unwrap_or_else(|| "Unlock".into()),
            "subtitle": subtitle,
        }),
    )
    .await
}

#[tauri::command]
async fn android_bio_clear(app: AppHandle, webview: WebviewWindow) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "bioClear", json!({})).await
}

#[tauri::command]
async fn android_share(
    app: AppHandle,
    webview: WebviewWindow,
    title: Option<String>,
    text: Option<String>,
    url: Option<String>,
    file_name: Option<String>,
    file_base64: Option<String>,
    mime: Option<String>,
) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(
        &app,
        "share",
        json!({
            "title": title,
            "text": text,
            "url": url,
            "fileName": file_name,
            "fileBase64": file_base64,
            "mime": mime,
        }),
    )
    .await
}

#[tauri::command]
async fn android_xmradar_status(app: AppHandle, webview: WebviewWindow) -> Result<Value, String> {
    require_local(&webview)?;
    run_native_io(&app, "xmradarAppStatus", json!({})).await
}

#[tauri::command]
async fn android_open_xmradar(
    app: AppHandle,
    webview: WebviewWindow,
    url: Option<String>,
) -> Result<Value, String> {
    require_local(&webview)?;
    let safe_url = match url {
        Some(raw) if !raw.trim().is_empty() => {
            let parsed: tauri::Url = raw.trim().parse().map_err(|e| format!("invalid url: {e}"))?;
            match parsed.host_str() {
                Some(host) if parsed.scheme() == "https" && is_x_host(host) => Some(parsed.to_string()),
                _ => return Err("XMRadar redirect only accepts https x.com URLs.".into()),
            }
        }
        _ => None,
    };
    run_native_io(&app, "openXmradarApp", json!({ "url": safe_url })).await
}

#[tauri::command]
async fn android_pin_shortcut(
    app: AppHandle,
    webview: WebviewWindow,
    app_id: String,
    label: String,
    icon_base64: Option<String>,
) -> Result<Value, String> {
    require_local(&webview)?;
    let clean = commands::config::sanitize_boot_app_id(&app_id)
        .ok_or_else(|| "Invalid app id".to_string())?;
    // Prefer the verified build-time per-app icon from the in-memory bundle slot.
    let bundle_icon = app
        .try_state::<std::sync::Arc<BundleSlot>>()
        .and_then(|s| s.get_timeout(std::time::Duration::from_secs(5)))
        .and_then(|b| {
            for suffix in ["maskable.png", "512.png", "192.png"] {
                let r = b.resolve(&format!("ros://localhost/m/{clean}-{suffix}"));
                if r.status == 200 && !r.body.is_empty() {
                    return Some(base64::engine::general_purpose::STANDARD.encode(&r.body));
                }
            }
            None
        });
    run_native_io(
        &app,
        "pinShortcut",
        json!({
            "appId": clean,
            "label": label,
            "iconBase64": bundle_icon.or(icon_base64),
        }),
    )
    .await
}

// ── Embedded Overlay Browser & External URL Commands ──

fn allow_onion_for_browser(app: &AppHandle, mode: Option<&str>) -> Result<bool, String> {
    let effective = mode
        .map(str::to_string)
        .unwrap_or_else(|| wallet::scanner::read_routing_mode(app));
    if effective == "tor" {
        if tor::socks_port() == 0 {
            return Err("Tor is enabled but still connecting — wait for Tor before opening Browser".into());
        }
        if !WS_TUNNELED.load(Ordering::SeqCst) {
            return Err("WebView proxy override is not active for Tor mode".into());
        }
        Ok(true)
    } else if effective == "custom" {
        let addr = wallet::scanner::read_proxy_address(app);
        let Some(norm) = normalize_webview_proxy(&addr) else {
            return Err("Custom routing is selected but no proxy address is configured".into());
        };
        if !WS_TUNNELED.load(Ordering::SeqCst) {
            return Err("WebView proxy override is not active for Custom mode".into());
        }
        Ok(norm.starts_with("socks5://"))
    } else {
        Ok(false)
    }
}

#[tauri::command]
async fn open_external_url(
    app: AppHandle,
    webview: WebviewWindow,
    url: String,
) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(&app, "openExternalUrl", json!({ "url": url })).await?;
    Ok(())
}

#[tauri::command]
async fn open_native_browser(
    app: AppHandle,
    webview: WebviewWindow,
    url: String,
    _mode: Option<String>,
    _proxy: Option<String>,
) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(&app, "openBrowser", json!({ "url": url })).await?;
    Ok(())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn browser_embed_open(
    app: AppHandle,
    webview: WebviewWindow,
    url: String,
    mode: Option<String>,
    _proxy: Option<String>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    bg: Option<String>,
    zoom: Option<f64>,
    tab_id: Option<String>,
) -> Result<bool, String> {
    require_local(&webview)?;
    let allow_onion = allow_onion_for_browser(&app, mode.as_deref())?;
    run_native_io(
        &app,
        "embedOpen",
        json!({
            "url": url,
            "x": x,
            "y": y,
            "w": w,
            "h": h,
            "bg": bg,
            "zoom": zoom,
            "allowOnion": allow_onion,
            "tabId": tab_id,
        }),
    )
    .await?;
    Ok(true)
}

#[tauri::command]
async fn browser_embed_bounds(
    app: AppHandle,
    webview: WebviewWindow,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    tab_id: Option<String>,
) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(
        &app,
        "embedBounds",
        json!({ "x": x, "y": y, "w": w, "h": h, "tabId": tab_id }),
    )
    .await?;
    Ok(())
}

#[tauri::command]
async fn browser_embed_navigate(
    app: AppHandle,
    webview: WebviewWindow,
    url: String,
    tab_id: Option<String>,
) -> Result<(), String> {
    require_local(&webview)?;
    let allow_onion = allow_onion_for_browser(&app, None)?;
    run_native_io(
        &app,
        "embedNavigate",
        json!({ "url": url, "allowOnion": allow_onion, "tabId": tab_id }),
    )
    .await?;
    Ok(())
}

#[tauri::command]
async fn browser_embed_visible(
    app: AppHandle,
    webview: WebviewWindow,
    visible: bool,
    tab_id: Option<String>,
) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(&app, "embedVisible", json!({ "visible": visible, "tabId": tab_id })).await?;
    Ok(())
}

#[tauri::command]
async fn browser_embed_zoom(
    app: AppHandle,
    webview: WebviewWindow,
    zoom: f64,
    tab_id: Option<String>,
) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(&app, "embedZoom", json!({ "zoom": zoom, "tabId": tab_id })).await?;
    Ok(())
}

#[tauri::command]
async fn browser_embed_history(
    app: AppHandle,
    webview: WebviewWindow,
    direction: Option<String>,
    action: Option<String>,
    tab_id: Option<String>,
) -> Result<bool, String> {
    require_local(&webview)?;
    let act = direction
        .or(action)
        .ok_or_else(|| "missing history direction".to_string())?;
    if !matches!(act.as_str(), "back" | "forward" | "reload") {
        return Err("unknown history direction".into());
    }
    let _ = allow_onion_for_browser(&app, None)?;
    let res = run_native_io(&app, "embedHistory", json!({ "action": act, "tabId": tab_id })).await?;
    Ok(res["navigated"].as_bool().unwrap_or(false))
}

#[tauri::command]
async fn browser_embed_stop(
    app: AppHandle,
    webview: WebviewWindow,
    tab_id: Option<String>,
) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(&app, "embedStop", json!({ "tabId": tab_id })).await?;
    Ok(())
}

#[tauri::command]
async fn browser_embed_find(
    app: AppHandle,
    webview: WebviewWindow,
    query: String,
    backwards: Option<bool>,
    tab_id: Option<String>,
) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(
        &app,
        "embedFind",
        json!({ "query": query, "backwards": backwards.unwrap_or(false), "tabId": tab_id }),
    )
    .await?;
    Ok(())
}

#[tauri::command]
async fn browser_embed_clear_data(app: AppHandle, webview: WebviewWindow) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(&app, "embedClearData", json!({})).await?;
    Ok(())
}

#[tauri::command]
async fn browser_embed_close(
    app: AppHandle,
    webview: WebviewWindow,
    tab_id: Option<String>,
) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(&app, "embedClose", json!({ "tabId": tab_id })).await?;
    Ok(())
}

#[tauri::command]
async fn browser_embed_deliver_xmr402(_txid: String, _proof: String) -> Result<(), String> {
    Err("Embedded XMR402 auto-delivery is not yet supported on Android — copy the proof manually".into())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn browser_embed_ext_configure(
    webview: WebviewWindow,
    _enabled: bool,
    _manifest_json: Option<String>,
    _ext_base_url: Option<String>,
    _x_main_script: Option<String>,
    _isolated_script: Option<String>,
    _content_css: Option<String>,
    _context_menus_json: Option<String>,
) -> Result<bool, String> {
    require_local(&webview)?;
    Ok(false)
}

#[tauri::command]
async fn browser_embed_ext_send(
    webview: WebviewWindow,
    _tab_id: Option<String>,
    _message: String,
) -> Result<bool, String> {
    require_local(&webview)?;
    Ok(false)
}

// ── Built-in X App Overlay Commands (with XMRadar document-start script + bridge) ──

fn is_x_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h == "x.com" || h == "twitter.com" || h.ends_with(".x.com") || h.ends_with(".twitter.com")
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn xapp_open(
    app: AppHandle,
    webview: WebviewWindow,
    url: String,
    script: Option<String>,
    mode: Option<String>,
    _proxy: Option<String>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    bg: Option<String>,
    zoom: Option<f64>,
) -> Result<(), String> {
    require_local(&webview)?;
    let parsed: tauri::Url = url.parse().map_err(|e| format!("invalid url: {e}"))?;
    match parsed.host_str() {
        Some(host) if parsed.scheme() == "https" && is_x_host(host) => {}
        _ => return Err("The X app only opens x.com.".into()),
    }
    let _ = allow_onion_for_browser(&app, mode.as_deref())?;
    run_native_io(
        &app,
        "xappOpen",
        json!({
            "url": parsed.to_string(),
            "script": script,
            "x": x,
            "y": y,
            "w": w,
            "h": h,
            "bg": bg,
            "zoom": zoom,
        }),
    )
    .await?;
    Ok(())
}

#[tauri::command]
async fn xapp_bounds(
    app: AppHandle,
    webview: WebviewWindow,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(&app, "xappBounds", json!({ "x": x, "y": y, "w": w, "h": h })).await?;
    Ok(())
}

#[tauri::command]
async fn xapp_navigate(
    app: AppHandle,
    webview: WebviewWindow,
    url: String,
) -> Result<(), String> {
    require_local(&webview)?;
    let parsed: tauri::Url = url.parse().map_err(|e| format!("invalid url: {e}"))?;
    match parsed.host_str() {
        Some(host) if parsed.scheme() == "https" && is_x_host(host) => {}
        _ => return Err("The X app only opens x.com.".into()),
    }
    let _ = allow_onion_for_browser(&app, None)?;
    run_native_io(&app, "xappNavigate", json!({ "url": parsed.to_string() })).await?;
    Ok(())
}

#[tauri::command]
async fn xapp_visible(
    app: AppHandle,
    webview: WebviewWindow,
    visible: bool,
) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(&app, "xappVisible", json!({ "visible": visible })).await?;
    Ok(())
}

#[tauri::command]
async fn xapp_zoom(
    app: AppHandle,
    webview: WebviewWindow,
    zoom: f64,
) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(&app, "xappZoom", json!({ "zoom": zoom })).await?;
    Ok(())
}

#[tauri::command]
async fn xapp_history(
    app: AppHandle,
    webview: WebviewWindow,
    action: String,
) -> Result<(), String> {
    require_local(&webview)?;
    if !matches!(action.as_str(), "reload" | "back" | "forward") {
        return Err("unknown history action".into());
    }
    let _ = allow_onion_for_browser(&app, None)?;
    run_native_io(&app, "xappHistory", json!({ "action": action })).await?;
    Ok(())
}

#[tauri::command]
async fn xapp_close(app: AppHandle, webview: WebviewWindow) -> Result<(), String> {
    require_local(&webview)?;
    run_native_io(&app, "xappClose", json!({})).await?;
    Ok(())
}

#[tauri::command]
async fn xapp_push(
    app: AppHandle,
    webview: WebviewWindow,
    state: String,
) -> Result<(), String> {
    require_local(&webview)?;
    if state.len() > 64 * 1024 {
        return Err("state too large".into());
    }
    let v: Value = serde_json::from_str(&state).map_err(|_| "state isn't JSON")?;
    if !v.is_object() {
        return Err("state must be an object".into());
    }
    let lit = serde_json::to_string(&state).map_err(|e| e.to_string())?;
    let js = format!("window.dispatchEvent(new CustomEvent('xmradar:state',{{detail:JSON.parse({lit})}}))");
    run_native_io(&app, "xappEval", json!({ "js": js })).await?;
    Ok(())
}

#[tauri::command]
async fn xapp_bridge_reply(
    app: AppHandle,
    webview: WebviewWindow,
    id: u64,
    answer: String,
) -> Result<(), String> {
    require_local(&webview)?;
    let safe_answer = if answer.len() > 64 * 1024 {
        r#"{"ok":false,"error":"answer too large"}"#.to_string()
    } else {
        answer
    };
    let lit = serde_json::to_string(&safe_answer).map_err(|e| e.to_string())?;
    let js = format!("window.__ripleyXBridgeDeliver && window.__ripleyXBridgeDeliver({id}, {lit})");
    run_native_io(&app, "xappEval", json!({ "js": js })).await?;
    Ok(())
}

// ── Desktop-Only Feature Stubs (honest structured degradation) ──

#[tauri::command]
fn vpn_status() -> Value {
    json!({
        "supported": false,
        "connected": false,
        "phase": "unsupported",
        "reason": "Host-wide Android VpnService is planned for Phase 2"
    })
}

#[tauri::command]
fn vpn_open_window() -> Result<(), String> {
    Err("Host VPN panel is not available on Android yet".into())
}

#[tauri::command]
fn vpn_set_locale(_locale: String) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn agent_gateway_status() -> Value {
    json!({
        "enabled": false,
        "running": false,
        "supported": false,
        "available": false,
        "reason": "Agent HTTP gateway is desktop-only",
        "port": 0,
        "apiKeyMasked": "UNAVAILABLE",
        "boundGrantId": null,
        "accountIndex": 0,
        "address": null,
        "walletId": null,
        "walletName": null
    })
}

#[tauri::command]
fn agent_gateway_set_config(_patch: Value) -> Result<Value, String> {
    Err("Agent HTTP gateway is desktop-only".into())
}

#[tauri::command]
fn agent_gateway_rotate_key() -> Result<Value, String> {
    Err("Agent HTTP gateway is desktop-only".into())
}

#[tauri::command]
fn local_ai_status(model_id: Option<String>) -> Value {
    json!({
        "modelId": model_id,
        "installed": false,
        "loaded": false,
        "bytes": 0,
        "downloadedBytes": 0,
        "downloading": false,
        "runtime": "Native llama.cpp is desktop-only — use BYOK or WebLLM",
        "accelerated": false,
        "supported": false
    })
}

#[tauri::command]
fn local_ai_download(_model_id: String, _allow_clearnet: Option<bool>) -> Result<Value, String> {
    Err("Native Local AI is not enabled on Android".into())
}

#[tauri::command]
fn local_ai_load(_model_id: String) -> Result<(), String> {
    Err("Native Local AI is not enabled on Android".into())
}

#[tauri::command]
fn local_ai_complete(_model_id: String, _messages: Value, _max_tokens: Option<u32>) -> Result<Value, String> {
    Err("Native Local AI is not enabled on Android".into())
}

#[tauri::command]
fn local_ai_remove(_model_id: String) -> Result<(), String> {
    Err("Native Local AI is not enabled on Android".into())
}

#[tauri::command]
fn local_ai_clear_all() -> Result<(), String> {
    Ok(())
}

fn load_android_bundle(app: &AppHandle) -> Result<updater::protocol::RosBundle, String> {
    // In debug builds embedding local `ripley-os/dist` (`DEBUG_LOCAL_UI`), always boot
    // that verified build-time archive; in release builds, prefer staged signed OTA first.
    if !DEBUG_LOCAL_UI {
        if let Some(bundle) = updater::load_bundle_at_launch(app) {
            return Ok(bundle);
        }
    }
    if !updater::ota::verify_archive_hash(ARCHIVE, ARCHIVE_EXPECTED_HASH) {
        return Err("Bundled ROS archive hash mismatch".into());
    }
    updater::protocol::RosBundle::from_archive(ARCHIVE)
}

/// Deferred holder for the verified ROS bundle.
///
/// Unpacking the ~19 MB `.tar.zst` into a ~49 MB in-memory map is CPU-bound and used to
/// run synchronously inside `setup` on the main thread *before* the WebView window was
/// even created — so the whole cold-start black-screen window included that unpack. The
/// slot lets `setup` build the WebView immediately, spawn the unpack on a background
/// thread, and have the `ros://` handler wait (bounded) for the bundle to land. On the
/// common path the first request arrives after unpack finished, so the wait is a no-op.
struct BundleSlot {
    inner: Mutex<Option<Arc<updater::protocol::RosBundle>>>,
    cv: Condvar,
}

impl BundleSlot {
    fn new() -> Self {
        Self {
            inner: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    /// Publish the bundle and wake any waiter.
    fn set(&self, bundle: updater::protocol::RosBundle) {
        let mut g = self.inner.lock().unwrap();
        *g = Some(Arc::new(bundle));
        self.cv.notify_all();
    }

    /// Wait up to `timeout` for the bundle; returns a clone of the `Arc` when ready.
    fn get_timeout(&self, timeout: std::time::Duration) -> Option<Arc<updater::protocol::RosBundle>> {
        let g = self.inner.lock().unwrap();
        if g.is_some() {
            return g.clone();
        }
        let (g, _) = self
            .cv
            .wait_timeout(g, timeout)
            .unwrap_or_else(|e| e.into_inner());
        g.clone()
    }
}

/// Vite emits content-hashed filenames under `/assets/` (`index-<hash>.js`,
/// `bootstrap-<hash>.css`), so a URL's bytes never change for a given build. Letting the
/// WebView keep them — with their V8 code cache — avoids re-downloading and re-parsing the
/// ~10 MB first-screen bundle on every cold start. Everything else (the HTML entry, the boot
/// shim, SPA fallback, PWA manifests) stays `no-store` so an OTA is picked up immediately
/// and no stale shell is ever served.
fn cache_control_for(path: &str) -> &'static str {
    let is_hashed_asset = path
        .strip_prefix("/assets/")
        .and_then(|rest| rest.rsplit('/').next())
        .is_some_and(|name| name.contains('.'));
    if is_hashed_asset {
        "public, max-age=31536000, immutable"
    } else {
        "no-store"
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();

    tauri::Builder::default()
        .plugin(io_plugin())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .register_uri_scheme_protocol("ros", |ctx, request| {
            let uri = request.uri().to_string();
            let path = uri
                .parse::<tauri::Url>()
                .ok()
                .map(|u| u.path().to_string())
                .unwrap_or_default();
            let (mime, body, status) = match path.as_str() {
                "/__android_boot.js" => {
                    let active_icon = commands::config::read_effective_launcher_icon(ctx.app_handle());
                    let prefix = format!(
                        "window.__ROS_ANDROID_ICON__={};\n",
                        serde_json::to_string(&active_icon).unwrap_or_else(|_| "\"default\"".into())
                    );
                    let mut script = prefix.into_bytes();
                    script.extend_from_slice(include_bytes!("android/boot.js"));
                    ("text/javascript", bytes::Bytes::from(script), 200)
                }
                _ => {
                    let r = ctx
                        .app_handle()
                        .state::<std::sync::Arc<BundleSlot>>()
                        .get_timeout(std::time::Duration::from_secs(30))
                        .map(|b| b.resolve(&uri))
                        .unwrap_or_else(|| updater::protocol::RosResponse {
                            status: 503,
                            content_type: "text/plain",
                            body: bytes::Bytes::from_static(b"bundle not ready"),
                        });
                    let mut body = r.body;
                    if r.content_type == "text/html" {
                        let mut text = String::from_utf8_lossy(&body).into_owned();
                        // Ensure meta-CSP also permits https://asset.localhost & https://ipc.localhost
                        // (use_https_scheme(true) on Android) even if an older OTA HTML only listed http://.
                        if !text.contains("https://asset.localhost") {
                            text = text.replace(
                                "http://asset.localhost",
                                "http://asset.localhost https://asset.localhost",
                            );
                        }
                        if !text.contains("https://ipc.localhost") {
                            text = text.replace(
                                "http://ipc.localhost",
                                "http://ipc.localhost https://ipc.localhost",
                            );
                        }
                        // Inject the capability probe / boot shim as the FIRST thing in
                        // <head>, before any module script, so that on a WebView below the
                        // supported floor it can replace the unmounted black/skeleton root
                        // with a readable "WebView too old" screen (see android/boot.js).
                        // The meta tag records the documented minimum (Chromium/WebView 73+).
                        let inject = "<meta name=\"ros-webview-min\" content=\"73\">\
                                      <script src=\"/__android_boot.js\"></script>";
                        if text.contains("<head>") {
                            text = text.replacen("<head>", &format!("<head>{inject}"), 1);
                        } else {
                            text = text.replacen("</head>", &format!("{inject}</head>"), 1);
                        }
                        body = bytes::Bytes::from(text.into_bytes());
                    }
                    (r.content_type, body, r.status)
                }
            };
            let cache_control = cache_control_for(&path);
            let csp = if path.trim_start_matches('/').starts_with("extensions/") {
                MOBILE_EXT_CSP
            } else {
                MOBILE_CSP
            };
            tauri::http::Response::builder()
                .status(status)
                .header("Content-Type", mime)
                .header("Content-Security-Policy", csp)
                .header("Cache-Control", cache_control)
                .body(body.to_vec())
                .unwrap()
        })
        .setup(|app| {
            let _ = ANDROID_APP.set(app.handle().clone());

            // 1. Load verified ROS bundle (staged signed OTA or build-time fallback) OFF the
            //    main thread so the WebView window is created without waiting for the ~19 MB
            //    tar.zst unpack. The `ros://` handler waits (bounded) on the slot instead.
            let slot = std::sync::Arc::new(BundleSlot::new());
            app.manage(slot.clone());
            let bundle_boot = app.handle().clone();
            std::thread::spawn(move || match load_android_bundle(&bundle_boot) {
                Ok(bundle) => slot.set(bundle),
                Err(e) => eprintln!("android: bundle load failed: {e}"),
            });

            // 2. Initialize full pure-Rust Monero Wallet, Arti Tor, and Multi-Wallet SyncPool.
            let wallet_state = wallet::WalletState::new(app.handle().clone())?;
            app.manage(wallet_state);
            app.manage(tor::TorState::new());
            app.manage(wallet::SyncPool::new());

            // 3. Apply initial WebView ProxyController policy (fail-closed sink when mode=tor
            // before Arti finishes bootstrapping) and sync launcher icon before loading ROS.
            android_sync_proxy(app.handle());
            let icon_boot = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                android_sync_launcher_icon(&icon_boot).await;
            });

            // 4. Bootstrap Arti Tor in background unless custom SOCKS5 mode is selected.
            let tor_boot = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if wallet::scanner::read_routing_mode(&tor_boot) == "custom" {
                    return;
                }
                let _ = wallet::scanner::ensure_tor(&tor_boot).await;
            });

            // 5. Initialize cache device key & optional Watch Sync boot.
            let watch_boot = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                wallet::device_key::init_file_key(&watch_boot);
                if wallet::scanner::read_config_bool(&watch_boot, "watchSync")
                    && wallet::device_key::ensure_watch_key(&watch_boot).await
                {
                    let data_dir = watch_boot
                        .path()
                        .app_data_dir()
                        .unwrap_or_else(|_| std::path::PathBuf::from("."));
                    let ids = wallet::storage::list_watch_ids(&data_dir);
                    if !ids.is_empty() {
                        let pool = watch_boot.state::<wallet::SyncPool>();
                        for id in ids {
                            if let Some(vp) = wallet::storage::load_watch(&data_dir, &id) {
                                pool.start(&watch_boot, id, vp, 0).await;
                            }
                        }
                    }
                }
            });

            // 6. Stage signed OTA ROS updates in background (release builds; takes effect on next launch).
            if !DEBUG_LOCAL_UI {
                let ota_boot = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let r = updater::wait_for_network_then_check(&ota_boot).await;
                    if let Some(e) = &r.error {
                        log::warn!("[ota] boot update check failed: {e}");
                    } else if r.updated {
                        log::info!(
                            "[ota] staged RipleyOS v{} — applies next launch",
                            r.version.unwrap_or_default()
                        );
                    }
                });
            }

            // 7. Determine boot path: pinned SOLO shortcut > configured `bootApp` > Desktop (`/`).
            let solo_target = PENDING_SOLO_BOOT
                .lock()
                .ok()
                .and_then(|mut s| s.take())
                .or_else(|| commands::config::read_boot_app(app.handle()));
            let boot_url = match solo_target {
                Some(app_id) => format!("ros://localhost/{app_id}"),
                None => "ros://localhost/index.html".to_string(),
            };

            let logical = app
                .primary_monitor()
                .ok()
                .flatten()
                .map(|m| {
                    let s = m.size();
                    let f = m.scale_factor();
                    (s.width as f64 / f, s.height as f64 / f)
                })
                .unwrap_or((412.0, 915.0));

            tauri::WebviewWindowBuilder::new(
                app,
                "ros-android",
                tauri::WebviewUrl::CustomProtocol(boot_url.parse()?),
            )
            .use_https_scheme(true)
            .inner_size(logical.0, logical.1)
            .on_navigation(|url| local_url(url))
            .build()?;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // Android host & SOLO native commands
            android_runtime_status,
            android_renderer_ready,
            android_clipboard_read,
            android_clipboard_write,
            android_save_export,
            android_pin_shortcut,
            android_set_secure_screen,
            android_set_system_bars,
            android_set_immersive_status_bar,
            android_device_status,
            android_list_app_icons,
            android_set_app_icon,
            android_home_launcher_status,
            android_set_home_launcher,
            android_open_settings,
            android_set_lock_screen_prefs,
            android_dismiss_keyguard,
            android_set_system_wallpaper,
            android_list_device_apps,
            android_launch_device_app,
            android_list_device_notifications,
            android_cancel_device_notification,
            android_notification_listener_status,
            android_open_notification_settings,
            android_background_status,
            android_request_battery_unrestricted,
            android_request_notifications,
            android_open_app_settings,
            android_bio_status,
            android_bio_seal,
            android_bio_unseal,
            android_bio_clear,
            android_share,
            android_xmradar_status,
            android_open_xmradar,
            commands::migration::migration_export_bundle,
            commands::migration::migration_inspect_bundle,
            commands::migration::migration_import_bundle,
            commands::migration::migration_lan_start,
            commands::migration::migration_lan_stop,
            commands::migration::migration_lan_fetch,
            commands::migration::migration_lan_apply,
            commands::duress::duress_wipe_all,
            app_version,
            // Monero wallet lifecycle, accounts, addresses, proofs, transfers, cold signing
            commands::wallet::create_wallet,
            commands::wallet::open_wallet,
            commands::wallet::close_wallet,
            commands::wallet::get_mnemonic,
            commands::wallet::get_wallet_keys,
            commands::wallet::get_accounts,
            commands::wallet::create_account,
            commands::wallet::rename_account,
            commands::wallet::get_balance,
            commands::wallet::get_height,
            commands::wallet::get_subaddresses,
            commands::wallet::find_address_owner,
            commands::wallet::create_subaddress,
            commands::wallet::set_subaddress_label,
            commands::wallet::estimate_fees,
            commands::wallet::prepare_transfer,
            commands::wallet::relay_transfer,
            commands::wallet::sweep_all,
            commands::wallet::sweep_single,
            commands::wallet::reselect_node,
            commands::wallet::get_transactions,
            commands::wallet::get_outputs,
            commands::wallet::get_tx_key,
            commands::wallet::get_tx_proof,
            commands::wallet::sign_message,
            commands::wallet::check_tx_key,
            commands::wallet::check_tx_proof,
            commands::wallet::get_sync_status,
            commands::wallet::refresh,
            commands::wallet::set_vigil_hot,
            commands::wallet::verify_password,
            commands::wallet::change_wallet_password,
            commands::wallet::rescan,
            commands::wallet::import_watch_only,
            commands::wallet::export_watch_only,
            commands::wallet::export_unsigned_transfer,
            commands::wallet::sign_offline_transfer,
            commands::wallet::import_signed_transfer,
            commands::wallet::inspect_seed,
            commands::wallet::import_view_only,
            // Identities
            commands::identity::get_identities,
            commands::identity::save_identities,
            commands::identity::switch_identity,
            commands::identity::delete_identity,
            // Autonomous Transfer Grants
            commands::transfer_grant::arm_transfer_grant,
            commands::transfer_grant::relay_transfer_grant,
            commands::transfer_grant::revoke_transfer_grant,
            commands::transfer_grant::revoke_all_transfer_grants,
            commands::transfer_grant::transfer_grant_status,
            // Tor
            commands::tor::get_tor_status,
            commands::tor::tor_circuit,
            commands::tor::restart_tor,
            // Config & Signed OTA
            commands::config::get_config,
            commands::config::save_config,
            commands::config::save_config_and_reload,
            commands::config::watch_sync_set,
            updater::check_ros_update,
            updater::ros_channel_status,
            // Persistence: Disk KV, Wallpapers, XMR402
            commands::ros_kv::ros_kv_load,
            commands::ros_kv::ros_kv_set,
            commands::ros_kv::ros_kv_remove,
            commands::ros_kv::ros_kv_clear,
            commands::wallpaper::wallpaper_save,
            commands::wallpaper::wallpaper_url,
            commands::wallpaper::wallpaper_clear,
            commands::kvstore::save_xmr402_payment,
            commands::kvstore::get_xmr402_payment,
            commands::kvstore::get_all_xmr402_payments,
            // Network: CORS-free fetch, web reader, OpenAlias DoH
            android_net::ros_native_fetch,
            android_net::ros_native_fetch_bytes,
            android_net::agent_web_read,
            android_net::resolve_openalias,
            // Embedded Overlay Browser & External URL
            open_external_url,
            open_native_browser,
            browser_embed_open,
            browser_embed_bounds,
            browser_embed_navigate,
            browser_embed_visible,
            browser_embed_zoom,
            browser_embed_history,
            browser_embed_stop,
            browser_embed_find,
            browser_embed_clear_data,
            browser_embed_close,
            browser_embed_deliver_xmr402,
            browser_embed_ext_configure,
            browser_embed_ext_send,
            // Built-in X App Overlay & XMRadar Bridge
            xapp_open,
            xapp_bounds,
            xapp_navigate,
            xapp_visible,
            xapp_zoom,
            xapp_history,
            xapp_close,
            xapp_push,
            xapp_bridge_reply,
            // Honest stubs for desktop-only features
            vpn_status,
            vpn_open_window,
            vpn_set_locale,
            agent_gateway_status,
            agent_gateway_set_config,
            agent_gateway_rotate_key,
            local_ai_status,
            local_ai_download,
            local_ai_load,
            local_ai_complete,
            local_ai_remove,
            local_ai_clear_all,
        ])
        .run(tauri::generate_context!())
        .expect("Ripley Terminal Android startup failed");
}
