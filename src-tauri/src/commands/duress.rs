//! Sovereign Duress Wipe (`duress_wipe_all`, F-204) across Desktop & Android.
//!
//! Invoked when the user enters their configured Duress Passcode on the RipleyOS lock
//! screen (or triggers an emergency panic wipe). Immediately zeroes all in-memory keys
//! and grants, stops background scanners / AgentGateway / LAN migration / child WebViews,
//! purges OS Keychain / Android Keystore & NIP-55 secrets, and zero-overwrites + unlinks
//! persistent state via `crate::paths::*`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde_json::json;
use tauri::{AppHandle, Manager};

use crate::commands::config::CallerWebview;
use crate::wallet::WalletState;

fn check_origin(webview: &CallerWebview) -> Result<(), String> {
    crate::commands::config::require_trusted_local_webview(webview, "Duress wipe")
}

/// Overwrite a regular file's bytes with zeros in-place (without following symlinks)
/// before unlinking it via `crate::paths::remove_confined_file`.
pub(crate) fn shred_and_remove_file(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_file() {
        let len = meta.len();
        if len > 0 {
            let mut opts = OpenOptions::new();
            opts.write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.custom_flags(libc::O_NOFOLLOW);
            }
            if let Ok(mut f) = opts.open(path) {
                let zeros = [0u8; 65536];
                // Cap synchronous zero-fill pass at 64 MiB per file so duress wipe never stalls.
                let mut remaining = len.min(64 * 1024 * 1024) as usize;
                while remaining > 0 {
                    let chunk = remaining.min(zeros.len());
                    if f.write_all(&zeros[..chunk]).is_err() {
                        break;
                    }
                    remaining -= chunk;
                }
                let _ = f.sync_all();
            }
        }
    }
    let _ = crate::paths::remove_confined_file(path);
}

/// Recursively shred and remove regular files inside a confined directory tree.
pub(crate) fn shred_dir_contents(dir: &Path, remove_dir_itself: bool) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(em) = fs::symlink_metadata(&p) else {
                continue;
            };
            if em.file_type().is_symlink() {
                let _ = fs::remove_file(&p);
            } else if em.is_dir() {
                shred_dir_contents(&p, true);
            } else {
                shred_and_remove_file(&p);
            }
        }
    }
    if remove_dir_itself {
        let _ = fs::remove_dir(dir);
    }
}

/// Sanitize `config.json` under `crate::paths::config_lock()` during a duress wipe:
/// disables `watchSync`, strips `agent_config`, `skin_background`, `bootApp`, `lastApp`,
/// and custom node/Esplora LAN URLs while PRESERVING `routingMode`, `systemProxyAddress`,
/// `ui_mode`, and `ros_source` so a Tor / Whonix / custom-proxy user never leaks their IP
/// over clearnet immediately after a duress wipe.
pub(crate) fn sanitize_config_on_duress(data_dir: &Path) {
    let Ok(_guard) = crate::paths::config_lock().lock() else {
        return;
    };
    let cfg_path = data_dir.join("config.json");
    let Ok(Some(raw)) = crate::paths::read_confined_to_string_optional(&cfg_path) else {
        return;
    };
    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        shred_and_remove_file(&cfg_path);
        return;
    };
    let Some(obj) = val.as_object_mut() else {
        shred_and_remove_file(&cfg_path);
        return;
    };

    obj.insert("watchSync".to_string(), json!(false));
    obj.insert("watchSyncAsked".to_string(), json!(false));
    obj.insert("watchSyncKeychainExplained".to_string(), json!(false));
    obj.insert("sync_all_wallets".to_string(), json!(false));
    obj.insert("skin_background".to_string(), json!(""));
    for secret_or_personal_key in [
        "agent_config",
        "bootApp",
        "lastApp",
        "appIcon",
        "customNodeAddress",
        "stagenetNodeUrl",
        "esploraBackendUrl",
        "esploraAllowPrivateNode",
    ] {
        obj.remove(secret_or_personal_key);
    }

    if let Ok(serialized) = serde_json::to_string_pretty(&val) {
        let _ = crate::paths::write_atomic_confined(
            &cfg_path,
            serialized.as_bytes(),
            crate::paths::is_portable(),
        );
    }
}

