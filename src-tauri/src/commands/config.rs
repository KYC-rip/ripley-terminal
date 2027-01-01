use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::wallet::{BlockScanner, WalletState};

#[cfg(target_os = "android")]
pub(crate) type CallerWebview = tauri::WebviewWindow;
#[cfg(not(target_os = "android"))]
pub(crate) type CallerWebview = tauri::Webview;

/// Pure URL check: true iff `url` is a trusted local application origin (NEVER
/// `https://app.ros.rip` or any remote HTTP(S) host, and never with credentials).
pub(crate) fn is_trusted_local_url(url: &tauri::Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let scheme = url.scheme();
    let host = url.host_str().unwrap_or("");
    let port = url.port();

    #[cfg(target_os = "android")]
    {
        crate::android_policy::trusted_location(scheme, host, port, false)
    }
    #[cfg(not(target_os = "android"))]
    {
        let local_custom = port.is_none()
            && ((scheme == "ros" && matches!(host, "local" | "localhost"))
                || (scheme == "tauri" && host == "localhost")
                || (matches!(scheme, "http" | "https")
                    && matches!(host, "tauri.localhost" | "ros.localhost")));
        #[cfg(debug_assertions)]
        let dev_local =
            scheme == "http" && matches!(host, "localhost" | "127.0.0.1" | "[::1]");
        #[cfg(not(debug_assertions))]
        let dev_local = false;
        local_custom || dev_local
    }
}

/// Verify BOTH the webview label AND that its current URL is a trusted local origin.
pub(crate) fn is_trusted_local_webview(webview: &CallerWebview) -> bool {
    #[cfg(target_os = "android")]
    {
        crate::require_local(webview).is_ok()
    }
    #[cfg(not(target_os = "android"))]
    {
        matches!(webview.label(), "main" | "ros")
            && webview
                .url()
                .ok()
                .is_some_and(|u| is_trusted_local_url(&u))
    }
}

/// Pure URL check for `save_config` routing changes: accepts trusted local origins AND the
/// pinned primary `https://app.ros.rip` host used when `ros_source == "beta"` (never arbitrary
/// remote origins, credentials, or non-standard ports). Any downgrade off Tor or proxy change
/// is STILL gated behind the unspoofable OS-native `confirm_native_dialog`.
pub(crate) fn is_authorized_routing_url(url: &tauri::Url) -> bool {
    if is_trusted_local_url(url) {
        return true;
    }
    url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.scheme() == "https"
        && url.host_str() == Some("app.ros.rip")
}

pub(crate) fn is_authorized_routing_webview(webview: &CallerWebview) -> bool {
    #[cfg(target_os = "android")]
    {
        crate::require_local(webview).is_ok()
    }
    #[cfg(not(target_os = "android"))]
    {
        matches!(webview.label(), "main" | "ros")
            && webview
                .url()
                .ok()
                .is_some_and(|u| is_authorized_routing_url(&u))
    }
}

pub(crate) fn require_trusted_local_webview(
    webview: &CallerWebview,
    context: &str,
) -> Result<(), String> {
    if is_trusted_local_webview(webview) {
        Ok(())
    } else {
        Err(format!(
            "{context} is only allowed from a trusted local RipleyOS window"
        ))
    }
}

