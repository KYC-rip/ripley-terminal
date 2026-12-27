/**
 * Async native confirmation dialog via `@tauri-apps/plugin-dialog`.
 *
 * Synchronous `window.confirm()` is unreliable inside Tauri WebViews and can
 * fall through without blocking, letting destructive actions proceed unconfirmed.
 * Falls back to `window.confirm()` only when running outside Tauri (plain browser
 * dev or unit tests).
 */
export async function confirmDialog(
  message: string,
  options?: { title?: string; kind?: 'info' | 'warning' | 'error' }
): Promise<boolean> {
  try {
    const isTauri =
      typeof window !== 'undefined' &&
      ('__TAURI_INTERNALS__' in window || '__TAURI__' in window);
    if (isTauri) {
      const { ask } = await import('@tauri-apps/plugin-dialog');
      return await ask(message, {
        title: options?.title ?? 'CONFIRM',
        kind: options?.kind ?? 'warning',
      });
    }
  } catch (err) {
    console.warn('[confirmDialog] Tauri dialog unavailable, falling back:', err);
  }
  return typeof window !== 'undefined' && typeof window.confirm === 'function'
    ? window.confirm(message)
    : false;
}