/// Core filesystem wipe under `data_dir` (separated for deterministic unit testing).
/// Always shreds `ros-kv`, `wallpapers`, `xmr402_payments.json`, `ghost_trades.json`,
/// `vigil.json`, `transfer_grants.json`, `skin_bg.b64`, `watch-key.slot`, and `wallets/*.watch`.
/// When `include_vaults` is `true`, also shreds all `wallets/*.vault`, `wallets/*.cache`
/// (including `.stagenet.cache` / `.testnet.cache`), `identities.json`, `active_identity`,
/// `device.key`, and `wallet_session_failure.json`.
pub fn wipe_data_dir(data_dir: &Path, include_vaults: bool) -> Result<(), String> {
    // 1. Wipe ros-kv, wallpapers, and VPN profile cache if present.
    shred_dir_contents(&data_dir.join("ros-kv"), false);
    shred_dir_contents(&data_dir.join("wallpapers"), false);
    shred_dir_contents(&data_dir.join("vpn"), false);

    // 2. Wipe client-side JSON stores & watch-sync slot files.
    for file in [
        "xmr402_payments.json",
        "ghost_trades.json",
        "vigil.json",
        "transfer_grants.json",
        "skin_bg.b64",
        "watch-key.slot",
        "wallet_session_failure.json",
    ] {
        shred_and_remove_file(&data_dir.join(file));
    }

    // 3. Wipe wallets directory: always `.watch` + `.tmp`, and when `include_vaults` is true,
    //    every `.vault` and `.cache` (Mainnet, Stagenet, Testnet) + identities + device.key.
    let wallets_dir = data_dir.join("wallets");
    if wallets_dir.is_dir() {
        if include_vaults {
            shred_dir_contents(&wallets_dir, false);
        } else if let Ok(entries) = fs::read_dir(&wallets_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with(".watch") || name.ends_with(".tmp") {
                    shred_and_remove_file(&p);
                }
            }
        }
    }

    if include_vaults {
        for file in ["identities.json", "active_identity", "device.key"] {
            shred_and_remove_file(&data_dir.join(file));
        }
    }

    // 4. Sanitize config.json (disable watchSync & remove agent_config while preserving Tor/proxy mode).
    sanitize_config_on_duress(data_dir);
    Ok(())
}

#[cfg(target_os = "macos")]
fn purge_macos_auxiliary_datastores(app: &AppHandle) {
    if !crate::commands::system::macos_has_custom_datastore() {
        return;
    }
    let _ = app.run_on_main_thread(|| {
        use block2::RcBlock;
        use objc2_foundation::{NSError, NSUUID};
        use objc2_web_kit::WKWebsiteDataStore;
        let Some(mtm) = objc2::MainThreadMarker::new() else {
            return;
        };
        for store_bytes in [
            crate::commands::xapp::XAPP_STORE_ID,
            crate::commands::system::BROWSER_STORE_ID,
        ] {
            let uuid = NSUUID::from_bytes(store_bytes);
            let done = RcBlock::new(|_err: *mut NSError| {});
            unsafe {
                WKWebsiteDataStore::removeDataStoreForIdentifier_completionHandler(
                    &uuid, &done, mtm,
                );
            }
        }
    });
}