/// Mandatory OS-level user confirmation gate that renderer JavaScript cannot spoof
/// or bypass. Runs on a blocking worker thread so the async executor is never stalled.
pub(crate) async fn confirm_native_dialog(
    app: &AppHandle,
    title: &str,
    message: &str,
    approve_label: &str,
) -> Result<(), String> {
    let handle = app.clone();
    let title_s = title.to_string();
    let msg_s = message.to_string();
    let approve_s = approve_label.to_string();
    let cancel_err = format!("{title} cancelled");
    let approved = tauri::async_runtime::spawn_blocking(move || {
        handle
            .dialog()
            .message(msg_s)
            .title(title_s)
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                approve_s,
                "Cancel".into(),
            ))
            .blocking_show()
    })
    .await
    .map_err(|_| "confirmation dialog worker failed".to_string())?;

    if approved {
        Ok(())
    } else {
        Err(cancel_err)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoutingChange {
    pub prev_mode: String,
    pub next_mode: String,
    pub prev_proxy: String,
    pub next_proxy: String,
    pub mode_changed: bool,
    pub proxy_changed: bool,
}

impl RoutingChange {
    pub fn any_changed(&self) -> bool {
        self.mode_changed || self.proxy_changed
    }

    /// True when the change leaves Tor (e.g. `tor` -> `clearnet`/`custom`), switches
    /// between non-Tor modes, or alters `systemProxyAddress`.
    pub fn requires_local_confirmation(&self) -> bool {
        (self.mode_changed && self.next_mode != "tor") || self.proxy_changed
    }
}

pub(crate) fn validate_system_proxy_address(raw: &str) -> Result<(), String> {
    if raw.chars().any(|c| c.is_control()) {
        return Err("Invalid systemProxyAddress format".into());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.len() > 256 || trimmed.chars().any(|c| c.is_whitespace()) {
        return Err("Invalid systemProxyAddress format".into());
    }
    if let Some((scheme, _)) = trimmed.split_once("://") {
        let s = scheme.to_ascii_lowercase();
        if !matches!(s.as_str(), "socks5" | "socks5h" | "http" | "https") {
            return Err(format!("Unsupported proxy scheme: {scheme}"));
        }
    }
    Ok(())
}

pub(crate) fn detect_routing_change(
    on_disk: Option<&serde_json::Value>,
    incoming: &serde_json::Value,
) -> Result<RoutingChange, String> {
    let prev_mode = on_disk
        .and_then(|v| v.get("routingMode"))
        .and_then(|v| v.as_str())
        .unwrap_or("tor")
        .to_string();
    let next_mode = match incoming.get("routingMode") {
        Some(v) => v
            .as_str()
            .ok_or_else(|| "routingMode must be a string".to_string())?
            .to_string(),
        None => prev_mode.clone(),
    };
    if !crate::wallet::scanner::known_routing_mode(&next_mode) {
        return Err(format!(
            "Unknown routingMode {next_mode:?}; refusing to persist a fail-open network mode"
        ));
    }

    let prev_proxy = on_disk
        .and_then(|v| v.get("systemProxyAddress"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let next_proxy = match incoming.get("systemProxyAddress") {
        Some(v) if !v.is_null() => {
            let s_raw = v
                .as_str()
                .ok_or_else(|| "systemProxyAddress must be a string".to_string())?;
            validate_system_proxy_address(s_raw)?;
            s_raw.trim().to_string()
        }
        Some(_) => String::new(),
        None => prev_proxy.clone(),
    };

    let mode_changed = next_mode != prev_mode;
    let proxy_changed = next_proxy != prev_proxy;
    Ok(RoutingChange {
        prev_mode,
        next_mode,
        prev_proxy,
        next_proxy,
        mode_changed,
        proxy_changed,
    })
}

fn config_path(app: &AppHandle) -> Result<PathBuf, String> {
    crate::paths::data_dir(app).map(|d| d.join("config.json"))
}

/// Side file for the skin background data URL — kept out of config.json so the
/// (frequently-rewritten) config stays small even with a multi-MB image.
fn skin_bg_path(app: &AppHandle) -> Result<PathBuf, String> {
    crate::paths::data_dir(app).map(|d| d.join("skin_bg.b64"))
}

/// Enforce Portable Mode config invariants:
/// - `watchSync` is ALWAYS forced `false` (requires host OS keychain)
/// - read-only runtime status keys (`portable`, `dataDir`) are stripped before
///   persistence so they never pollute `config.json`.
pub(crate) fn normalize_portable_config(config: &mut serde_json::Value, portable: bool) {
    if let Some(obj) = config.as_object_mut() {
        obj.remove("portable");
        obj.remove("dataDir");
        if portable {
            obj.insert("watchSync".to_string(), serde_json::Value::Bool(false));
        }
    }
}

/// Preserve on-disk `"agent_config"` inside full-config writers (`save_config` /
/// `save_config_only`) even if the renderer submitted a stale or injected value —
/// `agent::gateway::persist_config` is the sole authoritative writer of `"agent_config"`.
/// Unconditionally strips any renderer-supplied `"agent_config"` first, and restores
/// ONLY the authoritative on-disk `"agent_config"` (if present). Rejects non-object JSON.
pub(crate) fn merge_preserved_agent_config(
    incoming: &mut serde_json::Value,
    on_disk: Option<&serde_json::Value>,
) -> Result<(), String> {
    let dst = incoming
        .as_object_mut()
        .ok_or_else(|| "Config payload must be a JSON object".to_string())?;
    dst.remove("agent_config");
    if let Some(agent_cfg) = on_disk.and_then(|v| v.get("agent_config")) {
        dst.insert("agent_config".to_string(), agent_cfg.clone());
    }
    Ok(())
}

/// Read existing `config.json` for RMW operations:
/// - Missing file (`NotFound`) → `Ok(None)`.
/// - Portable Mode: fail closed on ANY confinement/symlink/I/O/JSON parse error so
///   `agent_config` can never be silently dropped.
/// - Standard Mode: recover legacy malformed/non-object JSON (matching `get_config`
///   defaults) while still propagating genuine I/O read errors.
fn read_existing_config_object(path: &Path) -> Result<Option<serde_json::Value>, String> {
    match crate::paths::read_confined_to_string_optional(path)? {
        None => Ok(None),
        Some(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(val) if val.is_object() => Ok(Some(val)),
            Ok(_) if !crate::paths::is_portable() => {
                log::warn!("Legacy non-object config.json in standard mode — recovering on save");
                Ok(None)
            }
            Err(e) if !crate::paths::is_portable() => {
                log::warn!("Legacy malformed config.json in standard mode ({e}) — recovering on save");
                Ok(None)
            }
            Ok(_) => Err("Existing config.json is not a JSON object".into()),
            Err(e) => Err(format!("Existing config.json is invalid JSON: {e}")),
        },
    }
}

#[tauri::command]
pub async fn get_config(app: AppHandle) -> Result<serde_json::Value, String> {
    let data_dir = crate::paths::data_dir(&app)?;
    let path = data_dir.join("config.json");
    let mut config = match crate::paths::read_confined_to_string(&path) {
        // Merge the stored config OVER the defaults so configs written before a
        // new key existed (e.g. `shortcuts`) get backfilled — otherwise the
        // Settings UI shows empty sections for keys the old file never had.
        Ok(data) => {
            let stored: serde_json::Value =
                serde_json::from_str(&data).map_err(|e| format!("Config parse error: {}", e))?;
            let mut merged = default_config();
            if let (Some(m), Some(s)) = (merged.as_object_mut(), stored.as_object()) {
                for (k, v) in s {
                    m.insert(k.clone(), v.clone());
                }
            }
            // A config saved before `shortcuts` existed may have persisted it as
            // an empty object — treat that as missing and restore the defaults so
            // the Settings keybinding rows aren't blank.
            let shortcuts_empty = merged
                .get("shortcuts")
                .and_then(|s| s.as_object())
                .map_or(true, |o| o.is_empty());
            if shortcuts_empty {
                if let Some(m) = merged.as_object_mut() {
                    m.insert(
                        "shortcuts".to_string(),
                        default_config()["shortcuts"].clone(),
                    );
                }
            }
            merged
        }
        // Keep these in sync with the renderer's SettingsView controls so it
        // never reads `undefined`.
        Err(_) => default_config(),
    };

    // Reattach the skin background from its side file (it's stored out of
    // config.json to keep that small). Falls back to whatever's already in the
    // config if there's no side file (e.g. a pre-offload config still embedding
    // it — that migrates to the side file on the next save).
    if let Ok(bg_path) = skin_bg_path(&app) {
        if let Ok(bg) = crate::paths::read_confined_to_string(&bg_path) {
            if !bg.is_empty() {
                if let Some(m) = config.as_object_mut() {
                    m.insert("skin_background".to_string(), serde_json::json!(bg));
                }
            }
        }
    }

    let portable = crate::paths::is_portable();
    normalize_portable_config(&mut config, portable);
    if let Some(m) = config.as_object_mut() {
        m.insert("portable".to_string(), serde_json::Value::Bool(portable));
        if portable {
            m.insert(
                "dataDir".to_string(),
                serde_json::Value::String(data_dir.to_string_lossy().into_owned()),
            );
        }
    }
    Ok(config)
}

/// Default config shape. Mirrors the controls SettingsView renders.
pub fn default_config() -> serde_json::Value {
    serde_json::json!({
        "ui_mode": "ros",
        "routingMode": "clearnet",
        "transportPolicy": {
            "v": 2,
            "vpn": "ignore"
        },
        "useSystemProxy": true,
        "systemProxyAddress": "",
        "network": "mainnet",
        "customNodeAddress": "",
        "stagenetNodeUrl": "",
        "autoLockMinutes": 10,
        "show_scanlines": true,
        "hide_zero_balances": false,
        "include_prereleases": false,
        "watchSync": false,
        "watchSyncAsked": false,
        "watchSyncKeychainExplained": false,
        "sync_all_wallets": false,
        "fast_sync": false,
        "shortcuts": {
            "LOCK": "Mod+L",
            "SEND": "Mod+S",
            "RECEIVE": "Mod+R",
            "CHURN": "Mod+Alt+C",
            "SPLIT": "Mod+Alt+S",
            "SYNC": "Mod+U",
            "SETTINGS": "Mod+,",
            "TERMINAL": "Mod+Shift+T"
        }
    })
}

/// Upgrade a persisted legacy `"ui_mode": "classic"` (or missing/unknown `ui_mode`)
/// config object in-place to RipleyOS Solo-Wallet Mode (`ui_mode = "ros"`, `bootApp = "wallet"`
/// unless a valid `bootApp` is already configured). Pure helper so it's unit-testable.
/// Returns `true` when the config object was modified.
pub(crate) fn migrate_legacy_classic_config(config: &mut serde_json::Value) -> bool {
    let Some(obj) = config.as_object_mut() else {
        return false;
    };
    let cur_mode = obj.get("ui_mode").and_then(|v| v.as_str());
    if cur_mode == Some("ros") {
        return false;
    }
    obj.insert("ui_mode".to_string(), serde_json::json!("ros"));
    let has_boot_app = obj
        .get("bootApp")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if !has_boot_app {
        obj.insert("bootApp".to_string(), serde_json::json!("wallet"));
    }
    true
}

/// The UI the shell boots into. The legacy Classic renderer is retired and auto-upgraded
/// to RipleyOS Solo-Wallet Mode (`ui_mode = "ros"`, `bootApp = "wallet"`).
pub fn read_ui_mode(_app: &AppHandle) -> String {
    "ros".to_string()
}

/// Auto-upgrade any persisted `"ui_mode": "classic"` config on startup to RipleyOS
/// Solo-Wallet Mode (`ui_mode = "ros"`, `bootApp = "wallet"`), preserving all wallet
/// vaults, routing settings, and sibling config keys. Always returns `"ros"`.
pub fn upgrade_legacy_classic_ui_mode(app: &AppHandle) -> String {
    if let Ok(_guard) = crate::paths::config_lock().lock() {
        if let Ok(path) = config_path(app) {
            if let Ok(raw) = crate::paths::read_confined_to_string(&path) {
                if let Ok(mut cfg) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if migrate_legacy_classic_config(&mut cfg) {
                        normalize_portable_config(&mut cfg, crate::paths::is_portable());
                        if let Ok(data) = serde_json::to_string_pretty(&cfg) {
                            match crate::paths::write_atomic_confined(
                                &path,
                                data.as_bytes(),
                                crate::paths::is_portable(),
                            ) {
                                Ok(()) => println!(
                                    "[UI] upgraded legacy classic wallet to RipleyOS solo-wallet mode (ui_mode=ros, bootApp=wallet)"
                                ),
                                Err(e) => println!(
                                    "[UI/warn] booting RipleyOS solo-wallet mode, but legacy config migration could not be saved ({e})"
                                ),
                            }
                        }
                    }
                }
            }
        }
    }
    "ros".to_string()
}

/// A first launch (no config.json yet) boots RipleyOS: write `{"ui_mode":"ros"}` (temp file, then rename) before the
/// window is built. Returns the mode to boot when it decided one; an existing file is never touched. A failed write is
/// logged and this launch still boots ROS (the next launch decides again).
pub fn seed_first_launch_ui_mode(app: &AppHandle) -> Option<String> {
    let _guard = crate::paths::config_lock().lock().ok()?;
    let path = config_path(app).ok()?;
    let exists = std::fs::symlink_metadata(&path).is_ok();
    let mode = crate::boot::first_launch_ui_mode(exists)?;
    let payload = serde_json::json!({ "ui_mode": mode }).to_string();
    match crate::paths::write_atomic_confined(
        &path,
        payload.as_bytes(),
        crate::paths::is_portable(),
    ) {
        Ok(()) => println!("[UI] first launch — booting RipleyOS (ui_mode=ros saved)"),
        Err(e) => println!("[UI/warn] first launch — booting RipleyOS, but config.json could not be written ({e})"),
    }
    Some(mode.to_string())
}

/// Normalize a stored `ros_source` value:
/// - `"ota"`  → on-device verified `ros://local` bundle + signed Ed25519 OTA updates (the default;
///              matches Android — zero CDN trust and zero clearnet touch at launch),
/// - `"beta"` → opt-in remote `https://app.ros.rip` (fast iteration; auto-falls back to local offline).
/// Unknown/absent → `"ota"`.
pub fn normalize_ros_source(stored: Option<&str>) -> &'static str {
    match stored {
        Some("beta") => "beta",
        _ => "ota",
    }
}

/// Where a `ui_mode=ros` window sources its UI from (see [`normalize_ros_source`]).
pub fn read_ros_source(app: &AppHandle) -> String {
    let stored = config_path(app)
        .ok()
        .and_then(|p| crate::paths::read_confined_to_string(&p).ok())
        .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok())
        .and_then(|c| {
            c.get("ros_source")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
    normalize_ros_source(stored.as_deref()).to_string()
}

/// Validate + set `ui_mode` on a config object. Pure (no I/O) so it's unit-testable;
/// `set_ui_mode` owns the persistence + relaunch around it.
///
/// Legacy `"classic"` requests upgrade seamlessly into RipleyOS Solo-Wallet Mode
/// (`ui_mode = "ros"`, `bootApp = "wallet"`) instead of booting the retired Classic renderer.
fn apply_ui_mode(config: &mut serde_json::Value, mode: &str) -> Result<(), String> {
    if mode != "classic" && mode != "ros" {
        return Err(format!(
            "invalid ui_mode \"{mode}\" — expected \"classic\" or \"ros\""
        ));
    }
    let obj = config
        .as_object_mut()
        .ok_or_else(|| "config is not an object".to_string())?;
    obj.insert("ui_mode".to_string(), serde_json::json!("ros"));
    if mode == "classic" {
        obj.insert("bootApp".to_string(), serde_json::json!("wallet"));
    }
    Ok(())
}

#[tauri::command]
pub async fn get_ui_mode(app: AppHandle) -> Result<String, String> {
    Ok(read_ui_mode(&app))
}

/// Switch the shell UI (classic ↔ RipleyOS) and RELAUNCH into it. A full process
/// restart — not an in-place navigate — is deliberate: it drops every renderer
/// global and lets startup re-derive the window + capability binding from the
/// persisted mode (the conservative choice for a wallet).
///
/// Persistence is a raw read-modify-write of config.json touching ONLY `ui_mode`,
/// so it can't clobber settings the caller never saw (and skips the skin-offload
/// round-trip in save_config).
#[tauri::command]
pub async fn set_ui_mode(app: AppHandle, mode: String) -> Result<(), String> {
    {
        let _guard = crate::paths::config_lock()
            .lock()
            .map_err(|_| "config lock poisoned".to_string())?;
        let path = config_path(&app)?;
        let mut config = if crate::paths::is_portable() {
            read_existing_config_object(&path)?.unwrap_or_else(|| serde_json::json!({}))
        } else {
            // Standard mode preserves exact pre-PR recovery: read/parse errors fall back
            // to `{}`, while valid non-object JSON is rejected untouched by `apply_ui_mode`.
            std::fs::read_to_string(&path)
                .ok()
                .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok())
                .unwrap_or_else(|| serde_json::json!({}))
        };
        apply_ui_mode(&mut config, &mode)?;
        normalize_portable_config(&mut config, crate::paths::is_portable());

        let data = serde_json::to_string_pretty(&config)
            .map_err(|e| format!("Failed to serialize config: {}", e))?;
        // `set_ui_mode` uses atomic replacement in BOTH portable and standard modes
        // so a crash between write and relaunch can never truncate `config.json`.
        crate::paths::write_atomic_confined(&path, data.as_bytes(), crate::paths::is_portable())
            .map_err(|e| format!("Failed to write config: {}", e))?;
    }

    crate::emit_log(
        &app,
        "UI",
        "info",
        &format!("Switching interface to {mode} — relaunching..."),
    );
    #[cfg(not(target_os = "android"))]
    {
        if crate::paths::is_portable() {
            return crate::paths::relaunch_portable(&app).await;
        }
        // Diverges (never returns): the process relaunches into the new mode.
        app.restart()
    }
    #[cfg(target_os = "android")]
    {
        Err("Classic desktop mode is not supported on Android".into())
    }
}

/// Strictly validate a startup SOLO app id (`[a-z0-9_-]{1,32}`), preventing path
/// traversal or external origin injection when building `ros://localhost/<appId>`.
pub fn sanitize_boot_app_id(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s.len() > 32 {
        return None;
    }
    if s.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        Some(s)
    } else {
        None
    }
}

/// Validate a cold-start SOLO path: either `<appId>` or `<appId>/<safe-subpath>`
/// (rejecting traversal, queries/fragments, or control chars).
pub fn sanitize_solo_boot_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('/');
    let (app_part, rest) = match trimmed.split_once('/') {
        Some((a, r)) => (a, Some(r)),
        None => (trimmed, None),
    };
    let clean_app = sanitize_boot_app_id(app_part)?;
    let Some(sub) = rest else {
        return Some(clean_app);
    };
    let sub = sub.trim_end_matches('/');
    if sub.is_empty() {
        return Some(clean_app);
    }
    if sub.len() > 256 || sub.contains("..") || sub.contains('\\') {
        return None;
    }
    if !sub.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b':' | b'@' | b'~')
    }) {
        return None;
    }
    Some(format!("{clean_app}/{sub}"))
}

