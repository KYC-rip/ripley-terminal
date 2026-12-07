//! Wallet-session failure marker (goal #596).
//!
//! When a wallet session dies — `unlock`/`open` throws in the renderer, or the
//! WebKitWebProcess crashes underneath the UI — we persist a small marker file
//! in the app data dir. On the next launch:
//!
//!  * the watch-tier boot scan (see `desktop.rs` watchSync branch) is gated on
//!    the marker: a recently-failed session skips the automatic re-scan, and
//!    repeated failures back off (one retry per 24 h after 3 consecutive
//!    failures) so a crash loop can never become a boot-loop;
//!  * the renderer queries the marker at boot and presents a recovery/reset
//!    screen instead of auto-replaying the wallet flow.
//!
//! The core logic below is pure path-based (no `AppHandle`) so it is unit
//! testable on any host.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// File name of the marker inside the app data dir.
pub const MARKER_FILE: &str = "wallet_session_failure.json";

/// After this many consecutive failures the automatic boot scan is only
/// retried once per [`BOOT_SCAN_RETRY_SECS`].
pub const BOOT_SCAN_FAILURE_THRESHOLD: u32 = 3;

/// One retry window for the boot scan once the failure threshold is reached.
pub const BOOT_SCAN_RETRY_SECS: u64 = 24 * 60 * 60;

/// Maximum length of the stored reason string (keeps the file small).
const MAX_REASON_LEN: usize = 500;

/// Persisted state of a failed wallet session.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct WalletSessionFailure {
    /// Unix seconds when the failure was last recorded.
    pub failed_at: u64,
    /// Consecutive failures without an intervening success.
    pub consecutive_failures: u32,
    /// Short human-readable reason for the last failure.
    pub last_reason: String,
}

/// Path of the marker file for a given data dir.
pub fn marker_path(dir: &Path) -> PathBuf {
    dir.join(MARKER_FILE)
}

/// Read the marker; returns `None` when absent or unreadable/corrupt (a
/// corrupt marker must never block the app — treat it as "no recorded
/// failure" and let the next success clear it).
pub fn load_failure(dir: &Path) -> Option<WalletSessionFailure> {
    let raw = std::fs::read_to_string(marker_path(dir)).ok()?;
    serde_json::from_str::<WalletSessionFailure>(&raw).ok()
}

/// Record a failed wallet session: increments the consecutive-failure count
/// (saturating), stamps the time, truncates the reason, and writes the file.
/// Best-effort: returns the new state even if the write fails.
pub fn record_failure(dir: &Path, reason: &str) -> WalletSessionFailure {
    let mut state = load_failure(dir).unwrap_or_default();
    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
    state.failed_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    state.last_reason = reason.chars().take(MAX_REASON_LEN).collect();
    if let Err(e) = std::fs::create_dir_all(dir).and_then(|_| {
        std::fs::write(
            marker_path(dir),
            serde_json::to_vec_pretty(&state).unwrap_or_default(),
        )
    }) {
        log::warn!("[session-guard] failed to persist wallet-session marker: {e}");
    }
    state
}

/// Clear the marker (a successful unlock, or an explicit user reset).
pub fn clear_failure(dir: &Path) {
    match std::fs::remove_file(marker_path(dir)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("[session-guard] failed to clear wallet-session marker: {e}"),
    }
}

/// Gate for the watch-tier boot scan: a recorded failure skips the scan (the
/// previous session just died — replaying it on boot is the crash loop), and
/// once [`BOOT_SCAN_FAILURE_THRESHOLD`] consecutive failures are recorded the
/// scan is retried only after [`BOOT_SCAN_RETRY_SECS`] (one retry per 24 h).
/// `now` is injected for testability.
pub fn boot_scan_allowed(dir: &Path, now: u64) -> bool {
    match load_failure(dir) {
        None => true,
        Some(f) => {
            if f.consecutive_failures < BOOT_SCAN_FAILURE_THRESHOLD {
                false
            } else {
                now.saturating_sub(f.failed_at) >= BOOT_SCAN_RETRY_SECS
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ripley-session-guard-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn no_marker_means_boot_scan_allowed() {
        let dir = tmp_dir("clean");
        assert!(load_failure(&dir).is_none());
        assert!(boot_scan_allowed(&dir, 0));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn record_failure_increments_and_persists() {
        let dir = tmp_dir("increment");
        let first = record_failure(&dir, "web process crashed");
        assert_eq!(first.consecutive_failures, 1);
        assert_eq!(first.last_reason, "web process crashed");
        let second = record_failure(&dir, "unlock threw: UPLINK_TIMEOUT");
        assert_eq!(second.consecutive_failures, 2);
        // Round-trips through the file.
        let loaded = load_failure(&dir).expect("marker persisted");
        assert_eq!(loaded.consecutive_failures, 2);
        assert_eq!(loaded.last_reason, "unlock threw: UPLINK_TIMEOUT");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn clear_failure_removes_marker() {
        let dir = tmp_dir("clear");
        record_failure(&dir, "x");
        clear_failure(&dir);
        assert!(load_failure(&dir).is_none());
        // Clearing a nonexistent marker is a no-op, not an error.
        clear_failure(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_marker_is_treated_as_clean() {
        let dir = tmp_dir("corrupt");
        std::fs::write(marker_path(&dir), b"{not json").unwrap();
        assert!(load_failure(&dir).is_none());
        assert!(boot_scan_allowed(&dir, 0));
        // A fresh record overwrites the corrupt file.
        let state = record_failure(&dir, "recovered write");
        assert_eq!(state.consecutive_failures, 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn boot_scan_gates_on_recent_failure_and_backs_off() {
        let dir = tmp_dir("gate");
        // Anchor on the failure's own timestamp (record_failure stamps real time;
        // an arbitrary small `now` would saturate to 0 and defeat the window).
        let first = record_failure(&dir, "first");
        let now = first.failed_at;
        // 1-2 consecutive failures: boot scan skipped immediately.
        assert!(!boot_scan_allowed(&dir, now));
        record_failure(&dir, "second");
        assert!(!boot_scan_allowed(&dir, now));
        // 3rd failure: still skipped, but a retry is allowed after 24 h.
        record_failure(&dir, "third");
        assert!(!boot_scan_allowed(&dir, now));
        assert!(boot_scan_allowed(&dir, now + BOOT_SCAN_RETRY_SECS));
        // Within the retry window it stays blocked.
        assert!(!boot_scan_allowed(&dir, now + BOOT_SCAN_RETRY_SECS - 1));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reason_is_truncated() {
        let dir = tmp_dir("truncate");
        let long = "x".repeat(MAX_REASON_LEN + 100);
        let state = record_failure(&dir, &long);
        assert_eq!(state.last_reason.len(), MAX_REASON_LEN);
        std::fs::remove_dir_all(&dir).ok();
    }
}