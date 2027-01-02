//! Native wallpaper file store (RipleyOS `platform.wallpaper` capability).
//!
//! The renderer keeps wallpaper BYTES in its own IndexedDB; this store is a rev-addressed on-disk
//! cache so the webview can STREAM the image via the asset protocol instead of holding a multi-MB
//! blob on the JS heap. Files live under `$APPDATA/wallpapers/<key>.<rev>.img`; the same key+rev
//! always names the same bytes (the renderer bumps rev whenever a new image is applied), so saving
//! a rev prunes every other rev of that key. Plaintext by design — it is the user's own wallpaper,
//! painted on screen; nothing secret rides in here.

use std::fs;
use std::path::PathBuf;
use tauri::AppHandle;

/// Key → filesystem-safe stem. The renderer sends keys like `wallpaper:lumen`; anything outside
/// [A-Za-z0-9_-] becomes '_' so a hostile key can never traverse out of the wallpapers dir.
fn sanitize(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn dir(app: &AppHandle) -> Result<PathBuf, String> {
    let d = crate::paths::data_dir(app)?.join("wallpapers");
    crate::paths::ensure_app_subdir(&d).map_err(|e| format!("mkdir: {e}"))?;
    Ok(d)
}

fn file_for(app: &AppHandle, key: &str, rev: u64) -> Result<PathBuf, String> {
    Ok(dir(app)?.join(format!("{}.{}.img", sanitize(key), rev)))
}

/// Resolve an already-saved wallpaper path inside `$APPDATA/wallpapers/` for native host use
/// (e.g. syncing RipleyOS's active wallpaper to Android's `WallpaperManager`).
#[cfg(target_os = "android")]
pub(crate) fn resolve_stored_file(
    app: &AppHandle,
    key: &str,
    rev: u64,
) -> Result<Option<PathBuf>, String> {
    let path = file_for(app, key, rev)?;
    Ok(path.is_file().then_some(path))
}

/// Remove every stored rev of `key` except `keep` (u64::MAX ⇒ remove all).
fn prune(app: &AppHandle, key: &str, keep: u64) -> Result<(), String> {
    let stem = sanitize(key);
    let keep_name = format!("{stem}.{keep}.img");
    for entry in fs::read_dir(dir(app)?)
        .map_err(|e| e.to_string())?
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(&format!("{stem}.")) && name.ends_with(".img") && name != keep_name {
            let _ = crate::paths::remove_confined_file(&entry.path());
        }
    }
    Ok(())
}

/// At most this many stored images in total (10 skins today). The RipleyOS remote window
/// (app.ros.rip) is granted this store, so its disk use must be bounded even for a hostile page
/// inventing keys: 16 × MAX_WALLPAPER_BYTES ≈ 320 MB worst case.
const MAX_WALLPAPER_FILES: usize = 16;

/// Which files to delete so at most `cap` remain: the oldest first, never `keep`.
fn over_cap(mut files: Vec<(String, std::time::SystemTime)>, keep: &str, cap: usize) -> Vec<String> {
    if files.len() <= cap {
        return vec![];
    }
    files.sort_by_key(|(_, t)| *t);
    let excess = files.len() - cap;
    files.into_iter().map(|(n, _)| n).filter(|n| n != keep).take(excess).collect()
}

/// Evict the oldest images beyond MAX_WALLPAPER_FILES (best-effort).
fn enforce_cap(app: &AppHandle, keep: &str) -> Result<(), String> {
    let d = dir(app)?;
    let files = fs::read_dir(&d)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let t = e.metadata().and_then(|m| m.modified()).ok()?;
            // .img.tmp too: a crash mid-write leaves one, and it must count against the cap.
            (name.ends_with(".img") || name.ends_with(".img.tmp")).then_some((name, t))
        })
        .collect();
    for name in over_cap(files, keep, MAX_WALLPAPER_FILES) {
        let _ = crate::paths::remove_confined_file(&d.join(name));
    }
    Ok(())
}

/// Save raw image bytes for key@rev, pruning older revs. Body is the RAW request payload
/// (`invoke(cmd, bytes, { headers })` on the JS side) — never base64, never a JSON array.
#[tauri::command]
pub async fn wallpaper_save(
    app: AppHandle,
    request: tauri::ipc::Request<'_>,
) -> Result<String, String> {
    let headers = request.headers();
    let key = headers
        .get("x-wp-key")
        .and_then(|v| v.to_str().ok())
        .ok_or("missing x-wp-key header")?
        .to_string();
    let rev: u64 = headers
        .get("x-wp-rev")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or("missing/invalid x-wp-rev header")?;
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err("raw body required".into());
    };
    if bytes.is_empty() {
        return Err("empty body".into());
    }
    // Defence-in-depth cap (only the Pro-gated Wallpaper app calls this today, but a capability
    // should bound its own inputs). Generous vs select_background_image's 5MB: the renderer has
    // already downscaled, so anything near this is hostile, not a photo.
    const MAX_WALLPAPER_BYTES: usize = 20 * 1024 * 1024;
    if bytes.len() > MAX_WALLPAPER_BYTES {
        return Err("image exceeds the 20 MB limit".into());
    }
    let path = file_for(&app, &key, rev)?;
    // Atomic confined write (random-suffixed temp + rename): never leaves a partial file.
    crate::paths::write_atomic_confined(&path, bytes, false)?;
    let _ = prune(&app, &key, rev);
    let keep = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let _ = enforce_cap(&app, &keep);
    Ok(path.to_string_lossy().to_string())
}

/// Absolute path for key@rev if that exact rev exists on disk, else None (renderer then saves).
#[tauri::command]
pub async fn wallpaper_url(
    app: AppHandle,
    key: String,
    rev: u64,
) -> Result<Option<String>, String> {
    let path = file_for(&app, &key, rev)?;
    // Verify via confined open (rejects symlinks, hardlinks, and FIFOs in Portable Mode).
    let exists = if crate::paths::is_portable() {
        crate::paths::open_confined_read(&path).is_ok()
    } else {
        path.is_file()
    };
    Ok(exists.then(|| path.to_string_lossy().to_string()))
}

/// Delete every stored rev of `key`.
#[tauri::command]
pub async fn wallpaper_clear(app: AppHandle, key: String) -> Result<(), String> {
    prune(&app, &key, u64::MAX)
}

#[cfg(test)]
mod cap_tests {
    use super::over_cap;
    use std::time::{Duration, UNIX_EPOCH};

    fn at(n: &str, secs: u64) -> (String, std::time::SystemTime) {
        (n.to_string(), UNIX_EPOCH + Duration::from_secs(secs))
    }

    #[test]
    fn evicts_oldest_beyond_the_cap_and_never_the_new_file() {
        assert!(over_cap(vec![at("a", 1), at("b", 2)], "b", 2).is_empty());
        assert_eq!(over_cap(vec![at("c", 3), at("a", 1), at("b", 2)], "c", 2), vec!["a"]);
        // The just-written file is protected even when its mtime is the oldest (clock skew).
        assert_eq!(over_cap(vec![at("new", 0), at("a", 1), at("b", 2)], "new", 2), vec!["a"]);
        assert_eq!(over_cap((0..20).map(|i| at(&format!("k{i}"), i)).collect(), "k19", 16).len(), 4);
    }
}