/// Read the configured startup SOLO app id from `config.json`.
/// - `bootApp: null / ""` → `None` (boot into RipleyOS Desktop `/`)
/// - `bootApp: "last"` → resolves `lastApp` (if valid)
/// - `bootApp: "<appId>"` → `Some("<appId>")`
pub fn read_boot_app(app: &AppHandle) -> Option<String> {
    let path = config_path(app).ok()?;
    let cfg = crate::paths::read_confined_to_string(&path)
        .ok()
        .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok())?;
    let boot = cfg.get("bootApp").and_then(|v| v.as_str())?.trim();
    if boot.is_empty() {
        return None;
    }
    if boot.eq_ignore_ascii_case("last") {
        let last = cfg.get("lastApp").and_then(|v| v.as_str())?;
        return sanitize_boot_app_id(last);
    }
    sanitize_boot_app_id(boot)
}

/// Resolve which Android launcher icon alias should be active:
/// - `appIcon == Some("default")` → `"default"` (explicit ROS icon)
/// - `appIcon == Some("<id>")` (not `"auto"`) → that explicit embedded app icon
/// - `appIcon == None | Some("") | Some("auto")` → follow `bootApp` when it names a specific
///   app (not Desktop or `"last"`), otherwise `"default"` (ROS icon).
pub fn effective_launcher_icon(boot_app: Option<&str>, app_icon: Option<&str>) -> String {
    if let Some(raw_icon) = app_icon.map(str::trim).filter(|s| !s.is_empty()) {
        if raw_icon.eq_ignore_ascii_case("default") {
            return "default".to_string();
        }
        if !raw_icon.eq_ignore_ascii_case("auto") {
            if let Some(clean) = sanitize_boot_app_id(raw_icon) {
                return clean;
            }
        }
    }
    if let Some(raw_boot) = boot_app.map(str::trim).filter(|s| !s.is_empty()) {
        if !raw_boot.eq_ignore_ascii_case("last") {
            if let Some(clean) = sanitize_boot_app_id(raw_boot) {
                return clean;
            }
        }
    }
    "default".to_string()
}

