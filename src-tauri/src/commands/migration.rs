//! Shared Tauri IPC commands for Sovereign Full-Device Migration (Desktop & Android).
//!
//! Zero-cloud, zero-CLI device-to-device transfer of all Monero vaults + synced `.cache`
//! files + identities + XMR402/swap metadata + portable `ros-kv` records.
//!
//! FUND SAFETY (F-207):
//! - Never granted in `ros_remote.json` (local/OTA verified bundle & Android only).
//! - Exporting, starting a LAN transfer, importing an archive, and applying a LAN transfer
//!   each require an explicit native OS confirmation dialog (`tauri_plugin_dialog`) that
//!   renderer JavaScript cannot spoof or bypass.

use base64::Engine as _;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::migration::{self, LanFetchedTransfer, LanSessionInfo, MigrationPreview};
use crate::wallet::WalletState;

#[cfg(target_os = "android")]
type CallerWebview = tauri::WebviewWindow;
#[cfg(not(target_os = "android"))]
type CallerWebview = tauri::Webview;

#[cfg(target_os = "android")]
fn check_origin(webview: &CallerWebview) -> Result<(), String> {
    crate::require_local(webview)
}

#[cfg(not(target_os = "android"))]
fn check_origin(webview: &CallerWebview) -> Result<(), String> {
    // Only main / ros webviews may invoke migration — never child embeds (ros-embed / xapp).
    // Uses `tauri::Webview` (not `WebviewWindow`) because attaching a child embed makes
    // `window.is_webview_window()` false in Tauri v2, which would reject `WebviewWindow` args.
    if matches!(webview.label(), "main" | "ros") {
        Ok(())
    } else {
        Err("Migration is only allowed from the primary RipleyOS window".into())
    }
}

/// Mandatory OS-level user confirmation gate for sovereign migration exports & imports.
/// Runs on a blocking worker thread so the async executor is never stalled while waiting.
async fn confirm_migration_dialog(
    app: &AppHandle,
    title: &'static str,
    message: &'static str,
    approve_label: &'static str,
) -> Result<(), String> {
    let handle = app.clone();
    let approved = tauri::async_runtime::spawn_blocking(move || {
        handle
            .dialog()
            .message(message)
            .title(title)
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                approve_label.into(),
                "Cancel".into(),
            ))
            .blocking_show()
    })
    .await
    .map_err(|_| "migration confirmation worker failed".to_string())?;

    if approved {
        Ok(())
    } else {
        Err(format!("{title} cancelled"))
    }
}

#[tauri::command]
pub async fn migration_export_bundle(
    app: AppHandle,
    webview: CallerWebview,
    passphrase: String,
) -> Result<Value, String> {
    check_origin(&webview)?;
    confirm_migration_dialog(
        &app,
        "Export Device Migration Archive",
        "Export ALL encrypted wallets, seeds, Nostr keys, Mail, Vault items, and settings into a .ripley-migrate archive?\n\nAnyone with this file and its passphrase can access your accounts. Only continue if you personally initiated this export.",
        "Export Archive",
    )
    .await?;
    let data_dir = crate::paths::data_dir(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        let bundle = migration::pack_bundle(&data_dir)?;
        let encrypted = migration::encrypt_with_passphrase(&bundle, &passphrase)?;
        let preview = migration::preview_bundle(&bundle, encrypted.len());
        let b64 = base64::engine::general_purpose::STANDARD.encode(&encrypted);
        let ts = chrono::Utc::now().format("%Y%m%d-%H%M");
        Ok::<Value, String>(json!({
            "filename": format!("ripley-device-{ts}.ripley-migrate"),
            "base64": b64,
            "preview": preview,
        }))
    })
    .await
    .map_err(|_| "migration worker failed".to_string())?
}

#[tauri::command]
pub async fn migration_inspect_bundle(
    webview: CallerWebview,
    base64_data: String,
    passphrase: String,
) -> Result<MigrationPreview, String> {
    check_origin(&webview)?;
    tauri::async_runtime::spawn_blocking(move || {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(base64_data.trim())
            .map_err(|e| format!("invalid archive encoding: {e}"))?;
        let bundle = migration::decrypt_with_passphrase(&raw, &passphrase)?;
        Ok(migration::preview_bundle(&bundle, raw.len()))
    })
    .await
    .map_err(|_| "migration worker failed".to_string())?
}

#[tauri::command]
pub async fn migration_import_bundle(
    app: AppHandle,
    webview: CallerWebview,
    base64_data: String,
    passphrase: String,
) -> Result<MigrationPreview, String> {
    check_origin(&webview)?;
    confirm_migration_dialog(
        &app,
        "Import Device Migration Archive",
        "Import this .ripley-migrate archive onto this device?\n\nExisting wallets with matching IDs and RipleyOS state on this device will be overwritten by the imported bundle. Only continue if you trust this archive.",
        "Import Bundle",
    )
    .await?;
    if let Some(ws) = app.try_state::<WalletState>() {
        ws.lock().await;
    }
    let data_dir = crate::paths::data_dir(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(base64_data.trim())
            .map_err(|e| format!("invalid archive encoding: {e}"))?;
        let bundle = migration::decrypt_with_passphrase(&raw, &passphrase)?;
        let mut preview = migration::apply_bundle(&data_dir, &bundle)?;
        preview.bundle_bytes = raw.len();
        Ok(preview)
    })
    .await
    .map_err(|_| "migration worker failed".to_string())?
}

#[tauri::command]
pub async fn migration_lan_start(
    app: AppHandle,
    webview: CallerWebview,
) -> Result<LanSessionInfo, String> {
    check_origin(&webview)?;
    confirm_migration_dialog(
        &app,
        "Start LAN Device Migration",
        "Start a local Wi-Fi transfer of ALL encrypted wallets, seeds, Nostr keys, and RipleyOS data?\n\nAnyone who scans the displayed QR code on your local network can receive this device bundle. Only continue if you personally initiated this transfer.",
        "Start LAN Transfer",
    )
    .await?;
    let data_dir = crate::paths::data_dir(&app)?;
    migration::start_managed_lan_sender(&data_dir).await
}

#[tauri::command]
pub async fn migration_lan_stop(webview: CallerWebview) -> Result<Value, String> {
    check_origin(&webview)?;
    migration::stop_managed_lan_sender();
    Ok(json!({ "stopped": true }))
}

#[tauri::command]
pub async fn migration_lan_fetch(
    webview: CallerWebview,
    uri: String,
) -> Result<LanFetchedTransfer, String> {
    check_origin(&webview)?;
    migration::fetch_and_stage_lan(&uri).await
}

#[tauri::command]
pub async fn migration_lan_apply(
    app: AppHandle,
    webview: CallerWebview,
    transfer_id: String,
) -> Result<MigrationPreview, String> {
    check_origin(&webview)?;
    confirm_migration_dialog(
        &app,
        "Apply LAN Device Migration",
        "Apply the staged LAN device migration onto this device?\n\nVerify the 6-character SAS verification code matches your source device before approving. Existing matching wallets and RipleyOS state on this device will be overwritten.",
        "Apply Migration",
    )
    .await?;
    if let Some(ws) = app.try_state::<WalletState>() {
        ws.lock().await;
    }
    let data_dir = crate::paths::data_dir(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        migration::apply_staged_lan(&data_dir, &transfer_id)
    })
    .await
    .map_err(|_| "migration worker failed".to_string())?
}
