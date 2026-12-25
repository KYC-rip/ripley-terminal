# Portable Mode (`ripley-terminal`)

Portable Mode lets you carry Ripley Terminal on an external encrypted drive (e.g., a LUKS2/ext4 SSD or USB stick) across multiple Linux PCs, Steam Deck, macOS, and Windows machines with all application state kept in a single self-contained directory next to the binary/AppImage.

## Activation & Precedence

Resolved once at process startup (first match wins):

1. CLI flag `--data-dir <path>` or `--data-dir=<path>`
2. CLI flag `--portable` → `<portable_anchor>/ripley-data`
3. Environment variable `RIPLEY_DATA_DIR=<path>`
4. Environment variable `RIPLEY_PORTABLE=1|true|yes` (case-insensitive) → `<portable_anchor>/ripley-data`
5. Auto-detect marker next to the executable / AppImage / `.app` bundle:
   - Create an empty file or directory named `portable`, or a directory named `ripley-data`, next to the binary/AppImage/`.app`.
   - **Linux AppImage:** anchored next to `$APPIMAGE`.
   - **macOS `.app`:** anchored next to `<Name>.app` (auto-detect is disabled inside `/Applications`, `/System`, and `/AppTranslocation/`).
   - **Other Linux / Windows:** anchored next to the executable.
6. Otherwise, standard mode runs unchanged.

## Directory Layout

All portable state lives strictly inside `<portable_root>` (`0700` on Unix):

- `<portable_root>/.lock` — exclusive per-directory instance lock
- `<portable_root>/data/` — wallets (`wallets/`), `device.key`, `config.json`, `identities.json`, `ros-kv/`, `ota/`, `wallpapers/`, `local-ai/`, `vpn/profiles.v1`, `arti-state/`, `ringct_dist_*.cache`, `vigil.json`, `transfer_grants.json`
- `<portable_root>/cache/` — `arti-cache/`
- `<portable_root>/logs/` — application logs
- `<portable_root>/webview/` — per-surface isolated WebView storage (`main`, `browser-win`, `browser-embed`, `xapp`, `vpn`)
- `<portable_root>/xdg/` *(Linux)* — `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME`

## Security Guarantees & Threat-Model Boundary

- **Fail-closed startup:** if Portable Mode is requested or detected and `<portable_root>` is read-only, contains symlinks/reparse points, overlaps a host application directory, or is already locked by another instance, Ripley Terminal exits immediately with an error rather than silently falling back to host `$HOME`.
- **Zero host OS keychain writes:** Watch Sync is disabled in Portable Mode (`watchSync` is forced `false`). Stored VPN profiles (`vpn/profiles.v1`) are encrypted using a dedicated HKDF-SHA256 subkey derived from `<portable_root>/data/device.key` without touching the host OS keychain.
- **Filesystem requirements:** store `<portable_root>` on a POSIX-permissioned, full-disk-encrypted volume (e.g., **LUKS2/ext4**, **FileVault/APFS**, or **BitLocker/NTFS**) rather than unencrypted FAT32/exFAT. Embedded Arti Tor enforces strict `fs-mistrust` permission checks and refuses insecure filesystems.
- **Threat-model boundary:** Portable containment prevents writes to host `$HOME` / OS keychain and defends against host-planted symlinks, reparse points, hardlinks, and FIFOs. Within WebKitGTK's `WebKitCache/` directories, self-contained internal cache deduplication hardlinks (`Blobs/` ↔ `Resource/*-blob`) are permitted only when every link to the inode is accounted for inside that same `WebKitCache/` tree (`seen_count == st_nlink`); any external hardlink still fails closed. It does not defend against an attacker who already has write access to the unlocked removable drive itself.

## Documented Platform-Specific Exceptions

1. **macOS main `WKWebView`:** macOS `WKWebView` does not support custom `data_directory` paths on the primary window. Main-window WebView caches and Classic UI `localStorage` preferences remain in the macOS app container, while **all** auxiliary windows (`vpn-control`, `xapp`, `browser-win`, `browser-embed`) use ephemeral non-persistent (`.incognito(true)`) stores and **all** Rust-managed state (wallets, caches, `ros-kv`, `config.json`, Tor, Local AI models, VPN profiles, wallpapers, OTA bundles) lives 100% inside `<portable_root>`.
2. **Windows WebView2 registry policies:** Ripley Terminal clears `WEBVIEW2_USER_DATA_FOLDER` at startup and sets explicit portable `.data_directory(...)` paths on all 5 WebView surfaces. Per the Microsoft WebView2 specification, if the host machine configures an `HKLM` or `HKCU` WebView2 `UserDataFolder` policy in the Windows Registry, that host policy takes precedence.
3. **Host VPN system daemons:** Host-wide privileged VPN brokers/daemons (macOS `/var/run`, Linux `/var/lib`) remain host system services; only the encrypted profile store (`data/vpn/profiles.v1`) is portable.