pub fn read_effective_launcher_icon(app: &AppHandle) -> String {
    let cfg = config_path(app)
        .ok()
        .and_then(|p| crate::paths::read_confined_to_string(&p).ok())
        .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok());
    let boot = cfg
        .as_ref()
        .and_then(|c| c.get("bootApp"))
        .and_then(|v| v.as_str());
    let icon = cfg
        .as_ref()
        .and_then(|c| c.get("appIcon"))
        .and_then(|v| v.as_str());
    effective_launcher_icon(boot, icon)
}

/// App metadata + on-disk storage locations for the Settings → Data Storage
/// panel (the renderer showed "Loading..." because the bridge returned empty
/// paths). appDataPath holds config/nodes/Tor state; walletsPath holds the
/// encrypted .vault files.
#[tauri::command]
pub async fn get_app_info(app: AppHandle) -> Result<serde_json::Value, String> {
    let app_data = crate::paths::data_dir(&app)?;
    let wallets = app_data.join("wallets");
    let portable = crate::paths::is_portable();
    let portable_root = crate::paths::portable_root().map(|p| p.to_string_lossy().into_owned());
    Ok(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "appDataPath": app_data.to_string_lossy(),
        "walletsPath": wallets.to_string_lossy(),
        "platform": std::env::consts::OS,
        "isPackaged": !cfg!(debug_assertions),
        "portable": portable,
        "portableRoot": portable_root,
    }))
}

/// Launch-capable file extensions `reveal_path` refuses to hand the OS opener even
/// inside the app dirs: `open`/`xdg-open`/`explorer` would RUN these, not reveal them.
/// Covers direct executables/scripts plus indirect launchers — `.desktop` executes its
/// `Exec=` line under `xdg-open`, and `.lnk` follows a shortcut to an arbitrary target.
const REVEAL_BLOCKED_EXT: &[&str] = &[
    "app",
    "exe",
    "com",
    "cmd",
    "bat",
    "sh",
    "bash",
    "zsh",
    "command",
    "scpt",
    "applescript",
    "desktop",
    "lnk",
];

/// Confinement check for `reveal_path`, split out PURE (no filesystem / process I/O)
/// so it's unit-testable. `requested` and `allowed` are ALREADY canonicalized by the
/// caller, so `..`/symlinks are resolved before we get here. Allows the path iff it
/// sits inside an allowed base — `Path::starts_with` is component-wise, so `/data`
/// never matches a sibling like `/data-evil` — and carries no launch-capable extension.
fn reveal_guard(requested: &Path, allowed: &[PathBuf]) -> Result<(), String> {
    if !allowed.iter().any(|base| requested.starts_with(base)) {
        return Err("Refusing to reveal a path outside the app's data directories".into());
    }
    if let Some(ext) = requested.extension().and_then(|e| e.to_str()) {
        if REVEAL_BLOCKED_EXT
            .iter()
            .any(|b| b.eq_ignore_ascii_case(ext))
        {
            return Err("Refusing to open an executable path".into());
        }
    }
    Ok(())
}

/// Reveal a path in the OS file manager (Settings → Data Storage "Reveal").
///
/// The renderer supplies `path`, so treat it as hostile: `open <arg>` will happily
/// launch an arbitrary app bundle or a URL (which in Tor mode would deanonymize by
/// opening in the default browser). Only reveal locations UNDER the app's own
/// data/log dirs — the Settings panel only ever passes those. We canonicalize the
/// request (resolving `..`/symlinks and requiring it to exist, so a URL or a
/// non-file can't slip through) and confirm it sits inside an allowed base.
///
/// Callers pass DIRECTORIES (the data/log dirs): `open <dir>` opens the folder in the
/// file manager. Note `open <file>` would instead LAUNCH the file's default handler
/// (macOS reveal-in-Finder needs `open -R`); `reveal_guard` refuses launch-capable
/// files, but a benign handler-triggering file (e.g. `.html`/`.pdf`) inside app_data
/// would still open in the default app — acceptable since only validated writers ever
/// touch app_data today.
#[tauri::command]
pub async fn reveal_path(app: AppHandle, path: String) -> Result<(), String> {
    // In Portable Mode, anchor `allowed` directly to the pinned canonical `data` and
    // `logs` directories (never re-canonicalizing them) and verify the target is confined.
    let mut allowed: Vec<PathBuf> = Vec::new();
    if crate::paths::is_portable() {
        for base in [crate::paths::data_dir(&app), crate::paths::log_dir(&app)] {
            if let Ok(d) = base {
                allowed.push(d);
            }
        }
    } else {
        for base in [crate::paths::data_dir(&app), crate::paths::log_dir(&app)] {
            if let Ok(d) = base {
                if let Ok(c) = std::fs::canonicalize(&d) {
                    allowed.push(c);
                }
            }
        }
    }

    let target = if crate::paths::is_portable() {
        // Validate the RAW input BEFORE `canonicalize` so an in-root symlink to an
        // otherwise allowed file or directory (including via `..` traversal or a
        // differently-cased sibling prefix on case-sensitive volumes) is explicitly
        // rejected, and use the verified re-anchored path for all subsequent ops.
        validate_portable_reveal_raw(Path::new(&path))?
    } else {
        PathBuf::from(&path)
    };

    let requested =
        std::fs::canonicalize(&target).map_err(|_| "Path does not exist".to_string())?;
    if crate::paths::is_portable() {
        crate::paths::verify_confined_path(&requested)?;
        let meta = std::fs::symlink_metadata(&requested)
            .map_err(|e| format!("Inspect reveal target failed: {e}"))?;
        if !meta.file_type().is_dir() {
            // File targets MUST pass confined identity verification (rejects hardlinks & special files).
            let (file, _) = crate::paths::open_confined_read(&requested)?;
            drop(file);
        }
    }
    reveal_guard(&requested, &allowed)?;

    #[cfg(target_os = "android")]
    {
        let _ = requested;
        return Err("Revealing files in a desktop file manager is not supported on Android".into());
    }
    #[cfg(not(target_os = "android"))]
    {
        #[cfg(target_os = "macos")]
        let program = "open";
        #[cfg(target_os = "windows")]
        let program = "explorer";
        #[cfg(all(unix, not(target_os = "macos")))]
        let program = "xdg-open";

        std::process::Command::new(program)
            .arg(&requested)
            .spawn()
            .map_err(|e| format!("Failed to open {}: {e}", requested.display()))?;
        Ok(())
    }
}

