//! Portable Mode path resolution, startup containment, exclusive locking,
//! directory-handle-anchored confined file I/O, and deterministic portable relaunch.
//!
//! When Portable Mode is inactive, every path helper delegates directly to
//! Tauri's standard `app.path().app_*_dir()` and standard-mode file/directory
//! permissions and behavior are preserved untouched.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use rand::RngCore;
use tauri::{AppHandle, Manager};

#[cfg(not(target_os = "android"))]
use std::sync::OnceLock;

#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// Shared lock serializing all read-modify-write operations on `data/config.json`
/// (`commands/config.rs` and `agent/gateway.rs`).
static CONFIG_LOCK: Mutex<()> = Mutex::new(());

pub fn config_lock() -> &'static Mutex<()> {
    &CONFIG_LOCK
}

// ============================================================================
// Android pass-through (Portable Mode is desktop-only)
// ============================================================================

#[cfg(target_os = "android")]
pub const fn is_portable() -> bool {
    false
}

#[cfg(target_os = "android")]
pub fn portable_root() -> Option<&'static Path> {
    None
}

#[cfg(target_os = "android")]
pub fn webview_dir(_name: &str) -> Option<PathBuf> {
    None
}

#[cfg(target_os = "android")]
pub fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data dir: {e}"))
}

#[cfg(target_os = "android")]
pub fn cache_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_cache_dir()
        .map_err(|e| format!("Failed to resolve app cache dir: {e}"))
}

#[cfg(target_os = "android")]
pub fn log_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_log_dir()
        .map_err(|e| format!("Failed to resolve app log dir: {e}"))
}

#[cfg(target_os = "android")]
pub fn download_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .download_dir()
        .or_else(|_| app.path().app_cache_dir())
        .map_err(|e| format!("Failed to resolve download dir: {e}"))
}

// ============================================================================
// Desktop Portable Mode state & initialization
// ============================================================================

#[cfg(not(target_os = "android"))]
const APP_IDENTIFIER: &str = "run.ripley.terminal";

#[cfg(not(target_os = "android"))]
const XDG_VARS: [&str; 3] = ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"];

#[cfg(not(target_os = "android"))]
#[derive(Debug, Clone)]
pub struct HostAppDirs {
    pub data: Option<PathBuf>,
    pub config: Option<PathBuf>,
    pub cache: Option<PathBuf>,
    pub local_data: Option<PathBuf>,
    pub log: Option<PathBuf>,
}

#[cfg(not(target_os = "android"))]
impl HostAppDirs {
    pub fn all_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for p in [
            &self.data,
            &self.config,
            &self.cache,
            &self.local_data,
            &self.log,
        ]
        .into_iter()
        .flatten()
        {
            if !out.contains(p) {
                out.push(p.clone());
            }
        }
        out
    }
}

#[cfg(not(target_os = "android"))]
#[derive(Debug)]
struct PortableState {
    root: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    logs: PathBuf,
    webview: PathBuf,
    #[cfg(target_os = "linux")]
    xdg: PathBuf,
    #[cfg(unix)]
    root_fd: OwnedFd,
    /// Original pre-mutation values of `XDG_*_HOME` so `relaunch_portable`
    /// restores the host environment before spawning the child (otherwise the
    /// child captures `<portable_root>/xdg/...` as host dirs and rejects itself).
    original_xdg_env: Vec<(&'static str, Option<OsString>)>,
    host_dirs: HostAppDirs,
    trigger: &'static str,
}

#[cfg(not(target_os = "android"))]
static PORTABLE: OnceLock<PortableState> = OnceLock::new();

/// Exclusive OS lock held on `<portable_root>/.lock` for the entire lifetime of
/// the process. Never manually unlocked before exit so the OS kernel releases it
/// atomically only after all teardown handlers finish.
#[cfg(not(target_os = "android"))]
static PORTABLE_LOCK: Mutex<Option<File>> = Mutex::new(None);

#[cfg(not(target_os = "android"))]
pub fn is_portable() -> bool {
    PORTABLE.get().is_some()
}

#[cfg(not(target_os = "android"))]
pub fn portable_root() -> Option<&'static Path> {
    PORTABLE.get().map(|s| s.root.as_path())
}

#[cfg(not(target_os = "android"))]
pub fn portable_trigger() -> Option<&'static str> {
    PORTABLE.get().map(|s| s.trigger)
}

#[cfg(all(unix, not(target_os = "android")))]
fn portable_root_fd() -> Option<RawFd> {
    PORTABLE.get().map(|s| s.root_fd.as_raw_fd())
}

#[cfg(not(target_os = "android"))]
pub fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    if let Some(s) = PORTABLE.get() {
        return Ok(s.data.clone());
    }
    app.path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data dir: {e}"))
}

/// Resolve the Linux app data directory BEFORE Tauri initializes GTK/WebKit
/// (used by early Wayland crash-recovery fallback in `desktop.rs`).
#[cfg(target_os = "linux")]
pub fn early_data_dir() -> Option<PathBuf> {
    if let Some(s) = PORTABLE.get() {
        return Some(s.data.clone());
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local").join("share"))
        })?;
    Some(base.join("run.ripley.terminal"))
}

#[cfg(not(target_os = "android"))]
pub fn cache_dir(app: &AppHandle) -> Result<PathBuf, String> {
    if let Some(s) = PORTABLE.get() {
        return Ok(s.cache.clone());
    }
    app.path()
        .app_cache_dir()
        .map_err(|e| format!("Failed to resolve app cache dir: {e}"))
}

#[cfg(not(target_os = "android"))]
pub fn log_dir(app: &AppHandle) -> Result<PathBuf, String> {
    if let Some(s) = PORTABLE.get() {
        return Ok(s.logs.clone());
    }
    app.path()
        .app_log_dir()
        .map_err(|e| format!("Failed to resolve app log dir: {e}"))
}

/// Resolve the browser download directory. In Portable Mode, downloads stay strictly
/// confined under `<portable_root>/downloads` so host `~/Downloads` is never touched.
#[cfg(not(target_os = "android"))]
pub fn download_dir(app: &AppHandle) -> Result<PathBuf, String> {
    if let Some(s) = PORTABLE.get() {
        let dir = s.root.join("downloads");
        ensure_app_subdir(&dir)?;
        return Ok(dir);
    }
    let dir = app
        .path()
        .download_dir()
        .map_err(|e| format!("Failed to resolve download dir: {e}"))?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create download dir {}: {e}", dir.display()))?;
    Ok(dir)
}

#[cfg(not(target_os = "android"))]
pub fn arti_state_dir() -> Option<PathBuf> {
    PORTABLE.get().map(|s| s.data.join("arti-state"))
}

#[cfg(not(target_os = "android"))]
pub fn arti_cache_dir() -> Option<PathBuf> {
    PORTABLE.get().map(|s| s.cache.join("arti-cache"))
}

/// Distinct WebView storage directory per surface (`main`, `browser-win`,
/// `browser-embed`, `xapp`, `vpn`). Returns `None` in standard mode.
#[cfg(not(target_os = "android"))]
pub fn webview_dir(name: &str) -> Option<PathBuf> {
    PORTABLE.get().map(|s| s.webview.join(name))
}

#[cfg(not(target_os = "android"))]
pub fn original_host_dirs() -> Option<&'static HostAppDirs> {
    PORTABLE.get().map(|s| &s.host_dirs)
}

/// Lexically normalize `.` and `..` without touching the filesystem.
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push("..");
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

/// Normalize a path even when its leaf (or intermediate) directories do not exist yet:
/// canonicalize the deepest existing ancestor, then append the remaining lexical components.
pub fn normalize_path_preserving_missing(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        lexical_normalize(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        lexical_normalize(&cwd.join(path))
    } else {
        lexical_normalize(path)
    };

    let mut tail: Vec<OsString> = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut result = canon;
            for seg in tail.into_iter().rev() {
                result.push(seg);
            }
            return result;
        }
        match cur.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                match cur.parent() {
                    Some(parent) if parent != cur => cur = parent,
                    _ => break,
                }
            }
            None => break,
        }
    }
    abs
}

fn component_eq_fs(a: &Component<'_>, b: &Component<'_>, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return a == b;
    }
    match (a, b) {
        (Component::Normal(x), Component::Normal(y)) => x
            .to_string_lossy()
            .eq_ignore_ascii_case(&y.to_string_lossy()),
        (Component::Prefix(x), Component::Prefix(y)) => x
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&y.as_os_str().to_string_lossy()),
        _ => a == b,
    }
}

fn starts_with_fs(path: &Path, prefix: &Path, case_insensitive: bool) -> bool {
    let mut p_it = path.components();
    for pre in prefix.components() {
        match p_it.next() {
            Some(cur) if component_eq_fs(&cur, &pre, case_insensitive) => {}
            _ => return false,
        }
    }
    true
}

/// Returns `true` if `a` and `b` are equal, or either is an ancestor of the other,
/// respecting platform filesystem case sensitivity (case-insensitive on Windows & macOS).
pub fn paths_overlap_with_case(a: &Path, b: &Path, case_insensitive: bool) -> bool {
    starts_with_fs(a, b, case_insensitive) || starts_with_fs(b, a, case_insensitive)
}

pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    let case_insensitive = cfg!(any(target_os = "windows", target_os = "macos"));
    paths_overlap_with_case(a, b, case_insensitive)
}

