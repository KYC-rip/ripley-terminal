// ---------------------------------------------------------------------------
// Android System WebView capability probe + graceful "too old" fallback.
//
// This block is deliberately written in ES5-only syntax (var / function / no
// arrow functions / no template literals / no optional catch) so that it still
// parses and runs on a WebView far older than the ROS bundle, and renders a
// readable message instead of leaving an unmounted black/skeleton React root.
//
// Why this exists: the ROS desktop bundle is a modern ES module that uses
// dynamic import(), import.meta, optional catch binding and BigInt (plus
// lookbehind/named-group regex and dotAll). esbuild cannot down-level BigInt or
// the regex/import syntax, so transpiling alone cannot make the bundle run on
// an un-patched AOSP WebView (Chromium 58 = Android 8.0, 61 = Android 8.1).
// Rather than ship a semantics-breaking core-js BigInt shim (it would change
// crypto behaviour), we define an explicit minimum WebView floor and degrade
// to this screen. Real devices auto-update Android System WebView via Play.
//
// Floor: Chromium/WebView 73+ (BigInt=67, Object.fromEntries=73; the syntax
// features — dynamic import=63, import.meta=64, optional catch=66 — all
// predate BigInt). Anything older shows the update prompt.
// ---------------------------------------------------------------------------
(function () {
  var MARK = 'ros-wv-unsupported';

  function detectMissing() {
    var missing = [];
    // BigInt is required by the crypto path and has no semantics-safe shim.
    if (typeof BigInt !== 'function') missing.push('BigInt');
    // Used directly (no polyfill) by the app before/when it mounts.
    if (typeof Object.fromEntries !== 'function') missing.push('Object.fromEntries');
    // Syntax features cannot be feature-tested without eval. CSP disallows
    // 'unsafe-eval' in the launcher, so when eval is unavailable we infer the
    // syntax set from BigInt: optional catch (Chrome 66), dynamic import (63)
    // and import.meta (64) all shipped before BigInt (67), so BigInt's absence
    // implies all three are absent. When eval is permitted (desktop/dev), probe
    // the syntax directly for a precise diagnosis.
    var canEval = false;
    try { canEval = typeof new Function('') === 'function'; } catch (e) { canEval = false; }
    if (canEval) {
      try { new Function('try {} catch {}'); } catch (e2) { missing.push('optional-catch'); }
      try { new Function('return import("__ros__")'); } catch (e3) { missing.push('dynamic-import'); }
      // import.meta is only legal inside a module, so it cannot be eval-probed
      // from a classic script; covered by the BigInt correlation below.
    }
    if (!canEval && typeof BigInt !== 'function') {
      if (missing.indexOf('optional-catch') === -1) missing.push('optional-catch');
      if (missing.indexOf('dynamic-import') === -1) missing.push('dynamic-import');
      if (missing.indexOf('import.meta') === -1) missing.push('import.meta');
    }
    return missing;
  }

  function esc(s) {
    return String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
  }

  function render(missing) {
    if (document.getElementById(MARK)) return true;
    var body = document.body;
    if (!body) return false;
    try {
      var skel = document.getElementById('ros-boot-skel');
      if (skel && skel.parentNode) skel.parentNode.removeChild(skel);
    } catch (e0) { /* ignore */ }
    try {
      var root = document.getElementById('root');
      if (root) root.setAttribute('aria-hidden', 'true');
    } catch (e1) { /* ignore */ }
    var detail = (missing && missing.length)
      ? '<p style="font-family:ui-monospace,monospace;font-size:10px;line-height:1.6;letter-spacing:.06em;color:#6e6e7a;margin:18px 0 0">Missing: ' + esc(missing.join(' \u00b7 ')) + '</p>'
      : '';
    var box = document.createElement('div');
    box.id = MARK;
    box.setAttribute('role', 'alert');
    box.setAttribute('style', 'position:fixed;inset:0;z-index:2147483647;display:flex;align-items:center;justify-content:center;background:#08080b;color:#f4f4f6;font-family:system-ui,-apple-system,"Segoe UI",Roboto,sans-serif;padding:24px;box-sizing:border-box;text-align:center');
    box.innerHTML = '<div style="max-width:420px">'
      + '<div style="width:56px;height:56px;margin:0 auto 16px;border-radius:50%;border:2px solid #ff6600;color:#ff6600;font-size:30px;font-weight:700;line-height:52px">!</div>'
      + '<h1 style="font-size:20px;line-height:1.3;margin:0 0 10px;font-weight:700">Android System WebView is too old</h1>'
      + '<p style="font-size:14px;line-height:1.55;color:#ababb6;margin:0">RipleyOS needs a newer Android System WebView. Please update <b style="color:#f4f4f6">Android System WebView</b> (or <b style="color:#f4f4f6">Google Chrome</b>) from the Play Store, then reopen RipleyOS.</p>'
      + detail
      + '</div>';
    body.appendChild(box);
    return true;
  }

  try {
    var missing = detectMissing();
    if (missing.length) {
      // Render as soon as <body> exists (this script runs during <head> parsing).
      var tries = 0;
      var iv = setInterval(function () {
        if (render(missing) || ++tries > 240) clearInterval(iv);
      }, 25);
      document.addEventListener('DOMContentLoaded', function () { render(missing); });
    } else {
      // Modern WebView: safety net only. If the bundle still fails to parse or
      // mount for any other reason, show the same readable screen rather than an
      // endless blank/skeleton root. 30s is generous for the local bundle.
      setTimeout(function () {
        try {
          var root = document.getElementById('root');
          if (root && root.childElementCount === 0 && !document.getElementById(MARK)) {
            render(['bundle did not mount']);
          }
        } catch (e2) { /* ignore */ }
      }, 30000);
    }
  } catch (e) { /* never break the shell boot because of the probe */ }
})();