/// Validate the raw `reveal_path` input under a portable root BEFORE `canonicalize`:
/// reject any `..` component (so a directory symlink cannot be traversed and lexically
/// collapsed away), require an exact `canonical_root` prefix (preventing differently-cased
/// sibling prefixes on case-sensitive volumes), verify confinement of every intermediate
/// and leaf component, verify the target exists and is not a symlink, and return the
/// verified path for all subsequent filesystem operations.
fn validate_portable_reveal_raw_under(canonical_root: &Path, raw: &Path) -> Result<PathBuf, String> {
    if raw
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("Refusing parent-directory traversal in Portable Mode".into());
    }
    if !raw.starts_with(canonical_root) {
        return Err("Path must use the pinned portable root prefix".into());
    }
    let verified = crate::paths::verify_confined_path_under(canonical_root, raw)?;
    let verified_meta = std::fs::symlink_metadata(&verified)
        .map_err(|_| "Path does not exist".to_string())?;
    if verified_meta.file_type().is_symlink() {
        return Err("Refusing to reveal symlink in Portable Mode".into());
    }
    Ok(verified)
}

fn validate_portable_reveal_raw(raw: &Path) -> Result<PathBuf, String> {
    let root = crate::paths::portable_root()
        .ok_or_else(|| "Portable mode not active".to_string())?;
    validate_portable_reveal_raw_under(&root, raw)
}

/// Offload a large `skin_background` data URL to `skin_bg.b64` so `config.json` stays small.
/// `allow_clear_skin_bg` MUST be `true` for full config saves (`save_config`) so an explicit
/// empty string clears the side file, and `false` for internal raw-file read-modify-write
/// helpers (`set_config_bool`) where `config.json` contains `""` as the offload placeholder.
fn apply_skin_background_offload(
    config: &mut serde_json::Value,
    skin_path: &Path,
    allow_clear_skin_bg: bool,
) -> Result<(), String> {
    if let Some(obj) = config.as_object_mut() {
        match obj.get("skin_background").and_then(|v| v.as_str()) {
            Some(bg) if !bg.is_empty() => {
                crate::paths::write_atomic_confined(skin_path, bg.as_bytes(), false)
                    .map_err(|e| format!("Failed to write skin background: {}", e))?;
                obj.insert("skin_background".to_string(), serde_json::json!(""));
            }
            // Explicitly cleared → remove the side file so it doesn't reappear.
            Some(_) if allow_clear_skin_bg => {
                let _ = crate::paths::remove_confined_file(skin_path);
            }
            Some(_) | None => {}
        }
    }
    Ok(())
}