#[tauri::command]
pub async fn duress_wipe_all(
    app: AppHandle,
    webview: CallerWebview,
    include_vaults: Option<bool>,
) -> Result<(), String> {
    check_origin(&webview)?;
    let wipe_vaults = include_vaults.unwrap_or(true);
    let confirm_msg = if wipe_vaults {
        "Permanently shred ALL local wallets, encrypted vaults, seeds, Nostr keys, caches, and RipleyOS data on this device?\n\nThis action is irreversible and cannot be undone."
    } else {
        "Wipe all RipleyOS session data, Nostr keys, wallpapers, and watch-sync credentials on this device? Encrypted wallet vaults will be retained."
    };
    crate::commands::config::confirm_native_dialog(
        &app,
        "Confirm Device Wipe",
        confirm_msg,
        "Wipe Device",
    )
    .await?;

    // 1. Immediately zeroize WalletState RAM keys/outputs/caches, wipe TransferGrantLedger,
    //    stop SyncPool, stop LAN migration, and stop Desktop AgentGateway / LinuxNet / LocalAI.
    if let Some(pool) = app.try_state::<crate::wallet::SyncPool>() {
        pool.stop_all().await;
    }
    if let Some(ws) = app.try_state::<WalletState>() {
        ws.duress_zeroize().await;
    }
    crate::migration::stop_managed_lan_sender();
    crate::migration::clear_staged_lan();

    #[cfg(not(target_os = "android"))]
    {
        if let Some(gw) = app.try_state::<crate::agent::AgentGatewayState>() {
            crate::agent::gateway::stop(&app).await;
            let mut disabled = gw.config().await;
            disabled.enabled = false;
            disabled.bound_grant_id = None;
            disabled.api_key = crate::agent::gateway::gen_key();
            gw.set_config(disabled).await;
        }
        if let Some(net) = app.try_state::<crate::commands::linux_net::LinuxNetState>() {
            net.shutdown().await;
        }
    }

    // 2. Close child/auxiliary WebViews & purge persistent WebView / Keystore / NIP-55 data.
    #[cfg(not(target_os = "android"))]
    {
        let _ = crate::commands::system::browser_embed_close(app.clone());
        let _ = crate::commands::xapp::xapp_close(app.clone());
        for (label, win) in app.windows() {
            if label.starts_with("ros-browser") {
                let _ = win.destroy();
            }
        }
        crate::tor::stop_webview_listener("browser-win");

        for surf in ["browser-win", "browser-embed", "xapp"] {
            if let Some(dir) = crate::paths::webview_dir(surf) {
                shred_dir_contents(&dir, true);
            }
        }
        if let Ok(data_dir) = crate::paths::data_dir(&app) {
            shred_dir_contents(&data_dir.join("xapp-webview"), true);
        }
        #[cfg(target_os = "macos")]
        purge_macos_auxiliary_datastores(&app);
    }

    #[cfg(target_os = "android")]
    {
        crate::android_duress_wipe(&app).await;
    }

    // 3. Zeroize RAM watch/file keys and delete OS Keychain Watch-Sync credentials.
    crate::wallet::device_key::purge_watch_and_file_keys(wipe_vaults).await;

    // 4. Zero-overwrite & delete ros-kv, wallpapers, xmr402_payments, ghost_trades, vigil,
    //    and (when wipe_vaults is true) all wallets/*.vault, wallets/*.cache, and device.key.
    let data_dir = crate::paths::data_dir(&app)?;
    tauri::async_runtime::spawn_blocking(move || wipe_data_dir(&data_dir, wipe_vaults))
        .await
        .map_err(|_| "duress wipe worker failed".to_string())??;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::ros_kv;
    use rand::RngCore;
    use std::path::PathBuf;

    fn temp_data_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        rand::thread_rng().fill_bytes(&mut r);
        let p = std::env::temp_dir().join(format!("ripley-duress-test-{tag}-{}", hex::encode(r)));
        fs::create_dir_all(p.join("wallets")).unwrap();
        fs::create_dir_all(p.join("wallpapers")).unwrap();
        p
    }

    fn populate_fixture(dir: &Path) {
        ros_kv::put(&dir.join("ros-kv"), "ripleyos:wallet:seed:enc:v1", "secret-seed").unwrap();
        ros_kv::put(&dir.join("ros-kv"), "ripleyos:chat:sk", "nostr-secret").unwrap();
        fs::write(dir.join("wallpapers/wp.1.img"), b"wallpaper-bytes").unwrap();
        fs::write(dir.join("xmr402_payments.json"), br#"{"tx1":{"proof":"p"}}"#).unwrap();
        fs::write(dir.join("ghost_trades.json"), br#"{"tx1":{"tradeId":"g"}}"#).unwrap();
        fs::write(dir.join("vigil.json"), br#"{"strike_keys":{"v":"k"}}"#).unwrap();
        fs::write(dir.join("transfer_grants.json"), br#"{"g1":{"armed":true}}"#).unwrap();
        fs::write(dir.join("device.key"), [0xAAu8; 32]).unwrap();
        fs::write(dir.join("identities.json"), br#"[{"id":"w1","name":"Main","created":1}]"#)
            .unwrap();
        fs::write(dir.join("active_identity"), b"w1").unwrap();
        fs::write(dir.join("wallets/w1.vault"), [0xBBu8; 128]).unwrap();
        fs::write(dir.join("wallets/w1.cache"), b"RIPC1cached").unwrap();
        fs::write(dir.join("wallets/w1.stagenet.cache"), b"RIPC1stage").unwrap();
        fs::write(dir.join("wallets/w1.watch"), b"RIPC1watch").unwrap();
        fs::write(
            dir.join("config.json"),
            serde_json::to_string_pretty(&json!({
                "ui_mode": "ros",
                "routingMode": "tor",
                "systemProxyAddress": "10.152.152.10:9050",
                "watchSync": true,
                "agent_config": { "enabled": true, "apiKey": "RG-SECRET" },
                "esploraBackendUrl": "http://192.168.1.50:3002",
                "esploraAllowPrivateNode": true
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn duress_wipe_full_shreds_vaults_caches_kv_wallpapers_and_preserves_tor_routing() {
        let dir = temp_data_dir("full");
        populate_fixture(&dir);

        wipe_data_dir(&dir, true).unwrap();

        assert!(ros_kv::load(&dir.join("ros-kv")).unwrap().is_empty());
        assert!(!dir.join("wallpapers/wp.1.img").exists());
        assert!(!dir.join("xmr402_payments.json").exists());
        assert!(!dir.join("ghost_trades.json").exists());
        assert!(!dir.join("vigil.json").exists());
        assert!(!dir.join("transfer_grants.json").exists());
        assert!(!dir.join("device.key").exists());
        assert!(!dir.join("identities.json").exists());
        assert!(!dir.join("active_identity").exists());
        assert!(!dir.join("wallets/w1.vault").exists());
        assert!(!dir.join("wallets/w1.cache").exists());
        assert!(!dir.join("wallets/w1.stagenet.cache").exists());
        assert!(!dir.join("wallets/w1.watch").exists());

        // Routing mode (Tor / Whonix proxy) MUST stay intact so duress wipe never leaks clearnet IP!
        let cfg: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
        assert_eq!(cfg["routingMode"], "tor");
        assert_eq!(cfg["systemProxyAddress"], "10.152.152.10:9050");
        assert_eq!(cfg["watchSync"], false);
        assert!(cfg.get("agent_config").is_none());
        assert!(cfg.get("esploraBackendUrl").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn duress_wipe_without_vaults_wipes_kv_and_watch_but_retains_encrypted_vaults() {
        let dir = temp_data_dir("keep-vaults");
        populate_fixture(&dir);

        wipe_data_dir(&dir, false).unwrap();

        assert!(ros_kv::load(&dir.join("ros-kv")).unwrap().is_empty());
        assert!(!dir.join("wallpapers/wp.1.img").exists());
        assert!(!dir.join("xmr402_payments.json").exists());
        assert!(!dir.join("wallets/w1.watch").exists());
        // Encrypted Monero .vault retained when include_vaults == Some(false)
        assert!(dir.join("wallets/w1.vault").exists());
        assert!(dir.join("identities.json").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