// Lightweight Android WebView compatibility shim for RipleyOS:
// 1. Routes navigator.clipboard.{readText,writeText} to Android ClipboardManager
//    (with EXTRA_IS_SENSITIVE on API 24+).
// 2. Routes <a download href="blob:..."> exports to Android Storage Access Framework
//    (ACTION_CREATE_DOCUMENT) before the page revokes the object URL.
// Everything else (wallet, Tor, fetch, browser, SOLO shortcuts, secure screen, KV,
// wallpapers, OTA) runs directly over standard window.__TAURI__.core.invoke in native.ts.
//
// Mark the document as hosted by the Android launcher shell. index.html keys its neutral
// boot skeleton off this class so the mobile placeholder never flashes in a browser/PWA tab.
// Runs during <head> parsing (this file is injected before </head>), i.e. before <body> paints.
try { document.documentElement.classList.add('ros-android-shell'); } catch (e) { /* best effort */ }

if (window === window.top && window.__TAURI__ && window.__TAURI__.core) {
  const invoke = window.__TAURI__.core.invoke;

  const clipboardRead = () => invoke('android_clipboard_read').then(r => (r && r.text) || '');
  const clipboardWrite = text => invoke('android_clipboard_write', { text: String(text) }).then(() => {});
  try {
    if (!navigator.clipboard) Object.defineProperty(navigator, 'clipboard', { value: {} });
    Object.defineProperty(navigator.clipboard, 'readText', { value: clipboardRead, configurable: true });
    Object.defineProperty(navigator.clipboard, 'writeText', { value: clipboardWrite, configurable: true });
  } catch (e) { /* WebView clipboard shim best effort */ }

  const originalFetch = window.fetch.bind(window);
  const downloadBlobs = new Map();
  const createBlobURL = URL.createObjectURL.bind(URL);
  const revokeBlobURL = URL.revokeObjectURL.bind(URL);
  URL.createObjectURL = b => {
    const u = createBlobURL(b);
    if (b instanceof Blob) downloadBlobs.set(u, b);
    return u;
  };
  URL.revokeObjectURL = u => {
    downloadBlobs.delete(String(u));
    revokeBlobURL(u);
  };

  const saveAnchor = async a => {
    if (!a.download || !a.href.startsWith('blob:')) return false;
    const captured = downloadBlobs.get(a.href);
    const b = captured || await (await originalFetch(a.href)).blob();
    if (b.size > 16 * 1024 * 1024) throw new Error('Export exceeds 16 MiB');
    const bytes = new Uint8Array(await b.arrayBuffer());
    let s = '';
    for (let i = 0; i < bytes.length; i += 8192) s += String.fromCharCode(...bytes.subarray(i, i + 8192));
    await invoke('android_save_export', { name: a.download, mime: b.type || 'application/octet-stream', base64: btoa(s) });
    return true;
  };
  const origClick = HTMLAnchorElement.prototype.click;
  HTMLAnchorElement.prototype.click = function () {
    if (this.download && this.href.startsWith('blob:')) {
      saveAnchor(this).catch(e => console.warn('[android] export failed', e));
    } else {
      origClick.call(this);
    }
  };
  document.addEventListener('click', e => {
    const a = e.target && e.target.closest ? e.target.closest('a[download]') : null;
    if (a && a.href && a.href.startsWith('blob:')) {
      e.preventDefault();
      saveAnchor(a).catch(x => console.warn('[android] export failed', x));
    }
  }, true);
}
