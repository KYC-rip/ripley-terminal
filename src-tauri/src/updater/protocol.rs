//! The `ros://` custom protocol: the sole content source for the RipleyOS window.
//!
//! A verified bundle is decompressed once into an in-memory `path -> bytes` map (nothing
//! is extracted to disk — see [`super::ota::extract_tar_zst`]); this handler serves
//! `ros://local/<path>` straight from that map. Because the map is the only source, a
//! path the map doesn't contain simply 404s — there is no filesystem to traverse into.
//!
//! The resolution logic ([`RosBundle::resolve`]) is pure and unit-tested; `lib.rs` wraps
//! it in `register_uri_scheme_protocol` and turns [`RosResponse`] into an HTTP response.

use std::collections::HashMap;

/// CSP attached to every HTML response the ros:// handler serves. `'self'` resolves to the
/// `ros://local` document origin, so the bundle's own assets load while the untrusted bundle
/// is sandboxed on the high-value vectors: no remote/inline/eval scripts, no plugins, no
/// `<base>` tampering, no framing, and no form submission off-origin (`form-action` is NOT
/// covered by `default-src` — without it an injected `<form action=https://evil>` styled
/// like the unlock dialog exfiltrates a typed seed/password on Enter, no script needed). `connect-src` allows the same https/wss surface as the
/// classic renderer (ROS mostly routes network through the audited IPC bridge, but some
/// features fetch directly); tightening this to IPC-only is a follow-up once ROS's direct
/// network needs are confirmed.
pub const ROS_CSP: &str = "default-src 'self'; \
script-src 'self' 'wasm-unsafe-eval'; \
worker-src 'self'; \
style-src 'self' 'unsafe-inline'; \
img-src 'self' data: blob: https:; \
font-src 'self' data:; \
connect-src 'self' ipc: http://ipc.localhost https: wss:; \
media-src 'self' data: blob:; \
frame-src 'self' https:; \
object-src 'none'; \
base-uri 'none'; \
form-action 'self'; \
frame-ancestors 'none'";

/// CSP for bundled MV3 WebExtension UI pages (`ros://local/extensions/...`), allowing
/// same-origin framing inside RipleyOS's Browser popup, sidepanel, and extension tabs
/// while still denying any external framing.
pub const ROS_EXT_CSP: &str = "default-src 'self'; \
script-src 'self' 'wasm-unsafe-eval'; \
worker-src 'self' blob:; \
style-src 'self' 'unsafe-inline'; \
img-src 'self' data: blob: https:; \
font-src 'self' data:; \
connect-src 'self' data: blob: ipc: http://ipc.localhost https: wss:; \
media-src 'self' data: blob:; \
frame-src 'self' https:; \
object-src 'none'; \
base-uri 'none'; \
form-action 'self'; \
frame-ancestors 'self'";

/// Select `ROS_EXT_CSP` strictly for `/extensions/...` bundle paths and `ROS_CSP` everywhere else.
pub fn csp_for_uri(uri: &str) -> &'static str {
    let clean = uri.split(['?', '#']).next().unwrap_or("");
    let path = clean
        .strip_prefix("ros://localhost/")
        .or_else(|| clean.strip_prefix("ros://local/"))
        .or_else(|| clean.strip_prefix("http://ros.localhost/"))
        .or_else(|| clean.strip_prefix("https://ros.localhost/"))
        .unwrap_or(clean);
    if path.starts_with("/extensions/") || path.starts_with("extensions/") {
        ROS_EXT_CSP
    } else {
        ROS_CSP
    }
}

/// An in-memory, verified ROS UI bundle. Built once at launch, then read-only.
/// Bodies are `Bytes` so a per-request clone is a refcount bump, not a copy of the
/// (multi-MB) first-screen JS/CSS.
pub struct RosBundle {
    files: HashMap<String, bytes::Bytes>,
}

/// A resolved response: HTTP status, MIME type, and the body bytes to serve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: bytes::Bytes,
}

impl RosBundle {
    /// Decompress + verify-shape a `.tar.zst` archive into memory. Fails if the archive
    /// is malformed, contains an unsafe path, or lacks `index.html` at its root (the SPA
    /// entry point the handler falls back to).
    pub fn from_archive(archive: &[u8]) -> Result<Self, String> {
        let files = super::ota::extract_tar_zst(archive)?;
        if !files.contains_key("index.html") {
            return Err("archive has no index.html at root".into());
        }
        Ok(Self { files })
    }