/// Windows constants for reparse / directory / share checks.
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
#[cfg(windows)]
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
#[cfg(windows)]
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
#[cfg(windows)]
const FILE_SHARE_READ: u32 = 0x0000_0001;
#[cfg(windows)]
const FILE_SHARE_WRITE: u32 = 0x0000_0002;

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// On macOS, `/var -> private/var`, `/tmp -> private/tmp`, and `/etc -> private/etc`
/// are immutable OS root aliases. Allow them ONLY when encountered as strict ancestors
/// (never as the portable root itself) and pointing to their canonical `/private/...` target.
fn is_known_os_root_alias(prefix: &Path, target: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        if prefix == target {
            return false;
        }
        let expected = if prefix == Path::new("/var") {
            "private/var"
        } else if prefix == Path::new("/tmp") {
            "private/tmp"
        } else if prefix == Path::new("/etc") {
            "private/etc"
        } else {
            return false;
        };
        if let Ok(link) = fs::read_link(prefix) {
            let link_str = link.to_string_lossy();
            return link_str == expected || link_str == format!("/{expected}");
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (prefix, target);
    false
}

/// Pre-canonicalization component-wise validation: walks EVERY existing component
/// from filesystem root down to `target` using `symlink_metadata()` BEFORE any
/// canonicalization, rejecting symlinks, Windows reparse points, and non-directory
/// intermediate entries.
pub fn validate_no_symlinks_from_root(
    target: &Path,
    expect_dir_if_exists: bool,
) -> Result<(), String> {
    let norm = lexical_normalize(target);
    if !norm.is_absolute() {
        return Err(format!(
            "Portable path must be absolute: {}",
            target.display()
        ));
    }

    let mut prefix = PathBuf::new();
    let comps: Vec<Component<'_>> = norm.components().collect();
    let last_idx = comps.len().saturating_sub(1);

    for (idx, comp) in comps.iter().enumerate() {
        prefix.push(comp.as_os_str());
        if matches!(comp, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) => {
                if is_symlink_or_reparse(&meta) {
                    if is_known_os_root_alias(&prefix, &norm) {
                        continue;
                    }
                    return Err(format!(
                        "Refusing symlink or reparse point in portable path: {}",
                        prefix.display()
                    ));
                }
                let is_last = idx == last_idx;
                if (!is_last || expect_dir_if_exists) && !meta.file_type().is_dir() {
                    return Err(format!(
                        "Expected directory in portable path, found non-directory: {}",
                        prefix.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                break;
            }
            Err(e) => {
                return Err(format!(
                    "Cannot inspect portable path component {}: {e}",
                    prefix.display()
                ));
            }
        }
    }
    Ok(())
}

// ============================================================================
// Platform File Identity & Directory-Handle Confined Primitives
// ============================================================================

/// Platform-specific stable opened-file identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    volume_serial: u32,
    #[cfg(windows)]
    index_high: u32,
    #[cfg(windows)]
    index_low: u32,
}

#[cfg(windows)]
#[repr(C)]
struct FileTime {
    dw_low_date_time: u32,
    dw_high_date_time: u32,
}

#[cfg(windows)]
#[repr(C)]
struct ByHandleFileInformation {
    dw_file_attributes: u32,
    ft_creation_time: FileTime,
    ft_last_access_time: FileTime,
    ft_last_write_time: FileTime,
    dw_volume_serial_number: u32,
    n_file_size_high: u32,
    n_file_size_low: u32,
    n_number_of_links: u32,
    n_file_index_high: u32,
    n_file_index_low: u32,
}

#[cfg(windows)]
extern "system" {
    fn GetFileInformationByHandle(
        h_file: *mut std::ffi::c_void,
        lp_file_information: *mut ByHandleFileInformation,
    ) -> i32;
    fn GetFinalPathNameByHandleW(
        h_file: *mut std::ffi::c_void,
        lpsz_file_path: *mut u16,
        cch_file_path: u32,
        dw_flags: u32,
    ) -> u32;
}

/// Resolve the kernel's true canonical path for an ALREADY-OPENED Windows handle.
/// Checking this AFTER opening closes ancestor-swap TOCTOU races on Windows.
#[cfg(windows)]
pub fn windows_final_path_for_file(file: &File) -> Result<PathBuf, String> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    // FILE_NAME_NORMALIZED (0x0) | VOLUME_NAME_DOS (0x0)
    let raw = file.as_raw_handle();
    let needed = unsafe { GetFinalPathNameByHandleW(raw, std::ptr::null_mut(), 0, 0) };
    if needed == 0 {
        return Err(format!(
            "GetFinalPathNameByHandleW sizing failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut buf = vec![0u16; needed as usize + 1];
    let written =
        unsafe { GetFinalPathNameByHandleW(raw, buf.as_mut_ptr(), buf.len() as u32, 0) };
    if written == 0 || written as usize >= buf.len() {
        return Err(format!(
            "GetFinalPathNameByHandleW failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..written as usize])))
}

#[cfg(windows)]
fn verify_windows_handle_confined(canonical_root: &Path, file: &File) -> Result<PathBuf, String> {
    let final_path = windows_final_path_for_file(file)?;
    if !starts_with_fs(&final_path, canonical_root, true) {
        return Err(format!(
            "Opened Windows handle resolved outside portable root ({}): {}",
            canonical_root.display(),
            final_path.display()
        ));
    }
    Ok(final_path)
}

/// Attach `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` (Unix) or
/// `FILE_FLAG_OPEN_REPARSE_POINT` (Windows) so opening the final component never
/// transparently follows a symlink/junction AND never blocks on a Unix FIFO.
pub fn open_no_follow(opts: &mut OpenOptions, path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts.open(path)
}

#[cfg(unix)]
fn clear_nonblock(fd: RawFd) {
    // SAFETY: valid open file descriptor; clearing O_NONBLOCK after confirming regular file.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 && (flags & libc::O_NONBLOCK) != 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
    }
}

/// Verify on an ALREADY-OPENED file handle that it refers to a regular,
/// non-reparse file, returning `(FileIdentity, link_count)`.
/// When `allow_multi_link` is `false`, any hardlinked file (`nlink > 1`) is
/// refused immediately. When `allow_multi_link` is `true`, the caller MUST
/// reconcile `seen_count == link_count` across the confined subtree (see
/// `audit_confined_tree_under` for WebKitGTK `WebKitCache` internal dedup).
fn check_open_file_identity_with_nlink(
    file: &File,
    allow_multi_link: bool,
) -> Result<(FileIdentity, u64), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file
            .metadata()
            .map_err(|e| format!("stat opened file: {e}"))?;
        if !meta.file_type().is_file() {
            return Err("Refusing non-regular file in portable directory".into());
        }
        let nlink = meta.nlink();
        if !allow_multi_link && nlink > 1 {
            return Err(format!(
                "Refusing hardlinked file (nlink={nlink}) in portable directory"
            ));
        }
        clear_nonblock(file.as_raw_fd());
        Ok((
            FileIdentity {
                dev: meta.dev(),
                ino: meta.ino(),
            },
            nlink,
        ))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let meta = file
            .metadata()
            .map_err(|e| format!("stat opened file: {e}"))?;
        if !meta.file_type().is_file() {
            return Err("Refusing non-regular file in portable directory".into());
        }
        let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
        // SAFETY: `file.as_raw_handle()` is a valid Win32 file handle for the duration
        // of this call and `info` points to properly aligned writable memory.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
        if ok == 0 {
            return Err(format!(
                "GetFileInformationByHandle failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `GetFileInformationByHandle` returned non-zero, so `info` is initialized.
        let info = unsafe { info.assume_init() };
        if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err("Refusing reparse point in portable directory".into());
        }
        if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Err("Refusing directory handle where regular file expected".into());
        }
        let nlink = u64::from(info.n_number_of_links);
        if !allow_multi_link && nlink > 1 {
            return Err(format!(
                "Refusing hardlinked file (nNumberOfLinks={nlink}) in portable directory"
            ));
        }
        Ok((
            FileIdentity {
                volume_serial: info.dw_volume_serial_number,
                index_high: info.n_file_index_high,
                index_low: info.n_file_index_low,
            },
            nlink,
        ))
    }
}

/// Verify on an ALREADY-OPENED file handle that it refers to a regular,
/// non-reparse, single-link file (`nlink <= 1`), returning its `FileIdentity`.
pub fn check_open_file_identity(file: &File) -> Result<FileIdentity, String> {
    check_open_file_identity_with_nlink(file, false).map(|(id, _)| id)
}

/// Lenient file identity used only when Portable Mode is inactive.
fn open_file_identity_lenient(file: &File) -> Result<FileIdentity, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file
            .metadata()
            .map_err(|e| format!("stat opened file: {e}"))?;
        Ok(FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
        if ok == 0 {
            return Err(format!(
                "GetFileInformationByHandle failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let info = unsafe { info.assume_init() };
        Ok(FileIdentity {
            volume_serial: info.dw_volume_serial_number,
            index_high: info.n_file_index_high,
            index_low: info.n_file_index_low,
        })
    }
}

// ----------------------------------------------------------------------------
// Unix directory-handle (`openat` / `mkdirat` / `fchmod` / `renameat` / `unlinkat`)
// ----------------------------------------------------------------------------

#[cfg(unix)]
fn os_str_to_cstring(s: &OsStr) -> Result<std::ffi::CString, String> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(s.as_bytes())
        .map_err(|_| "Path component contains interior NUL byte".to_string())
}

/// Stepwise `openat` traversal from `/` down to `target` using `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`
/// at EVERY single component (never opening an absolute multi-component path in one syscall),
/// so an ancestor swap between validation and open cannot redirect `<portable_root>`.
/// Does NOT `fchmod` existing directories so a losing second instance cannot mutate permissions
/// before acquiring `.lock`.
#[cfg(unix)]
fn open_or_create_root_dirfd_stepwise(
    target: &Path,
    create_missing: bool,
) -> Result<OwnedFd, String> {
    let norm = lexical_normalize(target);
    if !norm.is_absolute() {
        return Err(format!(
            "Portable path must be absolute: {}",
            target.display()
        ));
    }
    let open_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let c_root = std::ffi::CString::new("/").unwrap();
    // SAFETY: constant NUL-terminated "/" opened as directory fd.
    let root_raw = unsafe { libc::open(c_root.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if root_raw < 0 {
        return Err(format!(
            "open / failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `root_raw >= 0` is a valid owned fd.
    let mut cur = unsafe { OwnedFd::from_raw_fd(root_raw) };
    let mut walked = PathBuf::from("/");

    let comps: Vec<Component<'_>> = norm.components().collect();
    for comp in comps {
        let seg = match comp {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(s) => s,
            _ => {
                return Err(format!(
                    "Refusing non-normal component in portable root: {}",
                    norm.display()
                ));
            }
        };
        walked.push(seg);

        // Allow known immutable macOS root aliases (`/var`, `/tmp`, `/etc`) ONLY as strict ancestors.
        if is_known_os_root_alias(&walked, &norm) {
            let c_private = std::ffi::CString::new("private").unwrap();
            let p_fd = unsafe { libc::openat(cur.as_raw_fd(), c_private.as_ptr(), open_flags) };
            if p_fd < 0 {
                return Err(format!(
                    "openat /private failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let p_owned = unsafe { OwnedFd::from_raw_fd(p_fd) };
            let c_seg = os_str_to_cstring(seg)?;
            let s_fd = unsafe { libc::openat(p_owned.as_raw_fd(), c_seg.as_ptr(), open_flags) };
            if s_fd < 0 {
                return Err(format!(
                    "openat /private/{} failed: {}",
                    seg.to_string_lossy(),
                    std::io::Error::last_os_error()
                ));
            }
            cur = unsafe { OwnedFd::from_raw_fd(s_fd) };
            continue;
        }

        let c_seg = os_str_to_cstring(seg)?;
        // SAFETY: `cur` is a live dirfd, `c_seg` is a NUL-terminated single segment.
        let mut next = unsafe { libc::openat(cur.as_raw_fd(), c_seg.as_ptr(), open_flags) };
        if next < 0 {
            let err = std::io::Error::last_os_error();
            if create_missing && err.kind() == std::io::ErrorKind::NotFound {
                // SAFETY: valid dirfd and segment name; new dir gets 0o700 immediately on creation.
                let mk = unsafe { libc::mkdirat(cur.as_raw_fd(), c_seg.as_ptr(), 0o700) };
                if mk != 0 {
                    let mk_err = std::io::Error::last_os_error();
                    if mk_err.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(format!("mkdirat {}: {mk_err}", walked.display()));
                    }
                }
                next = unsafe { libc::openat(cur.as_raw_fd(), c_seg.as_ptr(), open_flags) };
            }
        }
        if next < 0 {
            return Err(format!(
                "open portable directory component {} (refusing symlinks): {}",
                walked.display(),
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `next >= 0` is a freshly opened owned directory fd.
        cur = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(cur)
}

#[cfg(unix)]
fn open_root_dirfd(canonical_root: &Path) -> Result<OwnedFd, String> {
    open_or_create_root_dirfd_stepwise(canonical_root, false)
}

#[cfg(unix)]
fn dup_fd(fd: RawFd) -> Result<OwnedFd, String> {
    // SAFETY: duplicating a live descriptor with F_DUPFD_CLOEXEC.
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(format!(
            "dup directory fd failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `dup >= 0` is a freshly allocated descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

#[cfg(unix)]
fn fchmod_private_dir(fd: RawFd, label: &Path) {
    // SAFETY: valid directory fd.
    let rc = unsafe { libc::fchmod(fd, 0o700) };
    if rc != 0 {
        log::warn!(
            "[portable] fchmod 0700 {} failed ({}) — non-POSIX filesystem?",
            label.display(),
            std::io::Error::last_os_error()
        );
    }
}

/// Walk relative components strictly below `root_fd` using `openat(..., O_DIRECTORY | O_NOFOLLOW)`,
/// optionally creating missing directories with `mkdirat(..., 0o700)` and tightening via `fchmod`.
/// Anchors every step to open directory handles so ancestor renames cannot escape the portable root.
#[cfg(unix)]
fn open_rel_dir_unix(
    root_fd: RawFd,
    rel: &Path,
    create_missing: bool,
    chmod_private: bool,
) -> Result<OwnedFd, String> {
    let mut cur = dup_fd(root_fd)?;
    let mut walked = PathBuf::new();
    for comp in rel.components() {
        let seg = match comp {
            Component::CurDir => continue,
            Component::Normal(s) => s,
            _ => {
                return Err(format!(
                    "Refusing non-normal relative component in portable path: {}",
                    rel.display()
                ));
            }
        };
        walked.push(seg);
        let c_seg = os_str_to_cstring(seg)?;
        let open_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `cur` is a live directory fd and `c_seg` is a NUL-terminated single segment.
        let mut next = unsafe { libc::openat(cur.as_raw_fd(), c_seg.as_ptr(), open_flags) };
        if next < 0 {
            let err = std::io::Error::last_os_error();
            if create_missing && err.kind() == std::io::ErrorKind::NotFound {
                // SAFETY: valid directory fd and segment name.
                let mk = unsafe { libc::mkdirat(cur.as_raw_fd(), c_seg.as_ptr(), 0o700) };
                if mk != 0 {
                    let mk_err = std::io::Error::last_os_error();
                    if mk_err.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(format!(
                            "mkdirat {}: {mk_err}",
                            walked.display()
                        ));
                    }
                }
                next = unsafe { libc::openat(cur.as_raw_fd(), c_seg.as_ptr(), open_flags) };
            }
        }
        if next < 0 {
            return Err(format!(
                "open confined directory {}: {}",
                walked.display(),
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `next >= 0` is a freshly opened directory descriptor.
        let owned_next = unsafe { OwnedFd::from_raw_fd(next) };
        if chmod_private {
            fchmod_private_dir(owned_next.as_raw_fd(), &walked);
        }
        cur = owned_next;
    }
    Ok(cur)
}

#[cfg(unix)]
fn open_file_at_unix(
    dir_fd: RawFd,
    name: &OsStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> std::io::Result<File> {
    let c_name = os_str_to_cstring(name)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let full_flags = flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: valid dir_fd and NUL-terminated single filename.
    let fd = unsafe { libc::openat(dir_fd, c_name.as_ptr(), full_flags, mode as libc::c_uint) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` is a freshly opened file descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn rename_at_unix(dir_fd: RawFd, old_name: &OsStr, new_name: &OsStr) -> std::io::Result<()> {
    let c_old = os_str_to_cstring(old_name)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let c_new = os_str_to_cstring(new_name)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: valid directory fd and NUL-terminated filenames inside the same directory.
    let rc = unsafe { libc::renameat(dir_fd, c_old.as_ptr(), dir_fd, c_new.as_ptr()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(unix)]
fn unlink_at_unix(dir_fd: RawFd, name: &OsStr) -> std::io::Result<()> {
    let c_name = os_str_to_cstring(name)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: valid directory fd and NUL-terminated filename.
    let rc = unsafe { libc::unlinkat(dir_fd, c_name.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(unix)]
fn resolve_dir_and_name_under(
    canonical_root: &Path,
    path: &Path,
    root_fd_override: Option<RawFd>,
    create_parents: bool,
) -> Result<(OwnedFd, OsString), String> {
    let norm = verify_confined_path_under(canonical_root, path)?;
    let rel = norm
        .strip_prefix(canonical_root)
        .map_err(|_| "Path outside portable root".to_string())?;
    let file_name = rel
        .file_name()
        .ok_or_else(|| format!("Target path has no file name: {}", path.display()))?
        .to_os_string();
    let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
    let owned_root;
    let rfd = match root_fd_override {
        Some(fd) => fd,
        None => {
            owned_root = open_root_dirfd(canonical_root)?;
            owned_root.as_raw_fd()
        }
    };
    let dir_fd = open_rel_dir_unix(rfd, parent_rel, create_parents, create_parents)?;
    Ok((dir_fd, file_name))
}

/// Open a Windows directory handle WITHOUT `FILE_SHARE_DELETE` (`FILE_SHARE_READ | FILE_SHARE_WRITE`),
/// verify via `GetFileInformationByHandle` that it is a real non-reparse directory, and (when
/// `canonical_root` is provided) verify via `GetFinalPathNameByHandleW` that it resolves inside
/// `canonical_root`. Keeping the returned `File` handle alive across child file opens/creates/renames
/// makes it kernel-impossible on Windows NTFS/ReFS for any process to rename or delete that directory
/// or ANY ancestor directory above it!
#[cfg(windows)]
fn open_pinned_windows_dir(
    canonical_root: Option<&Path>,
    dir: &Path,
) -> Result<(File, PathBuf), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir)
        .map_err(|e| format!("open directory handle {}: {e}", dir.display()))?;
    let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
    if ok == 0 {
        return Err(format!(
            "GetFileInformationByHandle on dir {} failed: {}",
            dir.display(),
            std::io::Error::last_os_error()
        ));
    }
    let info = unsafe { info.assume_init() };
    if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(format!(
            "Refusing reparse point directory: {}",
            dir.display()
        ));
    }
    if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return Err(format!("Expected directory: {}", dir.display()));
    }
    let final_path = match canonical_root {
        Some(root) => verify_windows_handle_confined(root, &file)?,
        None => windows_final_path_for_file(&file)?,
    };
    Ok((file, final_path))
}

#[cfg(windows)]
fn verify_windows_dir_handle(dir: &Path) -> Result<(), String> {
    let _ = open_pinned_windows_dir(None, dir)?;
    Ok(())
}

// ============================================================================
// Confined Path Validation & Confined File I/O Helpers
// ============================================================================

/// Verify that `path` sits strictly inside `canonical_root` with zero symlinks
/// or Windows reparse points at any component below `canonical_root`, and that its
/// deepest existing canonicalized ancestor is inside `canonical_root`.
pub fn verify_confined_path_under(canonical_root: &Path, path: &Path) -> Result<PathBuf, String> {
    let norm = lexical_normalize(path);
    if !norm.is_absolute() {
        return Err(format!(
            "Portable confined path must be absolute: {}",
            path.display()
        ));
    }
    let case_insensitive = cfg!(any(target_os = "windows", target_os = "macos"));
    if !starts_with_fs(&norm, canonical_root, case_insensitive) {
        return Err(format!(
            "Path escapes portable root ({}): {}",
            canonical_root.display(),
            path.display()
        ));
    }

    // Re-anchor ALL components cleanly to `canonical_root` (preserving canonical casing
    // on case-insensitive FS). Never truncate components after the first missing subdir!
    let root_len = canonical_root.components().count();
    let rel_comps: Vec<Component<'_>> = norm.components().skip(root_len).collect();
    let mut full_reanchored = canonical_root.to_path_buf();
    for comp in &rel_comps {
        full_reanchored.push(comp.as_os_str());
    }

    let mut cur = canonical_root.to_path_buf();
    let last_idx = rel_comps.len().saturating_sub(1);

    for (idx, comp) in rel_comps.iter().enumerate() {
        cur.push(comp.as_os_str());
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_symlink_or_reparse(&meta) {
                    return Err(format!(
                        "Refusing symlink or reparse point inside portable root: {}",
                        cur.display()
                    ));
                }
                if idx < last_idx && !meta.file_type().is_dir() {
                    return Err(format!(
                        "Non-directory intermediate component in portable path: {}",
                        cur.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(format!(
                    "Cannot inspect portable path {}: {e}",
                    cur.display()
                ));
            }
        }
    }

    // Confirm deepest existing ancestor canonicalizes inside `canonical_root`.
    let mut ancestor = full_reanchored.as_path();
    loop {
        if let Ok(canon) = fs::canonicalize(ancestor) {
            if !starts_with_fs(&canon, canonical_root, case_insensitive) {
                return Err(format!(
                    "Canonical ancestor escapes portable root: {}",
                    canon.display()
                ));
            }
            break;
        }
        match ancestor.parent() {
            Some(p) if p != ancestor => ancestor = p,
            _ => return Err("Cannot resolve ancestor inside portable root".into()),
        }
    }

    Ok(full_reanchored)
}

pub fn verify_confined_path(path: &Path) -> Result<PathBuf, String> {
    if let Some(root) = portable_root() {
        verify_confined_path_under(root, path)
    } else {
        Ok(path.to_path_buf())
    }
}

/// Ensure a directory exists:
/// - In Portable Mode: creates/validates strictly via confined directory handles (`0o700` on Unix).
/// - In Standard Mode: plain `fs::create_dir_all` (zero permission changes to existing standard dirs!).
pub fn ensure_app_subdir(dir: &Path) -> Result<(), String> {
    if let Some(root) = portable_root() {
        ensure_confined_dir_under(root, dir)
    } else {
        fs::create_dir_all(dir).map_err(|e| format!("create directory {}: {e}", dir.display()))
    }
}

/// Ensure a directory exists strictly confined under `canonical_root` with `0o700` on Unix.
pub fn ensure_confined_dir_under(canonical_root: &Path, dir: &Path) -> Result<(), String> {
    let norm = verify_confined_path_under(canonical_root, dir)?;
    #[cfg(unix)]
    {
        let rel = norm
            .strip_prefix(canonical_root)
            .map_err(|_| "Directory outside portable root".to_string())?;
        #[cfg(not(target_os = "android"))]
        let root_fd_override = portable_root()
            .filter(|r| *r == canonical_root)
            .and_then(|_| portable_root_fd());
        #[cfg(target_os = "android")]
        let root_fd_override: Option<RawFd> = None;
        let owned_root;
        let rfd = match root_fd_override {
            Some(fd) => fd,
            None => {
                owned_root = open_root_dirfd(canonical_root)?;
                owned_root.as_raw_fd()
            }
        };
        let _dir_fd = open_rel_dir_unix(rfd, rel, true, true)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(&norm).map_err(|e| format!("create directory {}: {e}", norm.display()))?;
        verify_confined_path_under(canonical_root, &norm)?;
        #[cfg(windows)]
        verify_windows_dir_handle(&norm)?;
        Ok(())
    }
}

/// Open a regular, non-symlink, single-link file for reading strictly anchored under `canonical_root`.
fn open_confined_read_under_impl(
    canonical_root: &Path,
    path: &Path,
    allow_multi_link: bool,
) -> Result<(File, FileIdentity, u64), String> {
    #[cfg(unix)]
    {
        #[cfg(not(target_os = "android"))]
        let root_fd_override = portable_root()
            .filter(|r| *r == canonical_root)
            .and_then(|_| portable_root_fd());
        #[cfg(target_os = "android")]
        let root_fd_override: Option<RawFd> = None;
        let (dir_fd, name) =
            resolve_dir_and_name_under(canonical_root, path, root_fd_override, false)?;
        let file = open_file_at_unix(dir_fd.as_raw_fd(), &name, libc::O_RDONLY, 0)
            .map_err(|e| format!("open {} for read: {e}", path.display()))?;
        let (id, nlink) = check_open_file_identity_with_nlink(&file, allow_multi_link)?;
        Ok((file, id, nlink))
    }
    #[cfg(not(unix))]
    {
        let norm = verify_confined_path_under(canonical_root, path)?;
        if let Some(parent) = norm.parent() {
            #[cfg(windows)]
            verify_windows_dir_handle(parent)?;
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        let file = open_no_follow(&mut opts, &norm)
            .map_err(|e| format!("open {} for read: {e}", norm.display()))?;
        #[cfg(windows)]
        verify_windows_handle_confined(canonical_root, &file)?;
        let (id, nlink) = check_open_file_identity_with_nlink(&file, allow_multi_link)?;
        Ok((file, id, nlink))
    }
}

pub fn open_confined_read_under(
    canonical_root: &Path,
    path: &Path,
) -> Result<(File, FileIdentity), String> {
    open_confined_read_under_impl(canonical_root, path, false).map(|(file, id, _)| (file, id))
}

/// Open a file for reading with `FILE_SHARE_READ` ONLY on Windows (preventing any
/// concurrent write/delete/rename while the handle is open — used for Local AI load).
/// On Unix behaves identically to `open_confined_read`.
pub fn open_confined_read_immutable(path: &Path) -> Result<(File, FileIdentity), String> {
    if let Some(root) = portable_root() {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let norm = verify_confined_path_under(root, path)?;
            if let Some(parent) = norm.parent() {
                verify_windows_dir_handle(parent)?;
            }
            let mut opts = OpenOptions::new();
            opts.read(true)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            let file = opts
                .open(&norm)
                .map_err(|e| format!("open {} for immutable read: {e}", norm.display()))?;
            verify_windows_handle_confined(root, &file)?;
            let id = check_open_file_identity(&file)?;
            return Ok((file, id));
        }
        #[cfg(not(windows))]
        return open_confined_read_under(root, path);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .map_err(|e| format!("open {} for immutable read: {e}", path.display()))?;
        let id = open_file_identity_lenient(&file)?;
        return Ok((file, id));
    }
    #[cfg(not(windows))]
    open_confined_read(path)
}

pub fn open_confined_read(path: &Path) -> Result<(File, FileIdentity), String> {
    if let Some(root) = portable_root() {
        open_confined_read_under(root, path)
    } else {
        let file = File::open(path).map_err(|e| format!("open {} for read: {e}", path.display()))?;
        let id = open_file_identity_lenient(&file)?;
        Ok((file, id))
    }
}

pub fn read_confined_bytes_under(canonical_root: &Path, path: &Path) -> Result<Vec<u8>, String> {
    let (mut file, _) = open_confined_read_under(canonical_root, path)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(buf)
}

pub fn read_confined_bytes(path: &Path) -> Result<Vec<u8>, String> {
    if let Some(root) = portable_root() {
        read_confined_bytes_under(root, path)
    } else {
        fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))
    }
}

pub fn read_confined_to_string_under(canonical_root: &Path, path: &Path) -> Result<String, String> {
    let bytes = read_confined_bytes_under(canonical_root, path)?;
    String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8 in {}: {e}", path.display()))
}

pub fn read_confined_to_string(path: &Path) -> Result<String, String> {
    if let Some(root) = portable_root() {
        read_confined_to_string_under(root, path)
    } else {
        fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))
    }
}

/// Read a UTF-8 file distinguishing a genuinely missing file (`Ok(None)`) from
/// permission/confinement/symlink/I/O errors (`Err(...)`). Used by config RMW
/// paths so a transient or confinement error never silently wipes `agent_config`.
pub fn read_confined_to_string_optional(path: &Path) -> Result<Option<String>, String> {
    if let Some(root) = portable_root() {
        let norm = verify_confined_path_under(root, path)?;
        match fs::symlink_metadata(&norm) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("inspect {}: {e}", norm.display())),
            Ok(_) => {}
        }
        read_confined_to_string_under(root, &norm).map(Some)
    } else {
        match fs::read_to_string(path) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("read {}: {e}", path.display())),
        }
    }
}

/// Exclusively create (`O_CREAT | O_EXCL | O_NOFOLLOW`) a new file confined under
/// `canonical_root` (or directly when `canonical_root` is `None`). Used by
/// `wallet::device_key::load_or_create_file_key_strict`.
pub fn create_new_confined_file_under(
    canonical_root: Option<&Path>,
    path: &Path,
    secret_0600: bool,
) -> std::io::Result<File> {
    #[cfg(unix)]
    if let Some(root) = canonical_root {
        #[cfg(not(target_os = "android"))]
        let root_fd_override = portable_root()
            .filter(|r| *r == root)
            .and_then(|_| portable_root_fd());
        #[cfg(target_os = "android")]
        let root_fd_override: Option<RawFd> = None;
        let (dir_fd, name) = resolve_dir_and_name_under(root, path, root_fd_override, true)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?;
        let mode: libc::mode_t = if secret_0600 { 0o600 } else { 0o644 };
        return open_file_at_unix(
            dir_fd.as_raw_fd(),
            &name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            mode,
        );
    }

    #[cfg(windows)]
    let (_pinned_parent, open_target): (Option<File>, PathBuf) = if let Some(root) = canonical_root
    {
        let parent = path.parent().unwrap_or_else(|| Path::new(""));
        ensure_confined_dir_under(root, parent)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?;
        let norm = verify_confined_path_under(root, path)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?;
        let (p_handle, p_path) = open_pinned_windows_dir(Some(root), parent)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?;
        let fname = norm.file_name().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "Target path has no filename")
        })?;
        (Some(p_handle), p_path.join(fname))
    } else {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        (None, path.to_path_buf())
    };
    #[cfg(not(windows))]
    let open_target = {
        if let Some(root) = canonical_root {
            ensure_confined_dir_under(
                root,
                path.parent().unwrap_or_else(|| Path::new("")),
            )
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?;
            verify_confined_path_under(root, path)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?
        } else {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            path.to_path_buf()
        }
    };
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if secret_0600 {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = secret_0600;
    let file = open_no_follow(&mut opts, &open_target)?;
    #[cfg(windows)]
    if let Some(root) = canonical_root {
        if let Err(e) = verify_windows_handle_confined(root, &file) {
            drop(file);
            let _ = fs::remove_file(&open_target);
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, e));
        }
    }
    Ok(file)
}

/// Open a readable+writable file confined to `canonical_root` via directory handles
/// (`openat` on Unix) + `O_NOFOLLOW | O_NONBLOCK`, verify opened-handle identity,
/// and seek to end.
pub fn open_confined_rw_append_under(
    canonical_root: &Path,
    path: &Path,
    secret_0600: bool,
) -> Result<(File, FileIdentity), String> {
    #[cfg(unix)]
    {
        #[cfg(not(target_os = "android"))]
        let root_fd_override = portable_root()
            .filter(|r| *r == canonical_root)
            .and_then(|_| portable_root_fd());
        #[cfg(target_os = "android")]
        let root_fd_override: Option<RawFd> = None;
        let (dir_fd, name) =
            resolve_dir_and_name_under(canonical_root, path, root_fd_override, true)?;
        let mode: libc::mode_t = if secret_0600 { 0o600 } else { 0o644 };
        let mut file = open_file_at_unix(
            dir_fd.as_raw_fd(),
            &name,
            libc::O_RDWR | libc::O_CREAT,
            mode,
        )
        .map_err(|e| format!("open {} for rw/append: {e}", path.display()))?;
        let id = check_open_file_identity(&file)?;
        file.seek(SeekFrom::End(0))
            .map_err(|e| format!("seek {} to end: {e}", path.display()))?;
        Ok((file, id))
    }
    #[cfg(not(unix))]
    {
        let norm = verify_confined_path_under(canonical_root, path)?;
        let parent = norm
            .parent()
            .ok_or_else(|| "Target path has no parent directory".to_string())?;
        ensure_confined_dir_under(canonical_root, parent)?;
        // Pin parent directory handle (no FILE_SHARE_DELETE) so neither parent nor any
        // ancestor can be renamed/moved during file open or creation!
        #[cfg(windows)]
        let (_pinned_parent, pinned_parent_path) =
            open_pinned_windows_dir(Some(canonical_root), parent)?;
        #[cfg(windows)]
        let target = pinned_parent_path.join(
            norm.file_name()
                .ok_or_else(|| "Target path has no filename".to_string())?,
        );
        #[cfg(not(windows))]
        let target = norm;
        let _ = secret_0600;
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        let mut file = open_no_follow(&mut opts, &target)
            .map_err(|e| format!("open {} for rw/append: {e}", target.display()))?;
        #[cfg(windows)]
        verify_windows_handle_confined(canonical_root, &file)?;
        let id = check_open_file_identity(&file)?;
        file.seek(SeekFrom::End(0))
            .map_err(|e| format!("seek {} to end: {e}", target.display()))?;
        Ok((file, id))
    }
}

pub fn open_confined_rw_append(
    path: &Path,
    secret_0600: bool,
) -> Result<(File, FileIdentity), String> {
    if let Some(root) = portable_root() {
        open_confined_rw_append_under(root, path, secret_0600)
    } else {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        if secret_0600 {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = secret_0600;
        let mut file = opts
            .open(path)
            .map_err(|e| format!("open {} for rw/append: {e}", path.display()))?;
        let id = open_file_identity_lenient(&file)?;
        file.seek(SeekFrom::End(0))
            .map_err(|e| format!("seek {} to end: {e}", path.display()))?;
        Ok((file, id))
    }
}

/// Atomically rename `src` to `dst` in the SAME parent directory while verifying
/// `src` matches `expected_id` and any existing `dst` is a safe regular file.
/// On Unix keeps `src_handle` open across `renameat` on a verified directory fd
/// so neither parent directory nor source inode can be swapped!
pub fn promote_confined_file_under(
    canonical_root: Option<&Path>,
    src: &Path,
    dst: &Path,
    src_handle: File,
    expected_id: FileIdentity,
) -> Result<(), String> {
    if src.parent() != dst.parent() {
        return Err("Promotion source and destination must share the same directory".into());
    }
    #[cfg(unix)]
    if let Some(root) = canonical_root {
        #[cfg(not(target_os = "android"))]
        let root_fd_override = portable_root()
            .filter(|r| *r == root)
            .and_then(|_| portable_root_fd());
        #[cfg(target_os = "android")]
        let root_fd_override: Option<RawFd> = None;
        let (dir_fd, src_name) =
            resolve_dir_and_name_under(root, src, root_fd_override, false)?;
        let dst_name = dst
            .file_name()
            .ok_or_else(|| "Destination has no filename".to_string())?;

        // Validate existing destination via `openat` (if present).
        match open_file_at_unix(dir_fd.as_raw_fd(), dst_name, libc::O_RDONLY, 0) {
            Ok(existing) => {
                check_open_file_identity(&existing)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "refusing to replace unsafe destination {}: {e}",
                    dst.display()
                ));
            }
        }

        // Re-open `src` via `openat` WHILE `src_handle` is still alive so the
        // inode cannot be recycled, and verify `FileIdentity` matches.
        let check_src = open_file_at_unix(dir_fd.as_raw_fd(), &src_name, libc::O_RDONLY, 0)
            .map_err(|e| format!("re-verify source {}: {e}", src.display()))?;
        let reopened_id = check_open_file_identity(&check_src)?;
        drop(check_src);
        if reopened_id != expected_id {
            return Err(
                "partial model file identity changed before promotion — refusing atomic rename"
                    .into(),
            );
        }

        // Perform atomic `renameat` on the verified `dir_fd` while `src_handle` stays alive,
        // then immediately verify the installed destination's identity matches `expected_id`
        // (removing it fail-closed if anything raced `.part` before `renameat`).
        rename_at_unix(dir_fd.as_raw_fd(), &src_name, dst_name)
            .map_err(|e| format!("install model: {e}"))?;
        let post_dst = open_file_at_unix(dir_fd.as_raw_fd(), dst_name, libc::O_RDONLY, 0)
            .map_err(|e| format!("post-promote verify {}: {e}", dst.display()))?;
        let post_id = check_open_file_identity(&post_dst)?;
        drop(post_dst);
        if post_id != expected_id {
            let _ = unlink_at_unix(dir_fd.as_raw_fd(), dst_name);
            return Err(
                "promoted model identity mismatch after rename — removed untrusted file".into(),
            );
        }
        drop(src_handle);
        return Ok(());
    }

    // Standard mode or Windows path.
    if let Some(root) = canonical_root {
        match fs::symlink_metadata(dst) {
            Ok(_) => {
                open_confined_read_under(root, dst)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("inspect destination {}: {e}", dst.display())),
        }
        let (reopened, reopened_id) = open_confined_read_under(root, src)?;
        drop(reopened);
        if reopened_id != expected_id {
            return Err(
                "partial model file identity changed before promotion — refusing atomic rename"
                    .into(),
            );
        }
    } else {
        let (reopened, reopened_id) = open_confined_read(src)?;
        drop(reopened);
        if reopened_id != expected_id {
            return Err(
                "partial model file identity changed before promotion — refusing atomic rename"
                    .into(),
            );
        }
    }
    drop(src_handle);
    fs::rename(src, dst).map_err(|e| format!("install model: {e}"))?;
    if let Some(root) = canonical_root {
        let (post_dst, post_id) = open_confined_read_under(root, dst)?;
        drop(post_dst);
        if post_id != expected_id {
            let _ = remove_confined_file_under(root, dst);
            return Err(
                "promoted model identity mismatch after rename — removed untrusted file".into(),
            );
        }
    }
    Ok(())
}

fn random_hex_16() -> String {
    let mut bytes = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Atomically write `bytes` to `path` using a random-suffixed `O_CREAT | O_EXCL`
/// temp file in the same directory anchored via verified directory handles
/// (`openat` + `renameat` on Unix), validating any existing destination first.
pub fn write_atomic_confined_under(
    canonical_root: &Path,
    path: &Path,
    bytes: &[u8],
    secret_0600: bool,
) -> Result<(), String> {
    #[cfg(unix)]
    {
        #[cfg(not(target_os = "android"))]
        let root_fd_override = portable_root()
            .filter(|r| *r == canonical_root)
            .and_then(|_| portable_root_fd());
        #[cfg(target_os = "android")]
        let root_fd_override: Option<RawFd> = None;
        let (dir_fd, base_name) =
            resolve_dir_and_name_under(canonical_root, path, root_fd_override, true)?;
        let base_str = base_name.to_string_lossy();
        let tmp_name = OsString::from(format!(".{base_str}.{}.tmp", random_hex_16()));
        let mode: libc::mode_t = if secret_0600 { 0o600 } else { 0o644 };

        let mut tmp_file = open_file_at_unix(
            dir_fd.as_raw_fd(),
            &tmp_name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            mode,
        )
        .map_err(|e| format!("create temp file for {}: {e}", path.display()))?;

        let write_res = (|| -> Result<(), String> {
            check_open_file_identity(&tmp_file)?;
            tmp_file
                .write_all(bytes)
                .map_err(|e| format!("write temp file: {e}"))?;
            tmp_file
                .sync_all()
                .map_err(|e| format!("sync temp file: {e}"))?;
            if secret_0600 {
                use std::os::unix::fs::PermissionsExt;
                let _ = tmp_file.set_permissions(fs::Permissions::from_mode(0o600));
            }
            Ok(())
        })();
        drop(tmp_file);
        if let Err(e) = write_res {
            let _ = unlink_at_unix(dir_fd.as_raw_fd(), &tmp_name);
            return Err(e);
        }

        // Validate existing destination via `openat` (if present).
        match open_file_at_unix(dir_fd.as_raw_fd(), &base_name, libc::O_RDONLY, 0) {
            Ok(existing) => {
                if let Err(e) = check_open_file_identity(&existing) {
                    let _ = unlink_at_unix(dir_fd.as_raw_fd(), &tmp_name);
                    return Err(format!(
                        "refusing to replace unsafe target {}: {e}",
                        path.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                let _ = unlink_at_unix(dir_fd.as_raw_fd(), &tmp_name);
                return Err(format!(
                    "refusing to replace unsafe target {}: {e}",
                    path.display()
                ));
            }
        }

        if let Err(e) = rename_at_unix(dir_fd.as_raw_fd(), &tmp_name, &base_name) {
            let _ = unlink_at_unix(dir_fd.as_raw_fd(), &tmp_name);
            return Err(format!("commit {}: {e}", path.display()));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    {
        let norm = verify_confined_path_under(canonical_root, path)?;
        let parent = norm
            .parent()
            .ok_or_else(|| "Target path has no parent directory".to_string())?;
        ensure_confined_dir_under(canonical_root, parent)?;
        // Pin parent directory handle (no FILE_SHARE_DELETE) across temp creation,
        // destination check, AND atomic rename so no ancestor can be swapped!
        #[cfg(windows)]
        let (_pinned_parent, pinned_parent_path) =
            open_pinned_windows_dir(Some(canonical_root), parent)?;
        #[cfg(windows)]
        let base_os = norm
            .file_name()
            .ok_or_else(|| "Target path has no filename".to_string())?;
        #[cfg(windows)]
        let norm = pinned_parent_path.join(base_os);
        #[cfg(windows)]
        let parent = pinned_parent_path.as_path();

        let base_name = norm
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file");

        let tmp_path = parent.join(format!(".{base_name}.{}.tmp", random_hex_16()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let _ = secret_0600;

        let mut tmp_file = open_no_follow(&mut opts, &tmp_path)
            .map_err(|e| format!("create temp file {}: {e}", tmp_path.display()))?;

        let write_res = (|| -> Result<(), String> {
            #[cfg(windows)]
            verify_windows_handle_confined(canonical_root, &tmp_file)?;
            check_open_file_identity(&tmp_file)?;
            tmp_file
                .write_all(bytes)
                .map_err(|e| format!("write temp file: {e}"))?;
            tmp_file
                .sync_all()
                .map_err(|e| format!("sync temp file: {e}"))?;
            Ok(())
        })();
        drop(tmp_file);
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }

        match fs::symlink_metadata(&norm) {
            Ok(_) => {
                if let Err(e) = open_confined_read_under(canonical_root, &norm) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(format!(
                        "refusing to replace unsafe target {}: {e}",
                        norm.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("inspect target {}: {e}", norm.display()));
            }
        }

        if let Err(e) = fs::rename(&tmp_path, &norm) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("commit {}: {e}", norm.display()));
        }
        Ok(())
    }
}

/// Atomic file write.
/// - In Portable Mode: full confined directory-handle `openat`/`renameat`.
/// - In Standard Mode: preserves existing file permissions on Unix (e.g. a
///   user-hardened `0o600` `config.json` never regresses to `0o644`).
pub fn write_atomic_confined(path: &Path, bytes: &[u8], secret_0600: bool) -> Result<(), String> {
    if let Some(root) = portable_root() {
        write_atomic_confined_under(root, path, bytes, secret_0600)
    } else {
        let parent = path
            .parent()
            .ok_or_else(|| "Target path has no parent directory".to_string())?;
        fs::create_dir_all(parent)
            .map_err(|e| format!("create dir {}: {e}", parent.display()))?;

        #[cfg(unix)]
        let preserved_mode: Option<u32> = {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(path)
                .ok()
                .map(|m| m.permissions().mode() & 0o7777)
        };

        let base_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        let tmp_path = parent.join(format!(".{base_name}.{}.tmp", random_hex_16()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            if let Some(mode) = preserved_mode {
                opts.mode(mode);
            } else if secret_0600 {
                opts.mode(0o600);
            }
        }
        #[cfg(not(unix))]
        let _ = secret_0600;

        let mut file = opts
            .open(&tmp_path)
            .map_err(|e| format!("create temp file {}: {e}", tmp_path.display()))?;
        let res = (|| -> Result<(), String> {
            file.write_all(bytes)
                .map_err(|e| format!("write temp file: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("sync temp file: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Some(mode) = preserved_mode {
                    let _ = file.set_permissions(fs::Permissions::from_mode(mode));
                } else if secret_0600 {
                    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
                }
            }
            Ok(())
        })();
        drop(file);
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("commit {}: {e}", path.display()));
        }
        Ok(())
    }
}

/// Remove a file confined inside `canonical_root` ONLY after verifying via an
/// opened handle (`openat` on Unix, `open_confined_read_under` on Windows) that
/// it is a regular, non-symlink, non-reparse, single-link file. Uses `unlinkat`
/// on the verified directory fd on Unix. Missing files succeed idempotently.
pub fn remove_confined_file_under(canonical_root: &Path, path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        #[cfg(not(target_os = "android"))]
        let root_fd_override = portable_root()
            .filter(|r| *r == canonical_root)
            .and_then(|_| portable_root_fd());
        #[cfg(target_os = "android")]
        let root_fd_override: Option<RawFd> = None;
        let (dir_fd, name) =
            resolve_dir_and_name_under(canonical_root, path, root_fd_override, false)?;
        let file = match open_file_at_unix(dir_fd.as_raw_fd(), &name, libc::O_RDONLY, 0) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("verify {} before remove: {e}", path.display())),
        };
        check_open_file_identity(&file)?;
        drop(file);
        match unlink_at_unix(dir_fd.as_raw_fd(), &name) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove {}: {e}", path.display())),
        }
    }
    #[cfg(not(unix))]
    {
        let norm = verify_confined_path_under(canonical_root, path)?;
        match fs::symlink_metadata(&norm) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("inspect {} before remove: {e}", norm.display())),
            Ok(_) => {}
        }
        let (file, _) = open_confined_read_under(canonical_root, &norm)?;
        drop(file);
        match fs::remove_file(&norm) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove {}: {e}", norm.display())),
        }
    }
}

pub fn remove_confined_file(path: &Path) -> Result<(), String> {
    if let Some(root) = portable_root() {
        remove_confined_file_under(root, path)
    } else {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove {}: {e}", path.display())),
        }
    }
}

/// If `path` is a file strictly inside a WebKitGTK Network Cache directory under
/// `<canonical_root>` (either `webview/<surface>/WebKitCache/...` or
/// `xdg/cache/.../WebKitCache/...`), returns that `WebKitCache` root path.
///
/// WebKitGTK's Network Cache legitimately deduplicates response bodies via internal
/// hardlinks between `Blobs/<hash>` and `Resource/<id>-blob` (both inside the same
/// `WebKitCache` directory). `audit_confined_tree_under` uses this root to perform
/// exact per-inode link-count accounting (`seen_count == st_nlink`) so self-contained
/// WebKit cache links pass while ANY external host-planted hardlink still fails closed.
fn webkit_cache_root_under(canonical_root: &Path, path: &Path) -> Option<PathBuf> {
    let rel = path.strip_prefix(canonical_root).ok()?;
    let comps: Vec<&OsStr> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    // `webview/<surface>/WebKitCache/<...file>`
    if comps.len() >= 4
        && comps[0] == OsStr::new("webview")
        && comps[2] == OsStr::new("WebKitCache")
    {
        return Some(canonical_root.join(comps[0]).join(comps[1]).join(comps[2]));
    }
    // `xdg/cache/<...>/WebKitCache/<...file>`
    if comps.len() >= 4 && comps[0] == OsStr::new("xdg") && comps[1] == OsStr::new("cache") {
        if let Some(idx) = comps[2..comps.len() - 1]
            .iter()
            .position(|c| *c == OsStr::new("WebKitCache"))
        {
            let mut root = canonical_root.to_path_buf();
            for c in &comps[..=idx + 2] {
                root.push(c);
            }
            return Some(root);
        }
    }
    None
}

/// Recursively audit a portable subtree (e.g. `data/arti-state` and `cache/arti-cache`)
/// BEFORE handing its path to external libraries like Arti's `fs-mistrust` / SQLite
/// that follow symlinks. Rejects ANY symlink, Windows reparse point, external hardlink,
/// special file (FIFO/socket/device), or group/world-writable / foreign-owner entry on
/// Unix. Inside WebKitGTK's `WebKitCache/` subtrees (`webview/<surface>/WebKitCache` or
/// `xdg/cache/.../WebKitCache`), self-contained internal hardlinks are allowed ONLY when
/// every link to the inode is accounted for inside that same `WebKitCache` directory
/// (`seen_count == st_nlink`).
pub fn audit_confined_tree_under(canonical_root: &Path, target_dir: &Path) -> Result<(), String> {
    let norm = verify_confined_path_under(canonical_root, target_dir)?;
    let meta = match fs::symlink_metadata(&norm) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("inspect {}: {e}", norm.display())),
    };
    if is_symlink_or_reparse(&meta) || !meta.file_type().is_dir() {
        return Err(format!(
            "Portable directory {} is a symlink, reparse point, or non-directory",
            norm.display()
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let my_uid = unsafe { libc::geteuid() };
        if meta.uid() != my_uid {
            return Err(format!(
                "Portable directory {} is not owned by current user (uid {} != {})",
                norm.display(),
                meta.uid(),
                my_uid
            ));
        }
        if (meta.mode() & 0o022) != 0 {
            return Err(format!(
                "Portable directory {} has unsafe group/world write permissions (mode {:o})",
                norm.display(),
                meta.mode() & 0o7777
            ));
        }
    }

    // Per-WebKitCache inode accounting: `(cache_root, FileIdentity) -> (expected_nlink, seen_count, sample_path)`.
    let mut webkit_internal_links: std::collections::HashMap<
        (PathBuf, FileIdentity),
        (u64, u64, PathBuf),
    > = std::collections::HashMap::new();

    let mut stack = vec![norm];
    while let Some(dir) = stack.pop() {
        #[cfg(windows)]
        verify_windows_dir_handle(&dir)?;
        let rd = fs::read_dir(&dir)
            .map_err(|e| format!("read directory {}: {e}", dir.display()))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("read entry in {}: {e}", dir.display()))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("stat {}: {e}", path.display()))?;
            if is_symlink_or_reparse(&meta) {
                return Err(format!(
                    "Refusing symlink or reparse point inside portable tree: {}",
                    path.display()
                ));
            }
            if meta.file_type().is_dir() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let my_uid = unsafe { libc::geteuid() };
                    if meta.uid() != my_uid || (meta.mode() & 0o022) != 0 {
                        return Err(format!(
                            "Unsafe ownership or permissions on portable directory {}",
                            path.display()
                        ));
                    }
                }
                stack.push(path);
            } else if meta.file_type().is_file() {
                let cache_root = webkit_cache_root_under(canonical_root, &path);
                let (file, id, nlink) =
                    open_confined_read_under_impl(canonical_root, &path, cache_root.is_some())?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let fmeta = file
                        .metadata()
                        .map_err(|e| format!("stat {}: {e}", path.display()))?;
                    let my_uid = unsafe { libc::geteuid() };
                    if fmeta.uid() != my_uid || (fmeta.mode() & 0o022) != 0 {
                        return Err(format!(
                            "Unsafe ownership or permissions on portable file {}",
                            path.display()
                        ));
                    }
                }
                drop(file);

                if nlink > 1 {
                    let root = cache_root.ok_or_else(|| {
                        format!(
                            "Refusing hardlinked file (nlink={nlink}) in portable directory: {}",
                            path.display()
                        )
                    })?;
                    let key = (root, id);
                    match webkit_internal_links.entry(key) {
                        std::collections::hash_map::Entry::Vacant(v) => {
                            v.insert((nlink, 1, path));
                        }
                        std::collections::hash_map::Entry::Occupied(mut o) => {
                            let (expected, seen, sample) = o.get_mut();
                            if *expected != nlink {
                                return Err(format!(
                                    "Refusing file with changing link count ({expected} -> {nlink}) in portable WebKitCache: {}",
                                    sample.display()
                                ));
                            }
                            *seen += 1;
                        }
                    }
                }
            } else {
                return Err(format!(
                    "Refusing special file (FIFO/socket/device) inside portable tree: {}",
                    path.display()
                ));
            }
        }
    }

    for ((_, _), (expected_nlink, seen_count, sample_path)) in webkit_internal_links {
        if seen_count != expected_nlink {
            return Err(format!(
                "Refusing external hardlinked file (nlink={expected_nlink}, internal_links={seen_count}) in portable directory: {}",
                sample_path.display()
            ));
        }
    }
    Ok(())
}

pub fn audit_confined_tree(target_dir: &Path) -> Result<(), String> {
    if let Some(root) = portable_root() {
        audit_confined_tree_under(root, target_dir)
    } else {
        Ok(())
    }
}

/// Enumerate regular, non-symlink files inside `dir`.
/// In Portable Mode on Unix, opens `dir` via the verified `root_fd` + `fdopendir` /
/// `readdir` (never re-resolving `dir` by pathname) and skips symlinks/non-regular entries.
pub fn list_confined_regular_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    #[cfg(unix)]
    if let Some(root) = portable_root() {
        let norm = verify_confined_path_under(root, dir)?;
        let rel = norm
            .strip_prefix(root)
            .map_err(|_| "Directory outside portable root".to_string())?;
        #[cfg(not(target_os = "android"))]
        let root_fd_override = portable_root_fd();
        #[cfg(target_os = "android")]
        let root_fd_override: Option<RawFd> = None;
        let owned_root;
        let rfd = match root_fd_override {
            Some(fd) => fd,
            None => {
                owned_root = open_root_dirfd(root)?;
                owned_root.as_raw_fd()
            }
        };
        let dir_fd = match open_rel_dir_unix(rfd, rel, false, false) {
            Ok(fd) => fd,
            Err(_) if !norm.exists() => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        // `fdopendir` takes ownership of the duped fd; keep `dir_fd` alive for `openat` checks.
        let iter_fd = dup_fd(dir_fd.as_raw_fd())?;
        let raw_iter = std::os::fd::IntoRawFd::into_raw_fd(iter_fd);
        // SAFETY: `raw_iter` is an owned directory fd; closed via `closedir` below.
        let dirp = unsafe { libc::fdopendir(raw_iter) };
        if dirp.is_null() {
            unsafe { libc::close(raw_iter) };
            return Err(format!(
                "fdopendir {}: {}",
                norm.display(),
                std::io::Error::last_os_error()
            ));
        }
        let mut out = Vec::new();
        loop {
            // SAFETY: valid `DIR*` from `fdopendir`.
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                break;
            }
            let c_name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let bytes = c_name.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            use std::os::unix::ffi::OsStrExt;
            let name = OsStr::from_bytes(bytes);
            // Verify entry is a regular, non-symlink, single-link file via `openat`.
            if let Ok(f) = open_file_at_unix(dir_fd.as_raw_fd(), name, libc::O_RDONLY, 0) {
                if check_open_file_identity(&f).is_ok() {
                    out.push(norm.join(name));
                }
            }
        }
        unsafe { libc::closedir(dirp) };
        return Ok(out);
    }

    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| format!("read dir {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("read dir entry: {e}"))?;
        let path = entry.path();
        if is_portable() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() || ft.is_symlink() {
                continue;
            }
            // Verify opened-file identity (rejects hardlinks & reparse points on Windows)
            // so a pre-planted hardlink is skipped cleanly instead of aborting export.
            if open_confined_read(&path).is_err() {
                continue;
            }
        } else if !path.is_file() {
            // Standard mode preserves legacy symlink-following vault enumeration.
            continue;
        }
        out.push(path);
    }
    Ok(out)
}

/// Create a directory tree with private `0o700` permissions on Unix (used only
/// for Portable Mode roots and secret-key parent directories).
pub fn create_private_dir_all(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(dir)
            .map_err(|e| format!("create directory {}: {e}", dir.display()))?;
        // Tighten permissions via opened dirfd (O_NOFOLLOW | O_DIRECTORY), never path-based chmod.
        if let Ok(fd) = open_root_dirfd(dir) {
            fchmod_private_dir(fd.as_raw_fd(), dir);
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir).map_err(|e| format!("create directory {}: {e}", dir.display()))
    }
}

// ============================================================================
// Desktop-only activation, startup init, scope planning, and relaunch
// ============================================================================

#[cfg(not(target_os = "android"))]
fn capture_host_app_dirs() -> HostAppDirs {
    let Some(base) = directories::BaseDirs::new() else {
        return HostAppDirs {
            data: None,
            config: None,
            cache: None,
            local_data: None,
            log: None,
        };
    };
    let data = Some(normalize_path_preserving_missing(
        &base.data_dir().join(APP_IDENTIFIER),
    ));
    let config = Some(normalize_path_preserving_missing(
        &base.config_dir().join(APP_IDENTIFIER),
    ));
    let cache = Some(normalize_path_preserving_missing(
        &base.cache_dir().join(APP_IDENTIFIER),
    ));
    let local_data = Some(normalize_path_preserving_missing(
        &base.data_local_dir().join(APP_IDENTIFIER),
    ));
    #[cfg(target_os = "macos")]
    let log = Some(normalize_path_preserving_missing(
        &base.home_dir().join("Library/Logs").join(APP_IDENTIFIER),
    ));
    #[cfg(not(target_os = "macos"))]
    let log = Some(normalize_path_preserving_missing(
        &base.data_local_dir().join(APP_IDENTIFIER).join("logs"),
    ));
    HostAppDirs {
        data,
        config,
        cache,
        local_data,
        log,
    }
}

/// Detect `<Name>.app` bundle path when `exe` is inside `<Name>.app/Contents/MacOS/<bin>`.
#[cfg(not(target_os = "android"))]
pub fn macos_app_bundle_path(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let app_bundle = contents_dir.parent()?;
    let name = app_bundle.file_name()?.to_str()?;
    if name.ends_with(".app") {
        Some(app_bundle.to_path_buf())
    } else {
        None
    }
}

/// Guard auto-detect on macOS: never auto-trigger Portable Mode when running
/// from `/Applications`, `/System`, or an AppTranslocation mount.
#[cfg(not(target_os = "android"))]
pub fn is_disallowed_macos_auto_detect_bundle(bundle_path: &Path) -> bool {
    let norm = lexical_normalize(bundle_path);
    if norm.starts_with("/Applications")
        || norm.starts_with("/System/Volumes/Data/Applications")
        || norm.starts_with("/System")
    {
        return true;
    }
    norm.components().any(|c| match c {
        Component::Normal(seg) => seg.to_string_lossy().contains("AppTranslocation"),
        _ => false,
    })
}

#[cfg(not(target_os = "android"))]
fn os_str_has_nul(s: &OsStr) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().contains(&0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().any(|u| u == 0)
    }
}

#[cfg(not(target_os = "android"))]
fn os_str_trim_non_empty(s: &OsStr) -> Option<OsString> {
    if let Some(utf8) = s.to_str() {
        let trimmed = utf8.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(OsString::from(trimmed))
        }
    } else if s.is_empty() {
        None
    } else {
        // Non-UTF-8 OS path: preserve verbatim rather than discarding!
        Some(s.to_os_string())
    }
}

#[cfg(not(target_os = "android"))]
fn os_str_strip_prefix_ascii<'a>(s: &'a OsStr, prefix: &str) -> Option<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        s.as_bytes()
            .strip_prefix(prefix.as_bytes())
            .map(|rest| OsString::from_vec(rest.to_vec()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide_pre: Vec<u16> = prefix.encode_utf16().collect();
        let wide_s: Vec<u16> = s.encode_wide().collect();
        wide_s
            .strip_prefix(wide_pre.as_slice())
            .map(OsString::from_wide)
    }
}

#[cfg(not(target_os = "android"))]
fn looks_like_cli_flag(s: &OsStr) -> bool {
    s == OsStr::new("-") || os_str_strip_prefix_ascii(s, "--").is_some()
}

/// Resolve the portable anchor directory next to the running binary/AppImage/`.app`.
/// `APPIMAGE` is ONLY honored on Linux (`target_is_linux == true`).
#[cfg(not(target_os = "android"))]
fn resolve_portable_anchor(
    exe: &Path,
    appimage_env: Option<&OsStr>,
    cwd: Option<&Path>,
    for_auto_detect: bool,
    target_is_linux: bool,
) -> Option<PathBuf> {
    // 1. Linux AppImage (`APPIMAGE` env var, gated strictly to Linux).
    if target_is_linux {
        if let Some(raw) = appimage_env.and_then(os_str_trim_non_empty) {
            let p = PathBuf::from(raw);
            let abs = if p.is_absolute() {
                p
            } else if let Some(c) = cwd {
                c.join(p)
            } else {
                return None;
            };
            return abs.parent().map(Path::to_path_buf);
        }
    }

    // 2. macOS `.app` bundle.
    if let Some(bundle) = macos_app_bundle_path(exe) {
        if for_auto_detect && is_disallowed_macos_auto_detect_bundle(&bundle) {
            return None;
        }
        return bundle.parent().map(Path::to_path_buf);
    }

    // 3. Standard Linux / Windows binary.
    exe.parent().map(Path::to_path_buf)
}

#[cfg(not(target_os = "android"))]
fn is_truthy_env(val: &OsStr) -> bool {
    val.to_str()
        .map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

#[cfg(not(target_os = "android"))]
fn has_auto_detect_marker(anchor: &Path) -> bool {
    let portable_marker = anchor.join("portable");
    if let Ok(meta) = fs::symlink_metadata(&portable_marker) {
        if !is_symlink_or_reparse(&meta) && (meta.file_type().is_file() || meta.file_type().is_dir())
        {
            return true;
        }
    }
    let data_marker = anchor.join("ripley-data");
    if let Ok(meta) = fs::symlink_metadata(&data_marker) {
        if !is_symlink_or_reparse(&meta) && meta.file_type().is_dir() {
            return true;
        }
    }
    false
}

#[cfg(not(target_os = "android"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationChoice {
    pub root: PathBuf,
    pub trigger: &'static str,
}

/// Pure OS-native activation resolver implementing exact Revision 9 precedence:
/// 1. CLI `--data-dir <path>` or `--data-dir=<path>` (fail-closed on missing/flag/empty/NUL)
/// 2. CLI `--portable`
/// 3. Env `RIPLEY_DATA_DIR=<path>` (non-empty OS path, reject NUL — never drops non-UTF-8!)
/// 4. Env `RIPLEY_PORTABLE=1|true|yes` (case-insensitive)
/// 5. Auto-detect marker (`portable` file/dir or `ripley-data` dir next to anchor)
/// 6. Standard mode (`Ok(None)`)
#[cfg(not(target_os = "android"))]
pub fn resolve_activation_os(
    args: &[OsString],
    env_data_dir: Option<&OsStr>,
    env_portable: Option<&OsStr>,
    exe: Option<&Path>,
    appimage_env: Option<&OsStr>,
    cwd: Option<&Path>,
    target_is_linux: bool,
) -> Result<Option<ActivationChoice>, String> {
    let mut cli_data_dir: Option<OsString> = None;
    let mut cli_portable = false;

    let mut i = 1; // skip argv[0]
    while i < args.len() {
        let arg = args[i].as_os_str();
        if arg == OsStr::new("--") {
            break;
        }
        if let Some(val) = os_str_strip_prefix_ascii(arg, "--data-dir=") {
            if val.is_empty() || os_str_has_nul(&val) {
                return Err("Invalid --data-dir value (empty or contains NUL)".into());
            }
            cli_data_dir = Some(val);
        } else if arg == OsStr::new("--data-dir") {
            let next = args
                .get(i + 1)
                .ok_or_else(|| "Missing path argument after --data-dir".to_string())?;
            if next.is_empty() || os_str_has_nul(next) || looks_like_cli_flag(next) {
                return Err(format!(
                    "Invalid or missing path argument after --data-dir (got {:?})",
                    next
                ));
            }
            cli_data_dir = Some(next.clone());
            i += 1;
        } else if arg == OsStr::new("--portable") {
            cli_portable = true;
        }
        i += 1;
    }

    // 1. CLI --data-dir
    if let Some(raw) = cli_data_dir {
        let p = PathBuf::from(&raw);
        let abs = if p.is_absolute() {
            p
        } else if let Some(c) = cwd {
            c.join(p)
        } else {
            return Err("Cannot resolve relative --data-dir without current directory".into());
        };
        return Ok(Some(ActivationChoice {
            root: abs,
            trigger: "cli:--data-dir",
        }));
    }

    // 2. CLI --portable
    if cli_portable {
        let anchor = exe
            .and_then(|e| resolve_portable_anchor(e, appimage_env, cwd, false, target_is_linux))
            .ok_or_else(|| "Cannot determine executable directory for --portable".to_string())?;
        return Ok(Some(ActivationChoice {
            root: anchor.join("ripley-data"),
            trigger: "cli:--portable",
        }));
    }

    // 3. Env RIPLEY_DATA_DIR (OS-native: preserves non-UTF-8 paths and never falls back silently!)
    if let Some(raw) = env_data_dir {
        if !raw.is_empty() {
            if os_str_has_nul(raw) {
                return Err("Invalid RIPLEY_DATA_DIR (contains NUL)".into());
            }
            let p = PathBuf::from(raw);
            let abs = if p.is_absolute() {
                p
            } else if let Some(c) = cwd {
                c.join(p)
            } else {
                return Err(
                    "Cannot resolve relative RIPLEY_DATA_DIR without current directory".into(),
                );
            };
            return Ok(Some(ActivationChoice {
                root: abs,
                trigger: "env:RIPLEY_DATA_DIR",
            }));
        }
    }

    // 4. Env RIPLEY_PORTABLE
    if let Some(raw) = env_portable {
        if is_truthy_env(raw) {
            let anchor = exe
                .and_then(|e| resolve_portable_anchor(e, appimage_env, cwd, false, target_is_linux))
                .ok_or_else(|| {
                    "Cannot determine executable directory for RIPLEY_PORTABLE".to_string()
                })?;
            return Ok(Some(ActivationChoice {
                root: anchor.join("ripley-data"),
                trigger: "env:RIPLEY_PORTABLE",
            }));
        }
    }

    // 5. Auto-detect marker next to anchor
    if let Some(anchor) =
        exe.and_then(|e| resolve_portable_anchor(e, appimage_env, cwd, true, target_is_linux))
    {
        if has_auto_detect_marker(&anchor) {
            return Ok(Some(ActivationChoice {
                root: anchor.join("ripley-data"),
                trigger: "auto-detect",
            }));
        }
    }

    Ok(None)
}

#[cfg(not(target_os = "android"))]
const MANAGED_SUBDIRS: &[&str] = &[
    "data",
    "data/wallets",
    "data/ros-kv",
    "data/ota",
    "data/wallpapers",
    "data/local-ai",
    "data/vpn",
    "data/arti-state",
    "cache",
    "cache/arti-cache",
    "logs",
    "webview",
    "webview/main",
    "webview/browser-win",
    "webview/browser-embed",
    "webview/xapp",
    "webview/vpn",
];

#[cfg(target_os = "linux")]
const LINUX_XDG_SUBDIRS: &[&str] = &["xdg", "xdg/config", "xdg/data", "xdg/cache"];

#[cfg(not(target_os = "android"))]
fn write_probe_dir(
    canonical_root: &Path,
    #[cfg(unix)] root_fd: RawFd,
    rel_dir: &str,
) -> Result<(), String> {
    let probe_name = OsString::from(format!(".ripley-write-probe-{}", random_hex_16()));
    let dir = canonical_root.join(rel_dir);

    #[cfg(unix)]
    {
        let dir_fd = open_rel_dir_unix(root_fd, Path::new(rel_dir), false, false)?;
        let mut file = open_file_at_unix(
            dir_fd.as_raw_fd(),
            &probe_name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
        .map_err(|e| {
            format!(
                "Portable directory {} is not writable (write probe failed: {e})",
                dir.display()
            )
        })?;
        let check_res = (|| -> Result<(), String> {
            #[cfg(windows)]
            verify_windows_handle_confined(canonical_root, &file)?;
            check_open_file_identity(&file)?;
            file.write_all(b"ok")
                .map_err(|e| format!("write probe write failed in {}: {e}", dir.display()))?;
            file.sync_all()
                .map_err(|e| format!("write probe sync failed in {}: {e}", dir.display()))?;
            Ok(())
        })();
        drop(file);
        let unlink_res = unlink_at_unix(dir_fd.as_raw_fd(), &probe_name)
            .map_err(|e| format!("write probe cleanup failed in {}: {e}", dir.display()));
        check_res?;
        unlink_res?;
        Ok(())
    }

    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        let (_pinned_dir, pinned_dir_path) = open_pinned_windows_dir(Some(canonical_root), &dir)?;
        #[cfg(windows)]
        let probe = pinned_dir_path.join(&probe_name);
        #[cfg(not(windows))]
        let probe = dir.join(&probe_name);
        verify_confined_path_under(canonical_root, &probe)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let mut file = open_no_follow(&mut opts, &probe).map_err(|e| {
            format!(
                "Portable directory {} is not writable (write probe failed: {e})",
                dir.display()
            )
        })?;
        let check_res = (|| -> Result<(), String> {
            #[cfg(windows)]
            verify_windows_handle_confined(canonical_root, &file)?;
            check_open_file_identity(&file)?;
            file.write_all(b"ok")
                .map_err(|e| format!("write probe write failed in {}: {e}", dir.display()))?;
            file.sync_all()
                .map_err(|e| format!("write probe sync failed in {}: {e}", dir.display()))?;
            Ok(())
        })();
        drop(file);
        let unlink_res = fs::remove_file(&probe)
            .map_err(|e| format!("write probe cleanup failed in {}: {e}", dir.display()));
        check_res?;
        unlink_res?;
        Ok(())
    }
}

#[cfg(not(target_os = "android"))]
fn acquire_instance_lock_with_timeout(
    canonical_root: &Path,
    #[cfg(unix)] root_fd: RawFd,
    timeout: std::time::Duration,
    step: std::time::Duration,
) -> Result<File, String> {
    let lock_path = canonical_root.join(".lock");
    let file = {
        #[cfg(unix)]
        {
            open_file_at_unix(
                root_fd,
                OsStr::new(".lock"),
                libc::O_RDWR | libc::O_CREAT,
                0o600,
            )
            .map_err(|e| format!("open portable lock {}: {e}", lock_path.display()))?
        }
        #[cfg(not(unix))]
        {
            #[cfg(windows)]
            let (_pinned_root, pinned_root_path) =
                open_pinned_windows_dir(Some(canonical_root), canonical_root)?;
            #[cfg(windows)]
            let target_lock = pinned_root_path.join(".lock");
            #[cfg(not(windows))]
            let target_lock = lock_path.clone();
            verify_confined_path_under(canonical_root, &target_lock)?;
            let mut opts = OpenOptions::new();
            opts.read(true).write(true).create(true);
            let f = open_no_follow(&mut opts, &target_lock)
                .map_err(|e| format!("open portable lock {}: {e}", target_lock.display()))?;
            #[cfg(windows)]
            verify_windows_handle_confined(canonical_root, &f)?;
            f
        }
    };
    check_open_file_identity(&file)?;

    let deadline = std::time::Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "Another Ripley Terminal instance is already using this portable directory ({})",
                        canonical_root.display()
                    ));
                }
                std::thread::sleep(step);
            }
            Err(fs::TryLockError::Error(e)) => {
                return Err(format!(
                    "Failed to lock portable directory {}: {e}",
                    lock_path.display()
                ));
            }
        }
    }
}

/// Core portable initialization logic separated from global `OnceLock` + `exit(1)`.
/// Ordering:
/// 1. Pre-canonicalization symlink/reparse walk on `<portable_root>`.
/// 2. Host-overlap check (case-insensitive on Windows/macOS).
/// 3. Create & canonicalize `<portable_root>`, refresh previously-missing host paths
///    and re-check host overlap, open verified root directory handle (`root_fd`).
/// 4. Acquire exclusive `<canonical_root>/.lock` FIRST before creating/chmodding
///    managed subdirectories or running write probes!
/// 5. Create/validate/`fchmod(0o700)` all managed subdirs via `root_fd`.
/// 6. Audit `data/arti-state` and `cache/arti-cache` trees against pre-planted links.
/// 7. Write-probe EVERY required root (`data`, `cache`, `logs`, `webview`, Linux `xdg`),
///    treating cleanup unlink failure as fatal.
#[cfg(not(target_os = "android"))]
fn prepare_portable_root(
    raw_root: &Path,
    host_dirs: &HostAppDirs,
    original_xdg_env: Vec<(&'static str, Option<OsString>)>,
    trigger: &'static str,
    lock_timeout: std::time::Duration,
) -> Result<(PortableState, File), String> {
    let lexical_root = lexical_normalize(raw_root);
    if !lexical_root.is_absolute() {
        return Err(format!(
            "Portable root must be absolute: {}",
            raw_root.display()
        ));
    }
    // Native WebView backends (Wry/WebKitGTK `to_string_lossy()`) require valid UTF-8
    // paths; reject non-UTF-8 portable roots fail-closed rather than diverging from Rust.
    if lexical_root.to_str().is_none() {
        return Err(
            "Portable root path must be valid UTF-8 (required by native WebView storage backends)"
                .into(),
        );
    }

    // 1. Pre-canonicalization symlink / reparse walk on `<portable_root>`.
    validate_no_symlinks_from_root(&lexical_root, true)?;

    // 2. Host-overlap rejection BEFORE creating directories.
    let norm_root = normalize_path_preserving_missing(&lexical_root);
    for host_dir in host_dirs.all_paths() {
        if paths_overlap(&norm_root, &host_dir) {
            return Err(format!(
                "Portable root {} overlaps host application directory {} — refusing to start",
                norm_root.display(),
                host_dir.display()
            ));
        }
    }

    // 3. Open/create `<portable_root>` stepwise via `openat`/`mkdirat` on Unix (NO pre-lock
    //    `fchmod` on existing root so a losing second instance cannot mutate permissions!),
    //    canonicalize, and refresh previously-missing host paths to catch case aliases.
    #[cfg(unix)]
    let root_fd = open_or_create_root_dirfd_stepwise(&lexical_root, true)?;
    #[cfg(not(unix))]
    {
        fs::create_dir_all(&lexical_root)
            .map_err(|e| format!("create portable root {}: {e}", lexical_root.display()))?;
        validate_no_symlinks_from_root(&lexical_root, true)?;
    }

    let canonical_root = fs::canonicalize(&lexical_root)
        .map_err(|e| format!("canonicalize portable root {}: {e}", lexical_root.display()))?;
    if canonical_root.to_str().is_none() {
        return Err("Canonical portable root path must be valid UTF-8".into());
    }
    #[cfg(windows)]
    verify_windows_dir_handle(&canonical_root)?;

    let refreshed_host_dirs = HostAppDirs {
        data: host_dirs.data.as_deref().map(normalize_path_preserving_missing),
        config: host_dirs.config.as_deref().map(normalize_path_preserving_missing),
        cache: host_dirs.cache.as_deref().map(normalize_path_preserving_missing),
        local_data: host_dirs
            .local_data
            .as_deref()
            .map(normalize_path_preserving_missing),
        log: host_dirs.log.as_deref().map(normalize_path_preserving_missing),
    };
    for host_dir in host_dirs
        .all_paths()
        .into_iter()
        .chain(refreshed_host_dirs.all_paths())
    {
        if paths_overlap(&canonical_root, &host_dir) {
            return Err(format!(
                "Canonical portable root {} overlaps host application directory {}",
                canonical_root.display(),
                host_dir.display()
            ));
        }
    }

    // 4. Acquire exclusive `.lock` FIRST — before chmodding root, mutating subdirs, or probing.
    let lock_file = acquire_instance_lock_with_timeout(
        &canonical_root,
        #[cfg(unix)]
        root_fd.as_raw_fd(),
        lock_timeout,
        std::time::Duration::from_millis(100),
    )?;

    // Now that we hold exclusive ownership of `<portable_root>`, tighten root permissions.
    #[cfg(unix)]
    fchmod_private_dir(root_fd.as_raw_fd(), &canonical_root);

    // 5. Create (`0o700` via `mkdirat` + `fchmod`) & validate ALL managed subdirs under lock.
    for sub in MANAGED_SUBDIRS {
        #[cfg(unix)]
        {
            let _sub_fd = open_rel_dir_unix(root_fd.as_raw_fd(), Path::new(sub), true, true)?;
        }
        #[cfg(not(unix))]
        {
            let dir = canonical_root.join(sub);
            ensure_confined_dir_under(&canonical_root, &dir)?;
        }
        let dir = canonical_root.join(sub);
        let canon_sub = fs::canonicalize(&dir)
            .map_err(|e| format!("canonicalize portable subdir {}: {e}", dir.display()))?;
        if !starts_with_fs(
            &canon_sub,
            &canonical_root,
            cfg!(any(target_os = "windows", target_os = "macos")),
        ) {
            return Err(format!(
                "Portable subdir escapes canonical root: {}",
                canon_sub.display()
            ));
        }
    }

    #[cfg(target_os = "linux")]
    for sub in LINUX_XDG_SUBDIRS {
        let _sub_fd = open_rel_dir_unix(root_fd.as_raw_fd(), Path::new(sub), true, true)?;
    }

    // 6. Audit ALL externally-consumed subtrees (Arti, WebViews, Wallpapers, Logs, Linux XDG)
    //    up front against pre-planted symlinks, reparse points, hardlinks, and FIFOs.
    for subtree in [
        "data/arti-state",
        "cache/arti-cache",
        "data/wallpapers",
        "webview",
        "logs",
    ] {
        audit_confined_tree_under(&canonical_root, &canonical_root.join(subtree))?;
    }
    #[cfg(target_os = "linux")]
    audit_confined_tree_under(&canonical_root, &canonical_root.join("xdg"))?;

    // 7. Write-probe EVERY required root (`data`, `cache`, `logs`, `webview`, and Linux `xdg`).
    for rel in ["data", "cache", "logs", "webview"] {
        write_probe_dir(
            &canonical_root,
            #[cfg(unix)]
            root_fd.as_raw_fd(),
            rel,
        )?;
    }
    #[cfg(target_os = "linux")]
    write_probe_dir(&canonical_root, root_fd.as_raw_fd(), "xdg")?;

    let state = PortableState {
        data: canonical_root.join("data"),
        cache: canonical_root.join("cache"),
        logs: canonical_root.join("logs"),
        webview: canonical_root.join("webview"),
        #[cfg(target_os = "linux")]
        xdg: canonical_root.join("xdg"),
        #[cfg(unix)]
        root_fd,
        original_xdg_env,
        root: canonical_root,
        host_dirs: refreshed_host_dirs,
        trigger,
    };

    Ok((state, lock_file))
}

/// Early single-threaded startup hook for Portable Mode.
/// MUST be called at the very top of `desktop::run()` BEFORE spawning any threads,
/// configuring Linux WebView env, or constructing `tauri::Builder`.
#[cfg(not(target_os = "android"))]
pub fn init_portable_mode() {
    let args: Vec<OsString> = std::env::args_os().collect();
    let env_data_dir = std::env::var_os("RIPLEY_DATA_DIR");
    let env_portable = std::env::var_os("RIPLEY_PORTABLE");
    #[cfg(target_os = "linux")]
    let appimage_env = std::env::var_os("APPIMAGE");
    #[cfg(not(target_os = "linux"))]
    let appimage_env: Option<OsString> = None;
    let exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().ok();

    let choice = match resolve_activation_os(
        &args,
        env_data_dir.as_deref(),
        env_portable.as_deref(),
        exe.as_deref(),
        appimage_env.as_deref(),
        cwd.as_deref(),
        cfg!(target_os = "linux"),
    ) {
        Ok(Some(c)) => c,
        Ok(None) => return, // Standard mode — zero behavior change.
        Err(e) => {
            eprintln!("[portable/fatal] {e}");
            std::process::exit(1);
        }
    };

    // Snapshot original XDG environment BEFORE any mutation (restored on child relaunch!).
    let original_xdg_env: Vec<(&'static str, Option<OsString>)> = XDG_VARS
        .iter()
        .map(|&k| (k, std::env::var_os(k)))
        .collect();

    // Capture & normalize original host app directories BEFORE any env mutation.
    let host_dirs = capture_host_app_dirs();

    let (state, lock_file) = match prepare_portable_root(
        &choice.root,
        &host_dirs,
        original_xdg_env,
        choice.trigger,
        std::time::Duration::from_secs(10),
    ) {
        Ok(ok) => ok,
        Err(e) => {
            eprintln!("[portable/fatal] {e}");
            std::process::exit(1);
        }
    };

    // Hold the exclusive `.lock` for process lifetime.
    if let Ok(mut guard) = PORTABLE_LOCK.lock() {
        *guard = Some(lock_file);
    }

    // Single-threaded environment sanitization.
    // SAFETY: `init_portable_mode()` runs at the very top of `desktop::run()` before
    // Tokio, Tauri, or any worker thread is spawned.
    std::env::remove_var("ARTI_FS_DISABLE_PERMISSION_CHECKS");
    #[cfg(target_os = "windows")]
    std::env::remove_var("WEBVIEW2_USER_DATA_FOLDER");
    #[cfg(target_os = "linux")]
    {
        std::env::set_var("XDG_CONFIG_HOME", state.xdg.join("config"));
        std::env::set_var("XDG_DATA_HOME", state.xdg.join("data"));
        std::env::set_var("XDG_CACHE_HOME", state.xdg.join("cache"));
    }

    let root_display = state.root.display().to_string();
    let trigger = state.trigger;
    let _ = PORTABLE.set(state);
    eprintln!("[portable] Portable Mode active (trigger={trigger}, root={root_display})");
}

// ============================================================================
// Asset Protocol & tauri-plugin-fs Scope Planning (Unit-Testable)
// ============================================================================

#[cfg(not(target_os = "android"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableScopePlan {
    pub asset_forbid_dirs: Vec<PathBuf>,
    pub asset_allow_dir: PathBuf,
    pub fs_forbid_dirs: Vec<PathBuf>,
}

/// Pure scope planner for Portable Mode.
/// Computes deduplicated recursive `forbid` directories (retaining normalized deny
/// paths even when those host directories do not yet exist on a fresh machine) and
/// the single portable `allow` directory (`<portable_root>/data/wallpapers`).
///
/// Fails closed if any host/post-XDG forbid path (or its `wallpapers` child, after
/// resolving existing symlinks) overlaps `<portable_root>/data/wallpapers`, because
/// Tauri canonicalizes scope paths and deny-wins would block portable wallpapers.
#[cfg(not(target_os = "android"))]
pub fn portable_scope_plan(
    normalized_host_dirs: &[PathBuf],
    post_xdg_dirs: &[PathBuf],
    portable_root: &Path,
) -> Result<PortableScopePlan, String> {
    let asset_allow_dir = portable_root.join("data").join("wallpapers");
    let allow_norm = normalize_path_preserving_missing(&asset_allow_dir);

    let mut fs_forbid_dirs: Vec<PathBuf> = Vec::new();
    let mut asset_forbid_dirs: Vec<PathBuf> = Vec::new();

    for dir in normalized_host_dirs.iter().chain(post_xdg_dirs.iter()) {
        let dir_norm = normalize_path_preserving_missing(dir);
        if paths_overlap(&dir_norm, &allow_norm) {
            return Err(format!(
                "Host/XDG directory {} aliases portable wallpapers directory {} — refusing to start",
                dir.display(),
                allow_norm.display()
            ));
        }
        if !fs_forbid_dirs.contains(dir) {
            fs_forbid_dirs.push(dir.clone());
        }
        let wp = dir.join("wallpapers");
        let wp_norm = normalize_path_preserving_missing(&wp);
        if paths_overlap(&wp_norm, &allow_norm) {
            return Err(format!(
                "Host/XDG wallpapers path {} aliases portable wallpapers directory {} — refusing to start",
                wp.display(),
                allow_norm.display()
            ));
        }
        if !asset_forbid_dirs.contains(&wp) {
            asset_forbid_dirs.push(wp);
        }
    }

    Ok(PortableScopePlan {
        asset_forbid_dirs,
        asset_allow_dir,
        fs_forbid_dirs,
    })
}

#[cfg(not(target_os = "android"))]
fn fold_not_found_scope_err(res: tauri::Result<()>) -> Result<(), String> {
    match res {
        Ok(()) => Ok(()),
        Err(tauri::Error::Io(ref io_err)) if io_err.kind() == std::io::ErrorKind::NotFound => {
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(not(target_os = "android"))]
fn apply_scope_plan_to(
    plan: &PortableScopePlan,
    asset_scope: &tauri::fs::Scope,
    fs_scope: &tauri::fs::Scope,
) -> Result<(), String> {
    for forbid in &plan.asset_forbid_dirs {
        fold_not_found_scope_err(asset_scope.forbid_directory(forbid, true))
            .map_err(|e| format!("forbid asset dir {}: {e}", forbid.display()))?;
    }
    fold_not_found_scope_err(asset_scope.allow_directory(&plan.asset_allow_dir, true)).map_err(
        |e| {
            format!(
                "allow portable asset dir {}: {e}",
                plan.asset_allow_dir.display()
            )
        },
    )?;

    for forbid in &plan.fs_forbid_dirs {
        fold_not_found_scope_err(fs_scope.forbid_directory(forbid, true))
            .map_err(|e| format!("forbid fs dir {}: {e}", forbid.display()))?;
    }
    Ok(())
}

/// Apply Portable Mode scope restrictions to both Tauri's `asset_protocol_scope()`
/// and `tauri-plugin-fs` (`FsExt::try_fs_scope()`). Fails closed on missing scope
/// state, failed app-dir lookups, host-to-portable symlink aliases, or any non-`NotFound` error.
#[cfg(not(target_os = "android"))]
pub fn apply_portable_scopes(app: &tauri::App) -> Result<(), String> {
    use tauri_plugin_fs::FsExt;

    let Some(state) = PORTABLE.get() else {
        return Ok(());
    };

    let host_dirs = state.host_dirs.all_paths();

    let mut post_xdg_dirs = Vec::new();
    for (label, res) in [
        ("app_data_dir", app.path().app_data_dir()),
        ("app_config_dir", app.path().app_config_dir()),
        ("app_cache_dir", app.path().app_cache_dir()),
        ("app_local_data_dir", app.path().app_local_data_dir()),
        ("app_log_dir", app.path().app_log_dir()),
    ] {
        let p = res.map_err(|e| format!("resolve post-XDG {label} for portable scope: {e}"))?;
        let norm = normalize_path_preserving_missing(&p);
        if !post_xdg_dirs.contains(&norm) {
            post_xdg_dirs.push(norm);
        }
    }

    let plan = portable_scope_plan(&host_dirs, &post_xdg_dirs, &state.root)?;
    let asset_scope = app.asset_protocol_scope();
    let fs_scope = app
        .try_fs_scope()
        .ok_or_else(|| "tauri-plugin-fs scope unavailable in Portable Mode".to_string())?;

    apply_scope_plan_to(&plan, &asset_scope, &fs_scope)
}

// ============================================================================
// Deterministic Portable Relaunch (`set_ui_mode`)
// ============================================================================

#[cfg(not(target_os = "android"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelaunchSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env_overrides: Vec<(&'static str, Option<OsString>)>,
}

/// Pure OS-native helper that rewrites CLI args for portable relaunch: strips any
/// previous `--data-dir <val>`, `--data-dir=<val>`, and `--portable`, then inserts
/// `--data-dir <canonical_root>` BEFORE any `--` separator. Restores original
/// pre-mutation `XDG_*_HOME` env vars on the child so Linux relaunch never captures
/// `<portable_root>/xdg/...` as host directories. `APPIMAGE` is only honored on Linux.
#[cfg(not(target_os = "android"))]
pub fn build_relaunch_spec_os(
    exe: &Path,
    appimage_env: Option<&OsStr>,
    cwd: Option<&Path>,
    current_args: &[OsString],
    canonical_root: &Path,
    original_xdg_env: &[(&'static str, Option<OsString>)],
    target_is_linux: bool,
    target_is_macos: bool,
) -> Result<RelaunchSpec, String> {
    let mut cleaned: Vec<OsString> = Vec::new();
    let mut passthrough_tail: Vec<OsString> = Vec::new();
    let mut i = 1; // skip argv[0]
    let mut passthrough = false;
    while i < current_args.len() {
        let arg = current_args[i].as_os_str();
        if !passthrough {
            if arg == OsStr::new("--") {
                passthrough = true;
                passthrough_tail.push(current_args[i].clone());
                i += 1;
                continue;
            }
            if arg == OsStr::new("--portable")
                || os_str_strip_prefix_ascii(arg, "--data-dir=").is_some()
            {
                i += 1;
                continue;
            }
            if arg == OsStr::new("--data-dir") {
                i += 2;
                continue;
            }
            cleaned.push(current_args[i].clone());
        } else {
            passthrough_tail.push(current_args[i].clone());
        }
        i += 1;
    }

    cleaned.push(OsString::from("--data-dir"));
    cleaned.push(canonical_root.as_os_str().to_os_string());
    cleaned.extend(passthrough_tail);

    let env_overrides = original_xdg_env.to_vec();

    // 1. Linux AppImage (gated strictly to Linux).
    if target_is_linux {
        if let Some(raw) = appimage_env.and_then(os_str_trim_non_empty) {
            let p = PathBuf::from(raw);
            let program = if p.is_absolute() {
                p
            } else if let Some(c) = cwd {
                c.join(p)
            } else {
                return Err("Cannot resolve relative APPIMAGE path for relaunch".into());
            };
            return Ok(RelaunchSpec {
                program,
                args: cleaned,
                env_overrides,
            });
        }
    }

    // 2. macOS `.app` bundle
    if target_is_macos {
        if let Some(bundle) = macos_app_bundle_path(exe) {
            let mut args = vec![
                OsString::from("-n"),
                bundle.into_os_string(),
                OsString::from("--args"),
            ];
            args.extend(cleaned);
            return Ok(RelaunchSpec {
                program: PathBuf::from("/usr/bin/open"),
                args,
                env_overrides,
            });
        }
    }

    Ok(RelaunchSpec {
        program: exe.to_path_buf(),
        args: cleaned,
        env_overrides,
    })
}

/// Relaunch the app in Portable Mode while keeping `<root>/.lock` HELD until OS
/// process termination. Restores pre-mutation `XDG_*_HOME` on the child `Command`.
/// If `Command::spawn()` fails, returns `Err` and leaves the current instance alive.
#[cfg(not(target_os = "android"))]
pub async fn relaunch_portable(app: &AppHandle) -> Result<(), String> {
    let state = PORTABLE
        .get()
        .ok_or_else(|| "relaunch_portable called outside Portable Mode".to_string())?;
    let exe = std::env::current_exe().map_err(|e| format!("resolve current_exe: {e}"))?;
    #[cfg(target_os = "linux")]
    let appimage_env = std::env::var_os("APPIMAGE");
    #[cfg(not(target_os = "linux"))]
    let appimage_env: Option<OsString> = None;
    let cwd = std::env::current_dir().ok();
    let current_args: Vec<OsString> = std::env::args_os().collect();

    let spec = build_relaunch_spec_os(
        &exe,
        appimage_env.as_deref(),
        cwd.as_deref(),
        &current_args,
        &state.root,
        &state.original_xdg_env,
        cfg!(target_os = "linux"),
        cfg!(target_os = "macos"),
    )?;

    let mut cmd = std::process::Command::new(&spec.program);
    cmd.args(&spec.args);
    // Restore original host XDG env on the child so it captures true host dirs
    // instead of `<portable_root>/xdg/...` and passes host-overlap validation!
    for (k, v) in &spec.env_overrides {
        match v {
            Some(val) => {
                cmd.env(k, val);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }

    // Spawn BEFORE tearing down anything — if spawn fails, keep this instance alive.
    cmd.spawn().map_err(|e| {
        format!(
            "Failed to spawn portable relaunch ({}): {e}",
            spec.program.display()
        )
    })?;

    // Explicit teardown while keeping PORTABLE_LOCK HELD until process exit.
    if let Some(net) = app.try_state::<crate::commands::linux_net::LinuxNetState>() {
        net.shutdown().await;
    }
    let unloaded = if app
        .try_state::<crate::commands::local_ai::NativeLocalAiState>()
        .is_some()
    {
        let app_clone = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            app_clone
                .state::<crate::commands::local_ai::NativeLocalAiState>()
                .shutdown(std::time::Duration::from_secs(2))
        })
        .await
        .unwrap_or(false)
    } else {
        true
    };

    if unloaded {
        app.exit(0);
    } else {
        #[cfg(unix)]
        // SAFETY: Last-resort fast exit matching `desktop.rs` `RunEvent::Exit` when
        // llama.cpp Metal inference is still active after 2 s. `.lock` is released
        // atomically by the OS kernel upon process termination.
        unsafe {
            libc::_exit(0);
        }
        #[cfg(not(unix))]
        std::process::exit(0);
    }
    Ok(())
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;

    fn mk_temp_dir(label: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "ripley-portable-test-{label}-{}",
            random_hex_16()
        ));
        fs::create_dir_all(&base).unwrap();
        fs::canonicalize(&base).unwrap()
    }

    fn os_args(xs: &[&str]) -> Vec<OsString> {
        xs.iter().map(OsString::from).collect()
    }

    #[test]
    fn activation_precedence_all_five_triggers_and_flag_guards() {
        let tmp = mk_temp_dir("triggers");
        let exe = tmp.join("ripley-terminal");

        // 6. Standard mode when nothing set and no markers exist.
        assert_eq!(
            resolve_activation_os(&os_args(&["bin"]), None, None, Some(&exe), None, Some(&tmp), true)
                .unwrap(),
            None
        );

        // 5. Auto-detect via `portable` file marker.
        fs::write(tmp.join("portable"), b"").unwrap();
        let c5 = resolve_activation_os(
            &os_args(&["bin"]),
            None,
            None,
            Some(&exe),
            None,
            Some(&tmp),
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(c5.trigger, "auto-detect");
        assert_eq!(c5.root, tmp.join("ripley-data"));

        // 4. Env RIPLEY_PORTABLE beats auto-detect.
        let c4 = resolve_activation_os(
            &os_args(&["bin"]),
            None,
            Some(OsStr::new("YES")),
            Some(&exe),
            None,
            Some(&tmp),
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(c4.trigger, "env:RIPLEY_PORTABLE");

        // 3. Env RIPLEY_DATA_DIR beats RIPLEY_PORTABLE.
        let custom_env = tmp.join("from-env");
        let c3 = resolve_activation_os(
            &os_args(&["bin"]),
            Some(custom_env.as_os_str()),
            Some(OsStr::new("1")),
            Some(&exe),
            None,
            Some(&tmp),
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(c3.trigger, "env:RIPLEY_DATA_DIR");
        assert_eq!(c3.root, custom_env);

        // 2. CLI --portable beats RIPLEY_DATA_DIR.
        let c2 = resolve_activation_os(
            &os_args(&["bin", "--portable"]),
            Some(custom_env.as_os_str()),
            Some(OsStr::new("1")),
            Some(&exe),
            None,
            Some(&tmp),
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(c2.trigger, "cli:--portable");
        assert_eq!(c2.root, tmp.join("ripley-data"));

        // 1. CLI --data-dir beats everything.
        let custom_cli = tmp.join("from-cli");
        let c1 = resolve_activation_os(
            &os_args(&["bin", "--portable", "--data-dir", custom_cli.to_str().unwrap()]),
            Some(custom_env.as_os_str()),
            Some(OsStr::new("1")),
            Some(&exe),
            None,
            Some(&tmp),
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(c1.trigger, "cli:--data-dir");
        assert_eq!(c1.root, custom_cli);

        // Fail-closed on missing, empty, or flag-as-value (`--data-dir --portable`).
        assert!(resolve_activation_os(&os_args(&["bin", "--data-dir"]), None, None, Some(&exe), None, Some(&tmp), true).is_err());
        assert!(resolve_activation_os(&os_args(&["bin", "--data-dir="]), None, None, Some(&exe), None, Some(&tmp), true).is_err());
        assert!(resolve_activation_os(&os_args(&["bin", "--data-dir", "--portable"]), None, None, Some(&exe), None, Some(&tmp), true).is_err());

        // Non-UTF-8 RIPLEY_DATA_DIR is preserved by activation (never silently falling back to
        // standard mode!), then rejected fail-closed by `prepare_portable_root` because native
        // WebView backends (Wry/WebKitGTK) require valid UTF-8 paths.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let raw = OsStr::from_bytes(b"/mnt/usb/ripley-\xff-data");
            let c_non_utf8 = resolve_activation_os(
                &os_args(&["bin"]),
                Some(raw),
                None,
                Some(&exe),
                None,
                Some(&tmp),
                true,
            )
            .unwrap()
            .unwrap();
            assert_eq!(c_non_utf8.trigger, "env:RIPLEY_DATA_DIR");
            assert_eq!(c_non_utf8.root, PathBuf::from(raw));

            let empty_host = HostAppDirs {
                data: None,
                config: None,
                cache: None,
                local_data: None,
                log: None,
            };
            let err = prepare_portable_root(
                &c_non_utf8.root,
                &empty_host,
                vec![],
                "test",
                std::time::Duration::from_millis(50),
            )
            .unwrap_err();
            assert!(err.contains("UTF-8"), "unexpected err: {err}");
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn appimage_honored_only_on_linux_and_resolves_relative_against_cwd() {
        let tmp = mk_temp_dir("appimage");
        let sub = tmp.join("usb");
        fs::create_dir_all(sub.join("ripley-data")).unwrap();
        let exe = tmp.join("mount/usr/bin/ripley-terminal");
        let args = os_args(&["bin"]);

        // Linux honors relative APPIMAGE.
        let c = resolve_activation_os(
            &args,
            None,
            None,
            Some(&exe),
            Some(OsStr::new("usb/Ripley.AppImage")),
            Some(&tmp),
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(c.trigger, "auto-detect");
        assert_eq!(c.root, sub.join("ripley-data"));

        // Non-Linux ignores APPIMAGE completely (stays standard mode).
        let c_non_linux = resolve_activation_os(
            &args,
            None,
            None,
            Some(&exe),
            Some(OsStr::new("usb/Ripley.AppImage")),
            Some(&tmp),
            false,
        )
        .unwrap();
        assert_eq!(c_non_linux, None);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn macos_bundle_auto_detect_guards() {
        let apps_exe = Path::new("/Applications/Ripley Terminal.app/Contents/MacOS/ripley-terminal");
        assert_eq!(
            macos_app_bundle_path(apps_exe),
            Some(PathBuf::from("/Applications/Ripley Terminal.app"))
        );
        assert!(is_disallowed_macos_auto_detect_bundle(Path::new(
            "/Applications/Ripley Terminal.app"
        )));
        assert!(is_disallowed_macos_auto_detect_bundle(Path::new(
            "/System/Applications/Ripley Terminal.app"
        )));
        assert!(is_disallowed_macos_auto_detect_bundle(Path::new(
            "/private/var/folders/xx/AppTranslocation/ABC/d/Ripley Terminal.app"
        )));
        assert!(!is_disallowed_macos_auto_detect_bundle(Path::new(
            "/Volumes/LUKS/Ripley Terminal.app"
        )));
    }

    #[test]
    fn host_overlap_rejected_including_missing_and_case_insensitive_aliases() {
        let tmp = mk_temp_dir("overlap");
        let missing_host =
            tmp.join("nonexistent-home/Library/Application Support/run.ripley.terminal");
        let host_dirs = HostAppDirs {
            data: Some(normalize_path_preserving_missing(&missing_host)),
            config: None,
            cache: None,
            local_data: None,
            log: None,
        };

        for candidate in [
            missing_host.clone(),
            missing_host.join("sub"),
            tmp.join("nonexistent-home"),
        ] {
            let err = prepare_portable_root(
                &candidate,
                &host_dirs,
                vec![],
                "test",
                std::time::Duration::from_millis(50),
            )
            .unwrap_err();
            assert!(err.contains("overlaps host"), "unexpected err: {err}");
        }

        // Case-insensitive alias check (simulates Windows/macOS volume semantics).
        let a = Path::new("/Users/Test/AppData/Roaming/run.ripley.terminal");
        let b = Path::new("/Users/Test/AppData/Roaming/RUN.RIPLEY.TERMINAL");
        assert!(paths_overlap_with_case(a, b, true));
        assert!(!paths_overlap_with_case(a, b, false));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn pre_canonicalization_rejects_symlinked_root_and_parent() {
        use std::os::unix::fs::symlink;

        let tmp = mk_temp_dir("symlink");
        let real_dir = tmp.join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let link_dir = tmp.join("link");
        symlink(&real_dir, &link_dir).unwrap();

        let empty_host = HostAppDirs {
            data: None,
            config: None,
            cache: None,
            local_data: None,
            log: None,
        };

        assert!(prepare_portable_root(
            &link_dir,
            &empty_host,
            vec![],
            "test",
            std::time::Duration::from_millis(50)
        )
        .is_err());

        assert!(prepare_portable_root(
            &link_dir.join("child/ripley-data"),
            &empty_host,
            vec![],
            "test",
            std::time::Duration::from_millis(50)
        )
        .is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn exclusive_lock_confined_io_fifo_and_arti_tree_audit() {
        let tmp = mk_temp_dir("lock-io");
        let root = tmp.join("portable");
        let empty_host = HostAppDirs {
            data: None,
            config: None,
            cache: None,
            local_data: None,
            log: None,
        };

        let (state, lock1) = prepare_portable_root(
            &root,
            &empty_host,
            vec![],
            "test",
            std::time::Duration::from_millis(100),
        )
        .unwrap();

        // Second instance lock on the same root must fail closed BEFORE mutating subdirs.
        let err = acquire_instance_lock_with_timeout(
            &state.root,
            #[cfg(unix)]
            state.root_fd.as_raw_fd(),
            std::time::Duration::from_millis(150),
            std::time::Duration::from_millis(25),
        )
        .unwrap_err();
        assert!(err.contains("already using"), "unexpected err: {err}");

        // Confined atomic write, read, rw_append, remove.
        let target = state.data.join("config.json");
        write_atomic_confined_under(&state.root, &target, br#"{"ok":true}"#, true).unwrap();
        assert_eq!(
            read_confined_to_string_under(&state.root, &target).unwrap(),
            r#"{"ok":true}"#
        );

        let part = state.data.join("local-ai/test.part");
        let (mut f, id1) = open_confined_rw_append_under(&state.root, &part, false).unwrap();
        f.write_all(b"hello").unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        let mut content = Vec::new();
        f.read_to_end(&mut content).unwrap();
        assert_eq!(content, b"hello");
        let (_, id2) = open_confined_read_under(&state.root, &part).unwrap();
        assert_eq!(id1, id2);
        drop(f);

        remove_confined_file_under(&state.root, &part).unwrap();
        assert!(!part.exists());

        // Path escaping portable root must fail.
        assert!(verify_confined_path_under(&state.root, &tmp.join("outside.txt")).is_err());

        // Deeply nested missing components MUST NOT be truncated by `verify_confined_path_under`!
        let deep_missing = state.root.join("missing_dir_a/missing_dir_b/model.gguf.part");
        let verified_deep = verify_confined_path_under(&state.root, &deep_missing).unwrap();
        assert_eq!(verified_deep, deep_missing);

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};

            // Symlinked file inside portable root must be refused on read, write, and remove.
            let outside = tmp.join("secret.txt");
            fs::write(&outside, b"host").unwrap();
            let evil_link = state.data.join("evil.json");
            symlink(&outside, &evil_link).unwrap();
            assert!(read_confined_bytes_under(&state.root, &evil_link).is_err());
            assert!(write_atomic_confined_under(&state.root, &evil_link, b"x", false).is_err());
            assert!(remove_confined_file_under(&state.root, &evil_link).is_err());
            assert!(outside.exists());

            // Hardlinked file inside portable root must be refused (`nlink > 1`).
            let hard_outside = tmp.join("hard.txt");
            fs::write(&hard_outside, b"hard").unwrap();
            let evil_hard = state.data.join("evil-hard.json");
            fs::hard_link(&hard_outside, &evil_hard).unwrap();
            assert!(read_confined_bytes_under(&state.root, &evil_hard).is_err());
            assert!(write_atomic_confined_under(&state.root, &evil_hard, b"x", false).is_err());
            assert!(remove_confined_file_under(&state.root, &evil_hard).is_err());

            // Unix FIFO inside portable root must return Err immediately without hanging!
            let fifo_path = state.data.join("stall.fifo");
            let c_fifo = os_str_to_cstring(fifo_path.as_os_str()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            assert!(open_confined_read_under(&state.root, &fifo_path).is_err());

            // Arti + WebView subtree audits reject pre-planted symlinks (`dir.sqlite3`, `cookies`).
            let arti_dir = state.data.join("arti-state");
            assert!(audit_confined_tree_under(&state.root, &arti_dir).is_ok());
            let planted = arti_dir.join("dir.sqlite3");
            symlink(&outside, &planted).unwrap();
            assert!(audit_confined_tree_under(&state.root, &arti_dir).is_err());
            let _ = fs::remove_file(&planted);

            let cookies = state.webview.join("main/cookies");
            symlink(&outside, &cookies).unwrap();
            assert!(audit_confined_tree_under(&state.root, &state.webview).is_err());
            let _ = fs::remove_file(&cookies);

            // WebKitGTK Network Cache internal hardlink dedup (`Blobs/` <-> `Resource/*-blob`)
            // inside `webview/<surface>/WebKitCache/` MUST be allowed when every link to the
            // inode lives inside that same `WebKitCache` directory (`seen_count == st_nlink`).
            let wk_blobs = state.webview.join("main/WebKitCache/Version 17/Blobs");
            let wk_res = state.webview.join("main/WebKitCache/Version 17/Resource");
            fs::create_dir_all(&wk_blobs).unwrap();
            fs::create_dir_all(&wk_res).unwrap();
            let blob_a = wk_blobs.join("deadbeef");
            let res_a = wk_res.join("0001-blob");
            let res_b = wk_res.join("0002-blob");
            fs::write(&blob_a, b"cached response body").unwrap();
            fs::hard_link(&blob_a, &res_a).unwrap();
            fs::hard_link(&blob_a, &res_b).unwrap(); // nlink=3, all 3 inside WebKitCache
            assert!(
                audit_confined_tree_under(&state.root, &state.webview).is_ok(),
                "self-contained WebKitCache blob hardlinks must pass audit"
            );

            // Host-planted external hardlink inside `WebKitCache/` MUST STILL be refused
            // (even if linked twice inside WebKitCache, seen_count < st_nlink).
            let wk_evil1 = wk_blobs.join("host-linked-1");
            let wk_evil2 = wk_res.join("host-linked-2");
            fs::hard_link(&hard_outside, &wk_evil1).unwrap();
            assert!(
                audit_confined_tree_under(&state.root, &state.webview).is_err(),
                "external hardlink inside WebKitCache must fail closed"
            );
            fs::hard_link(&hard_outside, &wk_evil2).unwrap();
            assert!(
                audit_confined_tree_under(&state.root, &state.webview).is_err(),
                "multiple internal links to an external host inode must still fail closed"
            );
            let _ = fs::remove_file(&wk_evil1);
            let _ = fs::remove_file(&wk_evil2);

            // Cross-surface hardlink (`webview/main/WebKitCache` <-> `webview/browser-win/WebKitCache`)
            // must also be refused.
            let other_wk = state.webview.join("browser-win/WebKitCache/Version 17/Blobs");
            fs::create_dir_all(&other_wk).unwrap();
            let cross = other_wk.join("cross-surface");
            fs::hard_link(&blob_a, &cross).unwrap();
            assert!(
                audit_confined_tree_under(&state.root, &state.webview).is_err(),
                "cross-surface WebKitCache hardlink must fail closed"
            );
            let _ = fs::remove_file(&cross);

            // Hardlinks inside `webview/main/` OUTSIDE `WebKitCache/` must still be refused.
            let c1 = state.webview.join("main/cookie-a");
            let c2 = state.webview.join("main/cookie-b");
            fs::write(&c1, b"c").unwrap();
            fs::hard_link(&c1, &c2).unwrap();
            assert!(
                audit_confined_tree_under(&state.root, &state.webview).is_err(),
                "hardlinks outside WebKitCache must still fail closed"
            );
            let _ = fs::remove_file(&c1);
            let _ = fs::remove_file(&c2);
            let _ = fs::remove_dir_all(state.webview.join("main/WebKitCache"));
            let _ = fs::remove_dir_all(state.webview.join("browser-win/WebKitCache"));

            // Standard-mode `write_atomic_confined` preserves existing 0o600 mode on Unix!
            let std_cfg = tmp.join("std-config.json");
            fs::write(&std_cfg, b"{}").unwrap();
            fs::set_permissions(&std_cfg, fs::Permissions::from_mode(0o600)).unwrap();
            write_atomic_confined(&std_cfg, br#"{"updated":true}"#, false).unwrap();
            let mode = fs::metadata(&std_cfg).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "standard mode must preserve existing 0o600 permissions");
        }

        // Releasing first lock allows re-acquisition.
        drop(lock1);
        let lock2 = acquire_instance_lock_with_timeout(
            &state.root,
            #[cfg(unix)]
            state.root_fd.as_raw_fd(),
            std::time::Duration::from_millis(100),
            std::time::Duration::from_millis(25),
        )
        .unwrap();
        drop(lock2);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn readonly_portable_root_fails_closed() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = mk_temp_dir("readonly");
        let ro = tmp.join("ro");
        fs::create_dir_all(&ro).unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o500)).unwrap();

        let empty_host = HostAppDirs {
            data: None,
            config: None,
            cache: None,
            local_data: None,
            log: None,
        };

        let res = prepare_portable_root(
            &ro.join("ripley-data"),
            &empty_host,
            vec![],
            "test",
            std::time::Duration::from_millis(50),
        );
        let _ = fs::set_permissions(&ro, fs::Permissions::from_mode(0o700));
        if unsafe { libc::geteuid() } != 0 {
            assert!(res.is_err());
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn scope_plan_effective_tauri_scope_and_host_symlink_alias_rejection() {
        let tmp = mk_temp_dir("scopes");
        let portable = tmp.join("portable");
        let portable_wp = portable.join("data/wallpapers");
        fs::create_dir_all(&portable_wp).unwrap();
        let wp_file = portable_wp.join("bg.img");
        fs::write(&wp_file, b"png").unwrap();

        // Missing host dir + existing post-XDG dir.
        let host_missing = tmp.join("missing-host/run.ripley.terminal");
        let post_xdg = portable.join("xdg/data/run.ripley.terminal");
        fs::create_dir_all(post_xdg.join("wallpapers")).unwrap();
        let xdg_wp_file = post_xdg.join("wallpapers/leak.img");
        fs::write(&xdg_wp_file, b"nope").unwrap();

        let plan = portable_scope_plan(
            &[host_missing.clone()],
            &[post_xdg.clone(), host_missing.clone()],
            &portable,
        )
        .unwrap();

        assert_eq!(plan.asset_allow_dir, portable_wp);
        assert_eq!(plan.fs_forbid_dirs.len(), 2);

        // Apply plan to real Tauri Scope instances and verify effective is_allowed behavior!
        let mock = tauri::test::mock_app();
        let empty_cfg = tauri::utils::config::FsScope::AllowedPaths(vec![]);
        let asset_scope = tauri::fs::Scope::new(&mock, &empty_cfg).unwrap();
        let fs_scope = tauri::fs::Scope::new(&mock, &empty_cfg).unwrap();
        // Simulate static `$APPDATA/wallpapers/**` pre-allow in tauri.conf.json.
        asset_scope
            .allow_directory(post_xdg.join("wallpapers"), true)
            .unwrap();
        fs_scope.allow_directory(&host_missing, true).unwrap();

        apply_scope_plan_to(&plan, &asset_scope, &fs_scope).unwrap();

        assert!(asset_scope.is_allowed(&wp_file));
        assert!(!asset_scope.is_allowed(&xdg_wp_file));
        assert!(!fs_scope.is_allowed(host_missing.join("config.json")));

        // Host wallpapers symlink aliasing portable wallpapers MUST fail closed!
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let host_real = tmp.join("real-host/run.ripley.terminal");
            fs::create_dir_all(&host_real).unwrap();
            symlink(&portable_wp, host_real.join("wallpapers")).unwrap();
            let err = portable_scope_plan(&[host_real], &[], &portable).unwrap_err();
            assert!(err.contains("aliases portable wallpapers"), "unexpected err: {err}");
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn relaunch_spec_rewrites_args_and_restores_xdg_env() {
        let root = Path::new("/mnt/luks/ripley-data");
        let exe = Path::new("/usr/local/bin/ripley-terminal");
        let args = os_args(&[
            "ripley-terminal",
            "--portable",
            "--data-dir",
            "/old/path",
            "--data-dir=/older/path",
            "--foo",
            "bar",
            "--",
            "--keep-after-sep",
        ]);
        let orig_xdg = vec![
            ("XDG_CONFIG_HOME", Some(OsString::from("/home/u/.config"))),
            ("XDG_DATA_HOME", None),
            ("XDG_CACHE_HOME", None),
        ];

        let spec = build_relaunch_spec_os(
            exe,
            Some(OsStr::new("app/Ripley.AppImage")),
            Some(Path::new("/mnt/luks")),
            &args,
            root,
            &orig_xdg,
            true,
            false,
        )
        .unwrap();
        assert_eq!(spec.program, PathBuf::from("/mnt/luks/app/Ripley.AppImage"));
        // `--data-dir <root>` MUST appear BEFORE `--` so the child parses it as a flag!
        assert_eq!(
            spec.args,
            os_args(&[
                "--foo",
                "bar",
                "--data-dir",
                "/mnt/luks/ripley-data",
                "--",
                "--keep-after-sep"
            ])
        );
        // Original XDG env (including unset vars as None) is restored on child Command!
        assert_eq!(spec.env_overrides, orig_xdg);

        // Non-Linux ignores APPIMAGE on relaunch too.
        let spec_mac = build_relaunch_spec_os(
            Path::new("/Volumes/LUKS/Ripley Terminal.app/Contents/MacOS/ripley-terminal"),
            Some(OsStr::new("app/Ripley.AppImage")),
            Some(Path::new("/mnt/luks")),
            &args,
            root,
            &orig_xdg,
            false,
            true,
        )
        .unwrap();
        assert_eq!(spec_mac.program, PathBuf::from("/usr/bin/open"));
        assert_eq!(spec_mac.args[0], OsStr::new("-n"));
        assert_eq!(spec_mac.args[1], OsStr::new("/Volumes/LUKS/Ripley Terminal.app"));
        assert_eq!(spec_mac.args[2], OsStr::new("--args"));
    }
}