/// Core synchronous config write executed while holding `paths::config_lock()`.
/// Shared by `save_config` and `set_config_bool` so both validate `routingMode`,
/// preserve authoritative on-disk `agent_config`, offload `skin_background`, and
/// keep exact standard-mode in-place vs portable-mode atomic write semantics.
fn persist_config_locked(
    app: &AppHandle,
    mut config: serde_json::Value,
    allow_clear_skin_bg: bool,
) -> Result<(), String> {
    if !config.is_object() {
        return Err("Config payload must be a JSON object".into());
    }
    // routingMode is consumed independently by scanner/browser/fetch paths.
    // Unknown values historically fell through to direct clearnet, so reject
    // them at the shared write boundary.
    if let Some(mode) = config.get("routingMode").and_then(|v| v.as_str()) {
        if !crate::wallet::scanner::known_routing_mode(mode) {
            return Err(format!(
                "Unknown routingMode {mode:?}; refusing to persist a fail-open network mode"
            ));
        }
    } else if config.get("routingMode").is_some() {
        return Err("routingMode must be a string".into());
    }

    let path = config_path(app)?;
    let skin_path = skin_bg_path(app)?;

    // Always re-read and preserve authoritative on-disk `"agent_config"` inside
    // the lock; unconditionally strip any renderer-supplied `"agent_config"`, and
    // fail closed on non-NotFound read/parse errors in Portable Mode.
    let on_disk = read_existing_config_object(&path)?;
    merge_preserved_agent_config(&mut config, on_disk.as_ref())?;
    normalize_portable_config(&mut config, crate::paths::is_portable());

    // Offload a large skin background (a base64 data URL) to a side file so
    // config.json stays small — it's rewritten on every save, and embedding a
    // multi-MB image bloated it. get_config reattaches it on read.
    apply_skin_background_offload(&mut config, &skin_path, allow_clear_skin_bg)?;

    let data = serde_json::to_string_pretty(&config)
        .map_err(|e| format!("Failed to serialize config: {}", e))?;
    if crate::paths::is_portable() {
        crate::paths::write_atomic_confined(&path, data.as_bytes(), true)
            .map_err(|e| format!("Failed to write config: {}", e))?;
    } else {
        // Preserve exact standard-mode in-place file semantics (symlinks, ACLs, inode).
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create config dir: {}", e))?;
        }
        std::fs::write(&path, data).map_err(|e| format!("Failed to write config: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
pub async fn save_config(
    app: AppHandle,
    webview: CallerWebview,
    config: serde_json::Value,
) -> Result<(), String> {
    let can_route = is_authorized_routing_webview(&webview);
    let path = config_path(&app)?;

    // Inspect routingMode / systemProxyAddress changes before persisting (lock dropped
    // before any async OS confirmation dialog so config_lock is never held across .await).
    let routing_change = {
        let _guard = crate::paths::config_lock()
            .lock()
            .map_err(|_| "config lock poisoned".to_string())?;
        let on_disk = read_existing_config_object(&path)?;
        detect_routing_change(on_disk.as_ref(), &config)?
    };

    if routing_change.any_changed() {
        if !can_route {
            return Err(
                "Network routing and proxy changes are refused from untrusted origins".into(),
            );
        }
        if routing_change.requires_local_confirmation() {
            let mut details = Vec::new();
            if routing_change.mode_changed {
                details.push(format!(
                    "Routing mode: {} → {}",
                    routing_change.prev_mode, routing_change.next_mode
                ));
            }
            if routing_change.proxy_changed {
                let next_px = if routing_change.next_proxy.is_empty() {
                    "(cleared)"
                } else {
                    &routing_change.next_proxy
                };
                details.push(format!("Proxy address: {next_px}"));
            }
            let warning = format!(
                "Apply network routing change?\n\n{}\n\nSwitching off Tor or changing your proxy can expose your IP address or redirect wallet traffic. Only continue if you personally requested this change.",
                details.join("\n")
            );
            confirm_native_dialog(
                &app,
                "Confirm Network Routing Change",
                &warning,
                "Apply Change",
            )
            .await?;
        }
    }

    let next_routing_mode = config
        .get("routingMode")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let mode_actually_changed = {
        let _guard = crate::paths::config_lock()
            .lock()
            .map_err(|_| "config lock poisoned".to_string())?;
        // Re-check under the lock to close any TOCTOU window if config changed while confirming.
        let on_disk = read_existing_config_object(&path)?;
        let recheck = detect_routing_change(on_disk.as_ref(), &config)?;
        if recheck.any_changed() && !can_route {
            return Err(
                "Network routing and proxy changes are refused from untrusted origins".into(),
            );
        }
        persist_config_locked(&app, config, true)?;
        recheck.mode_changed
    };
    if let Some(ref mode) = next_routing_mode {
        if mode == "tor" {
            let ready = app
                .state::<crate::tor::TorState>()
                .ensure_socks_listeners_if_connected()
                .await;
            if !ready {
                let boot_app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = crate::wallet::scanner::ensure_tor(&boot_app).await;
                });
            }
        } else if mode_actually_changed {
            crate::tor::stop_all_socks_listeners(false);
        }
    }
    #[cfg(target_os = "android")]
    {
        crate::android_sync_proxy_now(&app).await;
        crate::android_sync_launcher_icon(&app).await;
    }
    Ok(())
}

/// Save config for UI-only preferences (scanlines, auto-lock, theme). Does NOT
/// touch the network uplink — use this when nothing about routing changed.
#[tauri::command]
pub async fn save_config_only(
    app: AppHandle,
    webview: CallerWebview,
    config: serde_json::Value,
) -> Result<(), String> {
    save_config(app, webview, config).await
}

/// Read-modify-write a single boolean key in config.json under `paths::config_lock()`
/// (preserving defaults/shortcuts backfill, skin offload, `routingMode` validation,
/// `agent_config` preservation, standard-mode in-place write, and Android sync hooks).
pub async fn set_config_bool(app: &AppHandle, key: &str, value: bool) -> Result<(), String> {
    {
        let _guard = crate::paths::config_lock()
            .lock()
            .map_err(|_| "config lock poisoned".to_string())?;
        let path = config_path(app)?;
        let mut cfg = match read_existing_config_object(&path)? {
            Some(stored) => {
                let mut merged = default_config();
                if let (Some(m), Some(s)) = (merged.as_object_mut(), stored.as_object()) {
                    for (k, v) in s {
                        m.insert(k.clone(), v.clone());
                    }
                }
                let shortcuts_empty = merged
                    .get("shortcuts")
                    .and_then(|s| s.as_object())
                    .map_or(true, |o| o.is_empty());
                if shortcuts_empty {
                    if let Some(m) = merged.as_object_mut() {
                        m.insert(
                            "shortcuts".to_string(),
                            default_config()["shortcuts"].clone(),
                        );
                    }
                }
                merged
            }
            None => default_config(),
        };
        if let Some(obj) = cfg.as_object_mut() {
            obj.insert(key.to_string(), serde_json::Value::Bool(value));
        }
        persist_config_locked(app, cfg, false)?;
    }
    #[cfg(target_os = "android")]
    {
        crate::android_sync_proxy_now(app).await;
        crate::android_sync_launcher_icon(app).await;
    }
    Ok(())
}

/// Enable/disable the watch tier's boot-time view-only sync. This is the ONLY
/// writer of the `watchSync` flag so the off-path ordering is enforced in one
/// place: persist the flag → stop all pool scanners (awaits quiescence) → delete
/// the persisted view pairs. Enabling takes effect at the next unlock (that's
/// when a `.watch` file is written) and syncs from the next launch.
#[tauri::command]
pub async fn watch_sync_set(
    app: AppHandle,
    state: tauri::State<'_, WalletState>,
    pool: tauri::State<'_, crate::wallet::SyncPool>,
    enabled: bool,
) -> Result<(), String> {
    log::info!("[watch-sync] watch_sync_set entered enabled={enabled}");
    if enabled && crate::paths::is_portable() {
        let msg = "Watch Sync requires the host OS keychain and is disabled in Portable Mode.";
        log::warn!("[watch-sync] enable rejected: {msg}");
        crate::emit_log(&app, "Wallet", "warn", &format!("👁 {msg}"));
        return Err(msg.into());
    }
    crate::emit_log(
        &app,
        "Wallet",
        "info",
        &format!("👁 Sync at launch toggle requested: {enabled}"),
    );
    // Enabling needs the keychain-backed watch key FIRST (this is the moment the
    // OS may prompt — the user just clicked Enable, so it has clear context). A
    // denied/unavailable keychain fails the whole toggle: the flag is not set,
    // the renderer reverts the checkbox, and nothing is stored anywhere.
    if enabled && !crate::wallet::device_key::ensure_watch_key(&app).await {
        // Record that the question was answered so the one-time consent modal
        // doesn't loop; the feature stays off until a successful re-enable.
        set_config_bool(&app, "watchSyncAsked", true).await?;
        log::warn!("[watch-sync] enable rejected: keychain unavailable or denied");
        crate::emit_log(&app, "Wallet", "error",
            "👁 Sync at launch needs the system keychain to protect the view key — the keychain was denied or unavailable, so it stays off.");
        return Err("keychain unavailable or denied".into());
    }
    set_config_bool(&app, "watchSync", enabled).await?;
    // A manual toggle IS the consent decision — don't re-ask.
    set_config_bool(&app, "watchSyncAsked", true).await?;
    if enabled {
        // If a wallet is unlocked right now (the in-app consent shows post-unlock),
        // persist its watch pair immediately from in-memory keys — the choice takes
        // effect from the very next launch, no extra unlock needed.
        if let Some((id, spend_pub, view_sec)) = state.watch_parts_from_memory().await {
            let data_dir = crate::paths::data_dir(&app)?;
            if let Err(e) =
                crate::wallet::storage::save_watch(&data_dir, &id, &spend_pub, &view_sec)
            {
                log::warn!("watch store write for {id} failed: {e}");
            }
        }
        crate::emit_log(
            &app,
            "Wallet",
            "info",
            "👁 Sync at launch enabled — watch-only sync starts from the next launch.",
        );
        log::info!("[watch-sync] enabled successfully");
    } else {
        pool.stop_all().await;
        let data_dir = crate::paths::data_dir(&app)?;
        for id in crate::wallet::storage::list_watch_ids(&data_dir) {
            crate::wallet::storage::delete_watch(&data_dir, &id);
        }
        crate::emit_log(
            &app,
            "Wallet",
            "info",
            "👁 Sync at launch disabled — persisted view keys removed.",
        );
        log::info!("[watch-sync] disabled successfully");
    }
    Ok(())
}

/// Save config AND apply network-affecting changes live. If a wallet is
/// unlocked, restart the block scanner so a new routingMode / proxy / node /
/// network takes effect without re-login. BlockScanner::start bumps the scanner
/// generation, so the running scanner is cleanly superseded after its current
/// batch and the new one re-races nodes (re-reading config + re-running Tor
/// bootstrap as needed). The scanner resumes from the current scan height, so
/// no progress is lost.
#[tauri::command]
pub async fn save_config_and_reload(
    app: AppHandle,
    webview: CallerWebview,
    config: serde_json::Value,
) -> Result<(), String> {
    save_config(app.clone(), webview, config).await?;

    let state = app.state::<WalletState>();
    let pool = app.state::<crate::wallet::SyncPool>();

    // Switching chain network (Mainnet ↔ Stagenet) must NEVER keep the old
    // chain's resident outputs/height/scanner alive on the new chain. Flush the
    // old chain's isolated cache, close the resident session cleanly, stop the
    // background pool, and notify the renderer to re-unlock on the new chain.
    if let Some((prev, next)) = state.switch_network_if_changed().await {
        pool.stop_all().await;
        crate::emit_log(
            &app,
            "Network",
            "info",
            &format!(
                "🔀 Chain network switched ({prev:?} → {next:?}) — wallet closed cleanly; unlock again to sync the new chain."
            ),
        );
        crate::emit_log(
            &app,
            "WALLET_STATE",
            "info",
            "{\"locked\":true,\"reason\":\"network-switch\"}",
        );
        return Ok(());
    }

    if !state.is_locked().await {
        let height = state.get_scan_height().await;
        crate::emit_log(
            &app,
            "Network",
            "info",
            "♻️ Routing changed — restarting uplink with the new configuration...",
        );
        BlockScanner::start(app.clone(), "", "", height).await?;
    }

    // Apply the "Sync all wallets" setting immediately: reconcile the background
    // pool with the (possibly just-changed) toggle.
    match state.active_session().await {
        Some((id, pw)) => {
            crate::commands::wallet::refresh_pool(&app, &state, &pool, &id, &pw).await
        }
        // Locked: can't start background sync without a password; if the toggle
        // is off, make sure nothing is left running.
        None => {
            if !crate::wallet::scanner::read_config_bool(&app, "sync_all_wallets") {
                pool.stop_all().await;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod ui_mode_tests {
    use super::{apply_ui_mode, default_config, migrate_legacy_classic_config};

    #[test]
    fn default_config_boots_ros() {
        assert_eq!(default_config()["ui_mode"], "ros");
        assert_eq!(default_config()["transportPolicy"]["v"], 2);
        assert_eq!(default_config()["transportPolicy"]["vpn"], "ignore");
    }

    #[test]
    fn classic_mode_upgrades_to_solo_wallet_mode() {
        let mut c = default_config();
        apply_ui_mode(&mut c, "ros").unwrap();
        assert_eq!(c["ui_mode"], "ros");
        apply_ui_mode(&mut c, "classic").unwrap();
        assert_eq!(c["ui_mode"], "ros");
        assert_eq!(c["bootApp"], "wallet");
    }

    #[test]
    fn migrates_persisted_legacy_classic_config_to_solo_wallet_mode() {
        let mut legacy = serde_json::json!({
            "ui_mode": "classic",
            "routingMode": "tor",
            "autoLockMinutes": 10
        });
        assert!(migrate_legacy_classic_config(&mut legacy));
        assert_eq!(legacy["ui_mode"], "ros");
        assert_eq!(legacy["bootApp"], "wallet");
        assert_eq!(legacy["routingMode"], "tor");
        // Idempotent once migrated
        assert!(!migrate_legacy_classic_config(&mut legacy));

        // Preserves an existing non-empty bootApp if already configured
        let mut with_boot = serde_json::json!({ "ui_mode": "classic", "bootApp": "nostr" });
        assert!(migrate_legacy_classic_config(&mut with_boot));
        assert_eq!(with_boot["ui_mode"], "ros");
        assert_eq!(with_boot["bootApp"], "nostr");
    }

    #[test]
    fn preserves_sibling_keys() {
        let mut c = serde_json::json!({ "routingMode": "tor", "autoLockMinutes": 5 });
        apply_ui_mode(&mut c, "ros").unwrap();
        assert_eq!(c["routingMode"], "tor");
        assert_eq!(c["autoLockMinutes"], 5);
        assert_eq!(c["ui_mode"], "ros");
    }

    #[test]
    fn rejects_unknown_modes_untouched() {
        // The renderer is untrusted — an arbitrary mode string must not persist.
        let mut c = default_config();
        for bad in ["", "ROS", "classic ", "file:///x", "both"] {
            assert!(
                apply_ui_mode(&mut c, bad).is_err(),
                "{bad:?} should be rejected"
            );
            assert_eq!(c["ui_mode"], "ros", "{bad:?} must not change the mode");
        }
    }

    #[test]
    fn ros_source_defaults_to_local_ota_with_beta_opt_in() {
        use super::normalize_ros_source;
        assert_eq!(normalize_ros_source(None), "ota");
        assert_eq!(normalize_ros_source(Some("ota")), "ota");
        assert_eq!(normalize_ros_source(Some("garbage")), "ota");
        assert_eq!(normalize_ros_source(Some("beta")), "beta");
    }

    #[test]
    fn sanitize_boot_app_id_enforces_strict_slugs() {
        use super::sanitize_boot_app_id;
        assert_eq!(sanitize_boot_app_id("wallet").as_deref(), Some("wallet"));
        assert_eq!(sanitize_boot_app_id("  Markets ").as_deref(), Some("markets"));
        assert_eq!(sanitize_boot_app_id("auto-dca_1").as_deref(), Some("auto-dca_1"));
        for bad in ["", "   ", "../etc", "wallet/btc", "https://evil.com", "a?b=1", "a#b", "a b"] {
            assert_eq!(sanitize_boot_app_id(bad), None, "{bad:?} must be rejected");
        }
    }
}

#[cfg(test)]
mod reveal_guard_tests {
    use super::{reveal_guard, Path, PathBuf};

    // Two allowed bases, as reveal_path builds (already canonicalized in production).
    fn bases() -> Vec<PathBuf> {
        vec![
            PathBuf::from("/home/u/.app/data"),
            PathBuf::from("/home/u/.app/logs"),
        ]
    }

    #[test]
    fn accepts_a_dir_inside_an_allowed_base() {
        assert!(reveal_guard(Path::new("/home/u/.app/data/wallets"), &bases()).is_ok());
        assert!(reveal_guard(Path::new("/home/u/.app/logs"), &bases()).is_ok());
    }

    #[test]
    fn accepts_a_non_launchable_file_inside() {
        assert!(reveal_guard(Path::new("/home/u/.app/data/config.json"), &bases()).is_ok());
    }

    #[test]
    fn rejects_a_path_outside_every_base() {
        assert!(reveal_guard(Path::new("/etc/passwd"), &bases()).is_err());
        assert!(reveal_guard(Path::new("/home/u/.ssh/id_ed25519"), &bases()).is_err());
    }

    #[test]
    fn rejects_a_prefix_sibling_directory() {
        // Component-wise starts_with: "/home/u/.app/data-evil" must NOT match ".../data".
        assert!(reveal_guard(Path::new("/home/u/.app/data-evil/loot"), &bases()).is_err());
    }

    #[test]
    fn rejects_launch_capable_extensions_case_insensitively() {
        for name in [
            "payload.app",
            "run.sh",
            "x.EXE",
            "hook.desktop",
            "s.LNK",
            "a.scpt",
        ] {
            let p = PathBuf::from("/home/u/.app/data").join(name);
            assert!(
                reveal_guard(&p, &bases()).is_err(),
                "{name} should be refused"
            );
        }
    }

    #[test]
    fn effective_launcher_icon_follows_boot_app_and_explicit_override() {
        use super::effective_launcher_icon;
        // Default: desktop boot + no icon override -> default ROS icon
        assert_eq!(effective_launcher_icon(None, None), "default");
        assert_eq!(effective_launcher_icon(Some(""), Some("auto")), "default");
        assert_eq!(effective_launcher_icon(Some("last"), None), "default");
        // Changing startup app uses that app's icon by default (auto)
        assert_eq!(effective_launcher_icon(Some("markets"), None), "markets");
        assert_eq!(effective_launcher_icon(Some("calc"), Some("auto")), "calc");
        // Explicit override wins over bootApp
        assert_eq!(effective_launcher_icon(Some("wallet"), Some("calc")), "calc");
        assert_eq!(effective_launcher_icon(None, Some("notepad")), "notepad");
        // Explicit "default" forces ROS icon even when bootApp is a SOLO app
        assert_eq!(effective_launcher_icon(Some("markets"), Some("default")), "default");
        // Traversal/invalid values fail closed to default
        assert_eq!(effective_launcher_icon(Some("../evil"), None), "default");
        assert_eq!(effective_launcher_icon(None, Some("a/b")), "default");
    }

    #[test]
    fn portable_config_forces_watch_sync_off_and_preserves_agent_config() {
        use super::{merge_preserved_agent_config, normalize_portable_config};

        let mut cfg = serde_json::json!({
            "routingMode": "tor",
            "watchSync": true,
            "portable": true,
            "dataDir": "/mnt/luks/ripley-data/data",
            "agent_config": { "enabled": false, "api_key": "stale-ui-key" }
        });
        let on_disk = serde_json::json!({
            "agent_config": { "enabled": true, "api_key": "authoritative-disk-key", "port": 18099 }
        });

        merge_preserved_agent_config(&mut cfg, Some(&on_disk)).unwrap();
        normalize_portable_config(&mut cfg, true);

        assert_eq!(cfg["watchSync"], serde_json::json!(false));
        assert!(cfg.get("portable").is_none());
        assert!(cfg.get("dataDir").is_none());
        assert_eq!(
            cfg["agent_config"]["api_key"],
            serde_json::json!("authoritative-disk-key")
        );
        assert_eq!(cfg["agent_config"]["enabled"], serde_json::json!(true));

        // Renderer-supplied `agent_config` MUST be stripped when disk has none!
        let mut injected = serde_json::json!({
            "routingMode": "tor",
            "agent_config": { "enabled": true, "api_key": "injected-by-renderer" }
        });
        merge_preserved_agent_config(&mut injected, Some(&serde_json::json!({}))).unwrap();
        assert!(injected.get("agent_config").is_none());

        // Non-object JSON payloads must be rejected.
        let mut non_obj = serde_json::json!(["not", "an", "object"]);
        assert!(merge_preserved_agent_config(&mut non_obj, Some(&on_disk)).is_err());

        // Standard mode leaves watchSync untouched while still stripping read-only runtime fields.
        let mut std_cfg = serde_json::json!({
            "watchSync": true,
            "portable": false,
            "dataDir": "/tmp/x"
        });
        normalize_portable_config(&mut std_cfg, false);
        assert_eq!(std_cfg["watchSync"], serde_json::json!(true));
        assert!(std_cfg.get("portable").is_none());
        assert!(std_cfg.get("dataDir").is_none());
    }

    #[test]
    fn skin_background_offload_preserves_side_file_on_bool_toggle_and_clears_on_full_save() {
        use super::apply_skin_background_offload;

        let dir = std::env::temp_dir().join(format!(
            "ripley-skin-offload-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let skin_path = dir.join("skin_bg.b64");

        // 1. Full save offloads non-empty skin_background to skin_bg.b64 and stores "" placeholder.
        let mut cfg = serde_json::json!({ "skin_background": "data:image/png;base64,AAAA" });
        apply_skin_background_offload(&mut cfg, &skin_path, true).unwrap();
        assert_eq!(cfg["skin_background"], serde_json::json!(""));
        assert_eq!(
            std::fs::read_to_string(&skin_path).unwrap(),
            "data:image/png;base64,AAAA"
        );

        // 2. Internal set_config_bool (allow_clear_skin_bg = false) reading raw config.json with ""
        //    MUST NOT delete the existing skin_bg.b64 side file.
        apply_skin_background_offload(&mut cfg, &skin_path, false).unwrap();
        assert!(skin_path.exists());
        assert_eq!(
            std::fs::read_to_string(&skin_path).unwrap(),
            "data:image/png;base64,AAAA"
        );

        // 3. Even with allow_clear_skin_bg = false, a legacy embedded non-empty value still offloads.
        let mut legacy = serde_json::json!({ "skin_background": "data:image/png;base64,BBBB" });
        apply_skin_background_offload(&mut legacy, &skin_path, false).unwrap();
        assert_eq!(legacy["skin_background"], serde_json::json!(""));
        assert_eq!(
            std::fs::read_to_string(&skin_path).unwrap(),
            "data:image/png;base64,BBBB"
        );

        // 4. Full save with explicit "" (allow_clear_skin_bg = true) deletes skin_bg.b64.
        apply_skin_background_offload(&mut legacy, &skin_path, true).unwrap();
        assert!(!skin_path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn portable_reveal_raw_rejects_parent_dir_traversal_and_symlinks() {
        use super::validate_portable_reveal_raw_under;

        let base = std::env::temp_dir().join(format!(
            "ripley-reveal-raw-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("data/wallets")).unwrap();
        let root = std::fs::canonicalize(&base).unwrap();

        let wallets = root.join("data/wallets");
        let verified = validate_portable_reveal_raw_under(&root, &wallets).unwrap();
        assert_eq!(verified, wallets);

        // Differently-cased root prefix MUST be rejected (prevents sibling-dir bypass on case-sensitive volumes).
        let wrong_case_root = root
            .parent()
            .unwrap()
            .join(root.file_name().unwrap().to_string_lossy().to_uppercase());
        assert!(validate_portable_reveal_raw_under(&root, &wrong_case_root.join("data/wallets")).is_err());

        // Raw `..` traversal MUST be rejected even when lexically normalizing back into root.
        let dotted = root.join("data").join("wallets").join("..").join("wallets");
        assert!(validate_portable_reveal_raw_under(&root, &dotted).is_err());

        #[cfg(unix)]
        {
            std::fs::write(wallets.join("notes.txt"), b"ok").unwrap();
            let link = root.join("data/dir_symlink");
            std::os::unix::fs::symlink(&wallets, &link).unwrap();
            assert!(validate_portable_reveal_raw_under(&root, &link).is_err());
            assert!(validate_portable_reveal_raw_under(&root, &link.join("notes.txt")).is_err());
            let via_symlink_dotdot = link.join("..").join("wallets");
            assert!(validate_portable_reveal_raw_under(&root, &via_symlink_dotdot).is_err());
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn trusted_local_url_accepts_only_local_app_origins() {
        let u = |s: &str| s.parse::<tauri::Url>().unwrap();
        for ok in [
            "ros://local/index.html",
            "ros://localhost/index.html",
            "tauri://localhost/index.html",
            "http://tauri.localhost/index.html",
            "https://tauri.localhost/index.html",
            "http://ros.localhost/index.html",
            "https://ros.localhost/index.html",
        ] {
            assert!(
                super::is_trusted_local_url(&u(ok)),
                "expected local origin to be trusted: {ok}"
            );
        }
        for bad in [
            "https://app.ros.rip/",
            "https://app.ros.rip/wallet",
            "https://evil.example/",
            "https://tauri.localhost.evil/",
            "https://ros.localhost.evil/",
            "http://user:pass@tauri.localhost/",
            "https://tauri.localhost:8443/",
            "ros://local:8080/index.html",
            "ros://evil.example/index.html",
        ] {
            assert!(
                !super::is_trusted_local_url(&u(bad)),
                "expected remote/malformed origin to be rejected: {bad}"
            );
        }

        // Authorized routing URLs accept trusted local origins PLUS the pinned beta shell
        // origin https://app.ros.rip (no custom port, no credentials, never http://).
        assert!(super::is_authorized_routing_url(&u("ros://local/index.html")));
        assert!(super::is_authorized_routing_url(&u("https://app.ros.rip/")));
        assert!(super::is_authorized_routing_url(&u("https://app.ros.rip/settings")));
        for bad_route in [
            "http://app.ros.rip/",
            "https://app.ros.rip:8443/",
            "https://user:pass@app.ros.rip/",
            "https://app.ros.rip.evil.example/",
            "https://evil.example/",
        ] {
            assert!(
                !super::is_authorized_routing_url(&u(bad_route)),
                "expected unauthorized routing origin to be rejected: {bad_route}"
            );
        }
    }

    #[test]
    fn routing_change_detection_flags_tor_downgrade_and_proxy_edits() {
        let on_disk = serde_json::json!({
            "routingMode": "tor",
            "systemProxyAddress": "127.0.0.1:9050"
        });

        // Unchanged UI-only save
        let same = super::detect_routing_change(
            Some(&on_disk),
            &serde_json::json!({
                "routingMode": "tor",
                "systemProxyAddress": "127.0.0.1:9050",
                "theme": "amber"
            }),
        )
        .unwrap();
        assert!(!same.any_changed());
        assert!(!same.requires_local_confirmation());

        // Downgrading Tor -> clearnet
        let to_clearnet = super::detect_routing_change(
            Some(&on_disk),
            &serde_json::json!({
                "routingMode": "clearnet",
                "systemProxyAddress": "127.0.0.1:9050"
            }),
        )
        .unwrap();
        assert!(to_clearnet.any_changed());
        assert!(to_clearnet.requires_local_confirmation());

        // Switching clearnet -> tor without changing proxy does not weaken privacy
        let clearnet_disk = serde_json::json!({ "routingMode": "clearnet" });
        let upgrade_to_tor = super::detect_routing_change(
            Some(&clearnet_disk),
            &serde_json::json!({ "routingMode": "tor" }),
        )
        .unwrap();
        assert!(upgrade_to_tor.any_changed());
        assert!(!upgrade_to_tor.requires_local_confirmation());

        // Changing systemProxyAddress
        let proxy_edit = super::detect_routing_change(
            Some(&on_disk),
            &serde_json::json!({
                "routingMode": "tor",
                "systemProxyAddress": "socks5://10.0.0.2:9050"
            }),
        )
        .unwrap();
        assert!(proxy_edit.any_changed());
        assert!(proxy_edit.requires_local_confirmation());

        // Reject invalid proxy schemes & control chars
        assert!(super::validate_system_proxy_address("file:///etc/passwd").is_err());
        assert!(super::validate_system_proxy_address("127.0.0.1:9050\r\n").is_err());
        assert!(super::validate_system_proxy_address("socks5h://127.0.0.1:9050").is_ok());
    }
}