    #[cfg(test)]
    pub fn from_map(files: HashMap<String, Vec<u8>>) -> Self {
        Self {
            files: files
                .into_iter()
                .map(|(k, v)| (k, bytes::Bytes::from(v)))
                .collect(),
        }
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Resolve a `ros://local/<path>` request against the in-memory map.
    ///
    /// - `/` or empty → `index.html`.
    /// - an exact file hit → that file, typed by extension.
    /// - a miss with NO file extension → `index.html` (SPA client-side routing).
    /// - a miss WITH an extension (e.g. a real missing asset) → 404 (never index.html,
    ///   so a stray `<script src>` to a bad path fails loudly instead of executing HTML).
    pub fn resolve(&self, uri: &str) -> RosResponse {
        let path = path_from_uri(uri);
        let key = if path.is_empty() { "index.html" } else { &path };

        if let Some(body) = self.files.get(key) {
            return RosResponse {
                status: 200,
                content_type: mime_for(key),
                body: body.clone(),
            };
        }

        // SPA fallback only for extensionless routes ("/wallet/receive").
        if !has_extension(key) {
            if let Some(body) = self.files.get("index.html") {
                return RosResponse {
                    status: 200,
                    content_type: "text/html",
                    body: body.clone(),
                };
            }
        }

        RosResponse {
            status: 404,
            content_type: "text/plain",
            body: bytes::Bytes::from_static(b"not found"),
        }
    }
}

/// Extract the relative asset path from a `ros://local/...` URI: drop the scheme+host,
/// strip a query/fragment and a leading slash. Returns "" for the bare origin. Uses the
/// same normalization as the archive keys so a `..` or absolute path can never match.
fn path_from_uri(uri: &str) -> String {
    // After the scheme, skip the authority (host) up to the first '/'.
    let after_scheme = uri.splitn(2, "://").nth(1).unwrap_or(uri);
    let path_and_rest = match after_scheme.find('/') {
        Some(i) => &after_scheme[i + 1..],
        None => "", // "ros://local" with no path
    };
    // Drop query/fragment.
    let path = path_and_rest.split(['?', '#']).next().unwrap_or("");
    // Percent-decode is not needed for our own build's ASCII asset names; normalize the
    // same way archive keys were normalized (rejects traversal → empty ⇒ index fallback).
    super::ota::normalize_entry_path(path).unwrap_or_default()
}

fn has_extension(path: &str) -> bool {
    match path.rsplit('/').next() {
        Some(last) => last.contains('.'),
        None => false,
    }
}

/// MIME type by file extension — the set a Vite `dist/` actually emits, plus fonts/wasm.
fn mime_for(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html",
        "js" | "mjs" => "text/javascript",
        "css" => "text/css",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "txt" => "text/plain",
        "webmanifest" => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle() -> RosBundle {
        let mut m = HashMap::new();
        m.insert("index.html".into(), b"<!doctype html><h1>ros</h1>".to_vec());
        m.insert("assets/app-abc.js".into(), b"console.log(1)".to_vec());
        m.insert("assets/app-abc.css".into(), b"body{}".to_vec());
        m.insert("logo.svg".into(), b"<svg/>".to_vec());
        RosBundle::from_map(m)
    }

    #[test]
    fn serves_index_for_root() {
        let b = bundle();
        for uri in ["ros://local/", "ros://local", "ros://local/index.html"] {
            let r = b.resolve(uri);
            assert_eq!(r.status, 200, "{uri}");
            assert_eq!(r.content_type, "text/html", "{uri}");
            assert!(r.body.starts_with(b"<!doctype"), "{uri}");
        }
    }

    #[test]
    fn serves_assets_with_correct_mime() {
        let b = bundle();
        let js = b.resolve("ros://local/assets/app-abc.js");
        assert_eq!((js.status, js.content_type), (200, "text/javascript"));
        let css = b.resolve("ros://local/assets/app-abc.css");
        assert_eq!((css.status, css.content_type), (200, "text/css"));
        let svg = b.resolve("ros://local/logo.svg");
        assert_eq!((svg.status, svg.content_type), (200, "image/svg+xml"));
    }

    #[test]
    fn spa_fallback_for_extensionless_route() {
        let b = bundle();
        let r = b.resolve("ros://local/wallet/receive");
        assert_eq!(r.status, 200);
        assert_eq!(r.content_type, "text/html");
        assert!(r.body.starts_with(b"<!doctype"));
    }

    #[test]
    fn missing_asset_with_extension_is_404_not_index() {
        let b = bundle();
        let r = b.resolve("ros://local/assets/missing-xyz.js");
        assert_eq!(r.status, 404);
        // Crucially NOT the HTML index — a bad script src must fail, not run markup.
        assert_ne!(r.content_type, "text/html");
    }

    #[test]
    fn query_and_fragment_are_ignored() {
        let b = bundle();
        let r = b.resolve("ros://local/assets/app-abc.js?v=2#x");
        assert_eq!(r.status, 200);
        assert_eq!(r.content_type, "text/javascript");
    }

    #[test]
    fn traversal_attempt_cannot_escape() {
        let b = bundle();
        // normalize_entry_path collapses "../" to a reject → empty path → index fallback,
        // never a file outside the map.
        let r = b.resolve("ros://local/../../etc/passwd");
        assert_eq!(r.content_type, "text/html"); // fell back to index, served nothing outside
        assert_eq!(r.status, 200);
    }

    #[test]
    fn from_archive_requires_index_html() {
        // A tar.zst with no index.html is refused.
        let mut tar_buf = Vec::new();
        {
            let mut bld = tar::Builder::new(&mut tar_buf);
            let body = &b"x"[..];
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_cksum();
            bld.append_data(&mut h, "assets/only.js", body).unwrap();
            bld.finish().unwrap();
        }
        let zst = zstd::stream::encode_all(&tar_buf[..], 3).unwrap();
        assert!(RosBundle::from_archive(&zst).is_err());
    }

    #[test]
    fn csp_blocks_form_exfil_base_tampering_plugins_and_framing() {
        // Security audit round 2 (surface 9). Both native policies — the ros:// handler's
        // header (untrusted OTA bundle) and tauri.conf.json's csp (classic renderer) —
        // must carry the four directives default-src does NOT cover. Parity between the
        // two is asserted so a fix to one cannot silently leave the other open.
        let conf: serde_json::Value = serde_json::from_str(include_str!("../../tauri.conf.json"))
            .expect("tauri.conf.json parses");
        let classic = conf["app"]["security"]["csp"].as_str().expect("app.security.csp is a string");
        for (name, csp) in [("ROS_CSP", ROS_CSP), ("tauri.conf.json csp", classic)] {
            let directives: std::collections::HashMap<&str, &str> = csp
                .split(';')
                .filter_map(|d| {
                    let d = d.trim();
                    let (k, v) = d.split_once(' ').unwrap_or((d, ""));
                    if k.is_empty() { None } else { Some((k, v.trim())) }
                })
                .collect();
            assert_eq!(directives.get("form-action"), Some(&"'self'"), "{name}: form-action");
            assert_eq!(directives.get("base-uri"), Some(&"'none'"), "{name}: base-uri");
            assert_eq!(directives.get("object-src"), Some(&"'none'"), "{name}: object-src");
            assert_eq!(directives.get("frame-ancestors"), Some(&"'none'"), "{name}: frame-ancestors");
            let script = directives.get("script-src").copied().unwrap_or("");
            assert!(!script.contains("'unsafe-inline'") && !script.contains("'unsafe-eval'"), "{name}: script-src");
        }
    }

    #[test]
    fn csp_allows_pinned_local_ai_runtime_without_remote_scripts() {
        // RipleyOS Local AI compiles a same-origin WebLLM worker + WebAssembly
        // module. Keep those narrow capabilities available to the signed ros://
        // bundle while remote and inline scripts remain forbidden.
        assert!(ROS_CSP.contains("script-src 'self' 'wasm-unsafe-eval'"));
        assert!(ROS_CSP.contains("worker-src 'self'"));
        assert!(!ROS_CSP.contains("script-src 'self' 'unsafe-inline'"));
        assert!(!ROS_CSP.contains("script-src https:"));
    }

    #[test]
    fn csp_for_uri_allows_same_origin_framing_only_under_extensions() {
        assert_eq!(csp_for_uri("ros://local/index.html"), ROS_CSP);
        assert_eq!(csp_for_uri("ros://local/browser.html"), ROS_CSP);
        assert_eq!(csp_for_uri("ros://local/extensions/xmradar/popup.html"), ROS_EXT_CSP);
        assert_eq!(csp_for_uri("ros://localhost/extensions/xmradar/sidepanel.html?tab=1"), ROS_EXT_CSP);
        assert!(ROS_EXT_CSP.contains("frame-ancestors 'self'"));
    }
}
