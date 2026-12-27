import { useState, useEffect } from 'react';
import { Settings, Server, Zap, EyeOff, Check, RefreshCw, History, ShieldAlert, Edit2, Download, FolderOpen, ExternalLink, Loader2, Image as ImageIcon, Trash2, X } from 'lucide-react';
import { Card } from './Card';
import { useVault } from '../hooks/useVault';
import { moneroRestoreHeightFromDate } from '../restoreHeight';
import { confirmDialog } from '../utils/confirmDialog';


/** mnr verified uplink helpers (optional clearnet preset — never the default). */
const MNR_RPC_PREFIX = 'https://rpc.mnr.network/v1/';

function normalizeMnrTokenInput(raw: string): string {
  let s = (raw || '').trim();
  s = s.replace(/\/json_rpc\/?$/i, '');
  s = s.replace(/^https?:\/\/rpc\.mnr\.network\/v1\//i, '');
  s = s.split(/[/?#]/)[0].trim();
  return s;
}

function mnrUrlFromToken(token: string): string {
  return `${MNR_RPC_PREFIX}${token}`;
}

function parseMnrTokenFromAddress(addr: string): string | null {
  const s = (addr || '').trim().replace(/\/json_rpc\/?$/i, '');
  const m = /^https?:\/\/rpc\.mnr\.network\/v1\/([^/\s?#]+)/i.exec(s);
  return m ? m[1] : null;
}

export function SettingsView() {
  const { rescan, currentHeight, totalHeight, purgeIdentity, activeId, renameIdentity, identities } = useVault();

  // 🟢 Unified configuration state
  const [config, setConfig] = useState<any>(null);

  // Local UI state (for interaction before saving)
  const [localSettings, setLocalSettings] = useState({
    routingMode: 'tor',
    network: 'mainnet',
    customNodeAddress: '',
    show_scanlines: true,
    auto_lock_minutes: 10,
    identityName: '',
    useSystemProxy: false,
    systemProxyAddress: '',
    skin_background: '',
    skin_opacity: 0.2,
    skin_style: 'cover',
    shortcuts: {} as Record<string, string>,
    hide_zero_balances: false,
    include_prereleases: false,
    sync_all_wallets: false,
    fast_sync: false
  });

  const [mnrToken, setMnrToken] = useState('');
  const [mnrActive, setMnrActive] = useState(false);
  const [saveStatus, setSaveStatus] = useState<'idle' | 'saving' | 'saved'>('idle');
  const [statusMessage, setStatusMessage] = useState<{ type: 'error' | 'success'; text: string } | null>(null);
  const [targetHeight, setTargetHeight] = useState<string>('');
  const [restoreDate, setRestoreDate] = useState<string>('');
  const [isRescanning, setIsRescanning] = useState(false);

  // Date → a safe restore height: back from the live tip (or the mainnet anchor when no
  // node has answered), one week early. The old 720/day-from-genesis count ignored the
  // chain's one-minute-block era and landed ~500k blocks too low (safe, but slow).
  const handleDateChange = (dateStr: string) => {
    setRestoreDate(dateStr);
    // No date, or no estimate → clear, so a height from an earlier date is never rescanned by mistake.
    const h = dateStr ? moneroRestoreHeightFromDate(dateStr, totalHeight || null, Date.now(), config?.network) : null;
    setTargetHeight(h != null ? h.toString() : '');
  };

  // 📦 App Info & Updates state
  const [appInfo, setAppInfo] = useState<{ version: string; appDataPath: string; walletsPath: string; platform: string } | null>(null);
  const [isCheckingUpdate, setIsCheckingUpdate] = useState(false);
  const [updateResult, setUpdateResult] = useState<{
    checked: boolean;
    hasUpdate?: boolean;
    latestVersion?: string;
    releaseUrl?: string;
    body?: string;
    error?: string;
  }>({ checked: false });
  const [showChangelog, setShowChangelog] = useState(false);

  const currentIdentity = identities.find(i => i.id === activeId);

  // 1. Initialization: Load full configuration
  useEffect(() => {
    const loadInitialConfig = async () => {
      const fullConfig = await window.api.getConfig();
      setConfig(fullConfig);
      const addr = fullConfig.customNodeAddress || '';
      setLocalSettings({
        routingMode: fullConfig.routingMode || 'tor',
        network: fullConfig.network || 'mainnet',
        customNodeAddress: addr,
        show_scanlines: fullConfig.show_scanlines !== false,
        auto_lock_minutes: fullConfig.auto_lock_minutes || 10,
        identityName: currentIdentity?.name || '',
        useSystemProxy: fullConfig.useSystemProxy || false,
        systemProxyAddress: fullConfig.systemProxyAddress || '',
        skin_background: fullConfig.skin_background || '',
        skin_opacity: fullConfig.skin_opacity !== undefined ? fullConfig.skin_opacity : 0.2,
        skin_style: fullConfig.skin_style || 'cover',
        shortcuts: fullConfig.shortcuts || {},
        hide_zero_balances: fullConfig.hide_zero_balances || false,
        include_prereleases: fullConfig.include_prereleases || false,
        sync_all_wallets: fullConfig.sync_all_wallets || false,
        fast_sync: fullConfig.fast_sync || false
      });
      const mnrTok = parseMnrTokenFromAddress(addr);
      if (mnrTok) { setMnrToken(mnrTok); setMnrActive(true); }
      else { setMnrActive(false); }

      const info = await window.api.getAppInfo();
      setAppInfo(info as any);
    };
    loadInitialConfig();
  }, [currentIdentity]);

  // --- Update Checker ---
  const handleCheckUpdate = async () => {
    setIsCheckingUpdate(true);
    setUpdateResult({ checked: false });
    setShowChangelog(false);
    try {
      const res = await window.api.checkForUpdates(localSettings?.include_prereleases);
      if (res.success) {
        setUpdateResult({
          checked: true,
          hasUpdate: res.hasUpdate,
          latestVersion: res.latestVersion,
          releaseUrl: res.releaseUrl,
          body: res.body
        });
      } else {
        setUpdateResult({ checked: true, error: res.error });
      }
    } catch (e: any) {
      setUpdateResult({ checked: true, error: e.message });
    } finally {
      setIsCheckingUpdate(false);
    }
  };

  const handleReveal = async (path: string) => {
    const res = await window.api.openPath(path);
    if (!res.success) setStatusMessage({ type: 'error', text: `Failed to open path: ${res.error}` });
  };

  // 2. Save: One-time submission to backend
  const handleSave = async () => {
    setSaveStatus('saving');

    try {
      // 1. Handle identity renaming (logical change, no effect on engine)
      if (localSettings.identityName && localSettings.identityName !== currentIdentity?.name) {
        await renameIdentity(activeId, localSettings.identityName);
      }

      // 2. Check if a "physical change" was triggered
      const needsPhysicalReload =
        localSettings.routingMode !== config.routingMode ||
        localSettings.network !== config.network ||
        localSettings.customNodeAddress !== config.customNodeAddress ||
        localSettings.useSystemProxy !== config.useSystemProxy ||
        localSettings.systemProxyAddress !== config.systemProxyAddress ||
        localSettings.sync_all_wallets !== config.sync_all_wallets ||
        localSettings.fast_sync !== config.fast_sync;

      const newConfig = {
        ...config,
        routingMode: localSettings.routingMode,
        network: localSettings.network,
        customNodeAddress: localSettings.customNodeAddress,
        useSystemProxy: localSettings.useSystemProxy,
        systemProxyAddress: localSettings.systemProxyAddress,
        show_scanlines: localSettings.show_scanlines,
        auto_lock_minutes: localSettings.auto_lock_minutes,
        skin_background: localSettings.skin_background,
        skin_opacity: localSettings.skin_opacity,
        skin_style: localSettings.skin_style,
        shortcuts: localSettings.shortcuts,
        hide_zero_balances: localSettings.hide_zero_balances,
        include_prereleases: localSettings.include_prereleases,
        sync_all_wallets: localSettings.sync_all_wallets,
        fast_sync: localSettings.fast_sync
      };

      if (needsPhysicalReload) {
        // 🚀 Trigger physical reload: Reboot Tor / RPC processes
        console.log("⚙️ Physical parameters changed. Re-igniting Uplink...", "warning");
        const res = await window.api.saveConfigAndReload(newConfig);
        if (!res.success) throw new Error(res.error);
      } else {
        // 💾 Save config only: no interruption to current connection
        console.log("💾 UI preferences synchronized.", "success");
        // note: if backend lacks saveConfigOnly, reloadEngine can skip reboot based on logic checks
        await window.api.saveConfigOnly?.(newConfig) || await window.api.saveConfigAndReload(newConfig);
      }

      setSaveStatus('saved');
      setTimeout(() => setSaveStatus('idle'), 2000);

      // Update local benchmark to prevent miscalculation next time
      setConfig(newConfig);

    } catch (e: any) {
      setStatusMessage({ type: 'error', text: `SAVE_FAILED: ${e.message}` });
      setSaveStatus('idle');
    }
  };

  const [rescanStatus, setRescanStatus] = useState<'idle' | 'scanning' | 'started' | 'error'>('idle');
  const handleRescan = async () => {
    const h = parseInt(targetHeight);
    if (isNaN(h)) return;

    setIsRescanning(true);
    setRescanStatus('scanning');
    try {
      await rescan(h);
      setRescanStatus('started');
      // Reset after 3 seconds
      setTimeout(() => setRescanStatus('idle'), 3000);
    } catch (e: any) {
      console.error(`RESCAN_FAILED: ${e.message}`);
      setRescanStatus('error');
      setTimeout(() => setRescanStatus('idle'), 3000);
    } finally {
      setIsRescanning(false);
    }
  };

  if (!config) return null; // Loading

  return (
    <div className="max-w-3xl mx-auto py-8 space-y-8 animate-in fade-in slide-in-from-right-4 duration-500 font-mono font-black">
      <div className="flex items-center gap-4 border-b border-xmr-border/30 pb-6">
        <Settings size={32} className="text-xmr-green" />
        <div>
          <h2 className="text-3xl font-black italic uppercase tracking-tighter text-xmr-green">Ripley_Config</h2>
          <p className="text-xs text-xmr-dim uppercase tracking-widest">Adjust tactical parameters and cryptographic routing.</p>
        </div>
      </div>

      {statusMessage && (
        <div
          role={statusMessage.type === 'error' ? 'alert' : 'status'}
          aria-live="polite"
          className={`flex items-center justify-between gap-3 px-4 py-3 border text-xs font-black uppercase tracking-wider ${
            statusMessage.type === 'error'
              ? 'border-xmr-error/50 bg-xmr-error/10 text-xmr-error'
              : 'border-xmr-green/50 bg-xmr-green/10 text-xmr-green'
          }`}
        >
          <span>{statusMessage.text}</span>
          <button
            type="button"
            aria-label="Dismiss notification"
            onClick={() => setStatusMessage(null)}
            className="p-1 opacity-70 hover:opacity-100 cursor-pointer shrink-0"
          >
            <X size={14} />
          </button>
        </div>
      )}

      <div className="grid grid-cols-1 gap-6 font-black">
        {/* 🆔 Identity Section */}
        <section className="space-y-4">
          <h3 className="text-xs font-black text-xmr-green flex items-center gap-2 uppercase"><Edit2 size={14} /> Identity_Management</h3>
          <Card className="p-6 bg-xmr-surface border-xmr-border/40">
            <div className="space-y-2">
              <label className="text-[11px] font-black text-xmr-dim uppercase">Active_Identity_Label</label>
              <input
                type="text"
                value={localSettings.identityName}
                onChange={(e) => setLocalSettings({ ...localSettings, identityName: e.target.value })}
                className="w-full bg-xmr-base border border-xmr-border p-3 text-xs text-xmr-green focus:border-xmr-green outline-none font-black"
              />
            </div>
          </Card>
        </section>

        {/* 📦 Version & Updates Section */}
        <section className="space-y-4">
          <h3 className="text-xs font-black text-xmr-green flex items-center gap-2 uppercase"><Download size={14} /> System_Updates</h3>
          <Card className="p-6 bg-xmr-surface border-xmr-border/40 space-y-4">
            <div className="flex items-center justify-between">
              <div className="space-y-1">
                <div className="text-xs font-black text-xmr-dim uppercase">Current_Version</div>
                <div className="text-xl text-xmr-green font-mono">v{appInfo?.version || '...'}</div>
                <p className="mt-1 text-xmr-dim/50 italic lowercase">Latest tactical builds from the frontline.</p>
              </div>
              <div className="flex flex-col items-end gap-3">
                <label className="flex items-center gap-3 text-[10px] font-black uppercase tracking-widest cursor-pointer group hover:text-xmr-accent transition-all">
                  <span>Include_Pre-releases</span>
                  <input
                    type="checkbox"
                    className="accent-xmr-accent hidden"
                    checked={localSettings.include_prereleases}
                    onChange={(e) => setLocalSettings({ ...localSettings, include_prereleases: e.target.checked })}
                  />
                  <div className={`w-10 h-5 border flex items-center px-1 transition-all ${localSettings.include_prereleases ? 'border-xmr-accent bg-xmr-accent/10' : 'border-xmr-border bg-xmr-base'}`}>
                    <div className={`w-3 h-3 transition-all ${localSettings.include_prereleases ? 'bg-xmr-accent translate-x-5' : 'bg-xmr-dim translate-x-0'}`} />
                  </div>
                </label>
                <button
                  onClick={handleCheckUpdate}
                  disabled={isCheckingUpdate}
                  className="px-6 py-2 border border-xmr-green text-xmr-green text-xs font-black uppercase tracking-widest hover:bg-xmr-green hover:text-xmr-base transition-all flex items-center gap-2 cursor-pointer disabled:opacity-50"
                >
                  {isCheckingUpdate ? <Loader2 size={12} className="animate-spin" /> : <RefreshCw size={12} />}
                  Check_For_Tactical_Updates
                </button>
              </div>
            </div>

            {updateResult.checked && (
              <div className={`mt-4 p-4 border rounded-sm text-xs ${updateResult.error ? 'border-xmr-error/50 bg-xmr-error/10 text-xmr-error' : updateResult.hasUpdate ? 'border-xmr-accent/50 bg-xmr-accent/10 text-xmr-accent' : 'border-xmr-border bg-xmr-base text-xmr-dim'}`}>
                {updateResult.error ? (
                  <div className="flex items-center gap-2"><ShieldAlert size={14} /> Update check failed: {updateResult.error}</div>
                ) : updateResult.hasUpdate ? (
                  <div className="space-y-3">
                    <div className="flex items-center justify-between">
                      <div className="flex items-center gap-2 font-black uppercase text-xs">
                        <Zap size={14} className="animate-pulse" /> Update Available: v{updateResult.latestVersion}
                      </div>
                      <button onClick={() => updateResult.releaseUrl && window.open(updateResult.releaseUrl)} className="flex items-center gap-1.5 px-3 py-1.5 bg-xmr-accent text-xmr-base hover:bg-white transition-colors cursor-pointer font-black uppercase">
                        <Download size={10} /> Download Release
                      </button>
                    </div>
                    {updateResult.body && (
                      <div className="mt-2 text-xmr-green border border-xmr-border/50 bg-xmr-base">
                        <button onClick={() => setShowChangelog(!showChangelog)} className="w-full flex items-center justify-between p-2 hover:bg-xmr-surface transition-colors cursor-pointer text-[11px] uppercase tracking-widest text-xmr-dim">
                          <span>View Changelog</span>
                          <span className="opacity-50 text-[16px] leading-none">{showChangelog ? '−' : '+'}</span>
                        </button>
                        {showChangelog && (
                          <div className="p-3 border-t border-xmr-border/50 font-mono whitespace-pre-wrap max-h-48 overflow-y-auto custom-scrollbar text-[11px]">
                            {updateResult.body}
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                ) : (
                  <div className="flex items-center gap-2 uppercase font-black"><Check size={14} className="text-xmr-green" /> System is up to date</div>
                )}
              </div>
            )}
          </Card>
        </section>

        {/* 🌐 Network Section */}
        <section className="space-y-4 font-black">
          <h3 className="text-xs font-black text-xmr-green flex items-center gap-2 uppercase"><Server size={14} /> Uplink_Protocols</h3>
          <Card className="p-6 bg-xmr-surface border-xmr-border/40 space-y-6">

            {/* Routing Mode Selector (Clearnet / Tor / Custom SOCKS proxy) */}
            <div className="p-4 bg-xmr-green/5 border border-xmr-green/20 rounded-sm space-y-3">
              <div className="space-y-1">
                <div className="flex items-center gap-2">
                  <Zap size={14} className={localSettings.routingMode !== 'clearnet' ? "text-xmr-green animate-pulse" : "text-xmr-dim"} />
                  <span className="text-xs text-xmr-green font-black uppercase">Uplink_Routing</span>
                </div>
                <p className="text-xs text-xmr-dim uppercase font-black">
                  {localSettings.routingMode === 'tor' ? 'Onion_Tunnel_Privacy_Active (built-in Tor)'
                    : localSettings.routingMode === 'custom' ? 'External_SOCKS_Proxy (Whonix / system Tor)'
                    : 'Direct_Clearnet — your IP is visible to nodes'}
                </p>
              </div>
              <div className="grid grid-cols-3 gap-1">
                {(['clearnet', 'tor', 'custom'] as const).map((modeOption) => (
                  <button
                    key={modeOption}
                    onClick={() => setLocalSettings({ ...localSettings, routingMode: modeOption })}
                    className={`py-2 rounded-sm border text-[10px] font-black uppercase tracking-wide transition-all cursor-pointer ${
                      localSettings.routingMode === modeOption
                        ? (modeOption === 'clearnet' ? 'border-xmr-accent/60 bg-xmr-accent/15 text-xmr-accent' : 'border-xmr-green/60 bg-xmr-green/15 text-xmr-green')
                        : 'border-xmr-border/50 text-xmr-dim hover:border-xmr-green/30'
                    }`}
                  >
                    {modeOption === 'clearnet' ? 'Clearnet' : modeOption === 'tor' ? 'Tor' : 'Custom'}
                  </button>
                ))}
              </div>
            </div>

            {/* Network Selector (Mainnet / Stagenet / Testnet) */}
            <div className={`p-4 bg-xmr-green/5 border rounded-sm space-y-3 transition-all ${localSettings.network !== 'mainnet' ? 'border-xmr-accent/40 bg-xmr-accent/10' : 'border-xmr-border opacity-80'}`}>
              <div className="flex items-center gap-2">
                <RefreshCw size={14} className={localSettings.network !== 'mainnet' ? "text-xmr-accent animate-spin" : "text-xmr-dim"} />
                <span className={`text-xs font-black uppercase ${localSettings.network !== 'mainnet' ? 'text-xmr-accent' : 'text-xmr-green'}`}>Chain_Network</span>
              </div>
              <p className="text-xs text-xmr-dim uppercase font-black">
                {localSettings.network === 'stagenet' ? 'Sandbox_Test_Network' : localSettings.network === 'testnet' ? 'Public_Test_Network' : 'Production_Network'}
              </p>
              <div className="grid grid-cols-3 gap-1">
                {(['mainnet', 'stagenet', 'testnet'] as const).map((netOption) => (
                  <button
                    key={netOption}
                    onClick={() => setLocalSettings({ ...localSettings, network: netOption })}
                    className={`py-2 rounded-sm border text-[10px] font-black uppercase tracking-wide transition-all cursor-pointer ${
                      localSettings.network === netOption
                        ? (netOption === 'mainnet' ? 'border-xmr-green/60 bg-xmr-green/15 text-xmr-green' : 'border-xmr-accent/60 bg-xmr-accent/15 text-xmr-accent')
                        : 'border-xmr-border/50 text-xmr-dim hover:border-xmr-green/30'
                    }`}
                  >
                    {netOption === 'mainnet' ? 'Mainnet' : netOption === 'stagenet' ? 'Stagenet' : 'Testnet'}
                  </button>
                ))}
              </div>
            </div>

            {/* System Proxy */}
            <div className="flex items-center justify-between p-4 bg-xmr-green/5 border border-xmr-green/20 rounded-sm">
              <div className="space-y-1">
                <div className="flex items-center gap-2">
                  <span className="text-xs text-xmr-green font-black uppercase">Follow_OS_Proxy</span>
                </div>
                <p className="text-xs text-xmr-dim uppercase font-black">Inherit_System_Network_Settings</p>
              </div>
              <button
                onClick={() => setLocalSettings({ ...localSettings, useSystemProxy: !localSettings.useSystemProxy })}
                className={`w-10 h-5 rounded-full relative transition-all cursor-pointer ${localSettings.useSystemProxy ? 'bg-xmr-green' : 'bg-xmr-base border border-xmr-border'}`}
              >
                <div className={`absolute top-0.5 w-3 h-3 rounded-full transition-all ${localSettings.useSystemProxy ? 'right-1 bg-xmr-base' : 'left-1 bg-xmr-border'}`}></div>
              </button>
            </div>

            {(localSettings.routingMode === 'custom' || !localSettings.useSystemProxy) && (
              <div className="space-y-2 mt-2">
                <label className="text-[11px] font-black text-xmr-dim uppercase border-l-2 border-xmr-border pl-2">
                  {localSettings.routingMode === 'custom' ? 'SOCKS_Proxy_Address (Required)' : 'Manual_Proxy_Override (Optional)'}
                </label>
                <input
                  type="text"
                  placeholder="e.g., 127.0.0.1:9050 (Whonix: 10.152.152.10:9050)"
                  value={localSettings.systemProxyAddress}
                  onChange={(e) => setLocalSettings({ ...localSettings, systemProxyAddress: e.target.value })}
                  className="w-full bg-xmr-base border border-xmr-border focus:border-xmr-green/50 hover:border-xmr-green/30 p-3 text-xs text-xmr-green outline-none font-black transition-colors"
                />
                {localSettings.routingMode === 'custom' && (
                  <p className="text-[10px] text-xmr-dim font-black">Daemon RPC + price are dialed through this SOCKS5 proxy. .onion nodes resolve at the proxy's Tor.</p>
                )}
              </div>
            )}

            {/* Custom Node Address */}
            <div className="space-y-2">
              <label className="text-[11px] font-black text-xmr-dim uppercase">Manual_Uplink_Address (Optional)</label>
              <input
                type="text"
                placeholder="Leave empty for automatic node selection"
                value={localSettings.customNodeAddress}
                onChange={(e) => {
                  const v = e.target.value;
                  setLocalSettings({ ...localSettings, customNodeAddress: v });
                  const tok = parseMnrTokenFromAddress(v);
                  if (tok) { setMnrToken(tok); setMnrActive(true); }
                  else { setMnrActive(false); }
                }}
                className="w-full bg-xmr-base border border-xmr-border p-3 text-xs text-xmr-green focus:border-xmr-green outline-none font-black"
              />
            </div>

            {/* mnr verified uplink — optional clearnet preset (not default) */}
            <div className="space-y-2 pt-2 border-t border-xmr-border/20">
              <label className="text-[11px] font-black text-xmr-dim uppercase">
                mnr_Verified_Uplink (Optional){mnrActive ? ' · ACTIVE' : ''}
              </label>
              <p className="text-[10px] text-xmr-dim uppercase font-black leading-relaxed">
                Free is fine for light use; a cold sync may need Pro. Tor + mnr is not wired yet.{' '}
                <button
                  type="button"
                  className="text-xmr-green underline underline-offset-2"
                  onClick={() => window.api.openExternal?.('https://mnr.network')}
                >
                  mnr.network
                </button>
              </p>
              <input
                type="text"
                placeholder="mnr token (or paste https://rpc.mnr.network/v1/… )"
                value={mnrToken}
                onChange={(e) => setMnrToken(e.target.value)}
                spellCheck={false}
                autoCapitalize="off"
                autoCorrect="off"
                autoComplete="off"
                className="w-full bg-xmr-base border border-xmr-border p-3 text-xs text-xmr-green focus:border-xmr-green outline-none font-black"
              />
              <div className="flex gap-2">
                {mnrActive && (
                  <button
                    type="button"
                    onClick={() => {
                      setLocalSettings({ ...localSettings, customNodeAddress: '' });
                      setMnrToken('');
                      setMnrActive(false);
                    }}
                    className="px-4 py-2 border border-xmr-border text-[10px] uppercase font-black hover:border-xmr-green hover:text-xmr-green transition-all cursor-pointer"
                  >
                    Clear_mnr
                  </button>
                )}
                <button
                  type="button"
                  disabled={!normalizeMnrTokenInput(mnrToken)}
                  onClick={() => {
                    const token = normalizeMnrTokenInput(mnrToken);
                    if (!token) return;
                    const url = mnrUrlFromToken(token);
                    setLocalSettings({
                      ...localSettings,
                      routingMode: 'clearnet',
                      customNodeAddress: url,
                    });
                    setMnrToken(token);
                    setMnrActive(true);
                  }}
                  className="px-4 py-2 bg-xmr-green text-xmr-base text-[10px] uppercase font-black hover:opacity-90 transition-all cursor-pointer disabled:opacity-40"
                >
                  Apply_mnr
                </button>
              </div>
              <p className="text-[10px] text-xmr-dim/70 uppercase font-black">
                Apply writes clearnet + mnr URL into the form — hit Commit_Changes to save.
              </p>
            </div>

            {/* Sync all wallets */}
            <div className="flex items-start justify-between border-t border-xmr-border/10 pt-6 gap-4">
              <div className="space-y-1 flex-1">
                <span className="text-xs text-xmr-green font-black uppercase">Sync_All_Wallets</span>
                <p className="text-[11px] text-xmr-dim uppercase font-black leading-relaxed">
                  Keep ALL your wallets syncing in the background, not just the open one.
                </p>
                <p className="text-[10px] text-xmr-dim/80 font-bold leading-relaxed normal-case">
                  When you unlock one wallet, Ripley tries that password on your other wallets (in memory only —
                  nothing is ever written to disk) and keeps the ones it can open syncing too, so switching to
                  them is instant. View-only: spending always still requires that wallet's password.
                </p>
              </div>
              <button
                onClick={() => setLocalSettings({ ...localSettings, sync_all_wallets: !localSettings.sync_all_wallets })}
                className={`shrink-0 mt-1 w-10 h-5 rounded-full relative transition-all cursor-pointer ${localSettings.sync_all_wallets ? 'bg-xmr-green' : 'bg-xmr-base border border-xmr-border'}`}
              >
                <div className={`absolute top-0.5 w-3 h-3 rounded-full transition-all ${localSettings.sync_all_wallets ? 'right-1 bg-xmr-base' : 'left-1 bg-xmr-border'}`}></div>
              </button>
            </div>

            {/* Fast sync (trusts the node) */}
            <div className="flex items-start justify-between border-t border-xmr-border/10 pt-6 gap-4">
              <div className="space-y-1 flex-1">
                <span className="text-xs text-amber-400 font-black uppercase">Fast_Sync ⚡</span>
                <p className="text-[11px] text-xmr-dim uppercase font-black leading-relaxed">
                  Sync dramatically faster (~50-100×) by bulk-downloading blocks.
                </p>
                <p className="text-[10px] text-xmr-dim/80 font-bold leading-relaxed normal-case">
                  Restores in minutes instead of hours. The catch: this trusts your node — Ripley skips
                  per-transaction validation. Your funds can NOT be stolen and a fake balance can never be
                  spent (ownership is always verified by your keys). The only risk is a malicious node
                  HIDING incoming transactions, which you'd recover by rescanning against another node.
                  Use only with a node you trust. Off by default.
                </p>
              </div>
              <button
                onClick={() => setLocalSettings({ ...localSettings, fast_sync: !localSettings.fast_sync })}
                className={`shrink-0 mt-1 w-10 h-5 rounded-full relative transition-all cursor-pointer ${localSettings.fast_sync ? 'bg-amber-400' : 'bg-xmr-base border border-xmr-border'}`}
              >
                <div className={`absolute top-0.5 w-3 h-3 rounded-full transition-all ${localSettings.fast_sync ? 'right-1 bg-xmr-base' : 'left-1 bg-xmr-border'}`}></div>
              </button>
            </div>
          </Card>
        </section>

        {/* 📊 Rescan Section */}
        <section className="space-y-4">
          <h3 className="text-xs font-black text-xmr-green flex items-center gap-2 uppercase"><History size={14} /> Synchronized_Ledger</h3>
          <Card className="p-6 bg-xmr-surface border-xmr-border/40 space-y-4">
            <div className="flex justify-between items-center text-xs font-black uppercase">
              <span className="text-xmr-dim">Current_Head</span>
              <span className="text-xmr-green">{currentHeight || 'FETCHING...'}</span>
            </div>
            <div className="space-y-2">
              <label className="text-[11px] font-black text-xmr-dim uppercase">Restore_From_Date</label>
              <input
                type="date"
                min="2014-04-18"
                max={new Date().toISOString().split('T')[0]}
                value={restoreDate}
                onChange={(e) => handleDateChange(e.target.value)}
                className="w-full bg-xmr-base border border-xmr-border p-3 text-xs text-xmr-green focus:border-xmr-green outline-none font-black"
              />
              <label className="text-[11px] font-black text-xmr-dim uppercase">Or_Block_Height</label>
              <div className="flex gap-2">
                <input
                  type="number"
                  placeholder="3100000"
                  value={targetHeight}
                  onChange={(e) => { setTargetHeight(e.target.value); setRestoreDate(''); }}
                  className="flex-grow bg-xmr-base border border-xmr-border p-3 text-xs text-xmr-green focus:border-xmr-green outline-none font-black"
                />
                <button
                  disabled={isRescanning || !targetHeight}
                  onClick={handleRescan}
                  className="px-4 bg-xmr-green text-xmr-base text-xs font-black uppercase hover:bg-white transition-all disabled:opacity-50 cursor-pointer"
                >
                  {isRescanning ? 'Starting...' : rescanStatus === 'started' ? '✅ Rescan Started' : rescanStatus === 'error' ? '❌ Failed' : 'Trigger_Rescan'}
                </button>
              </div>
              {rescanStatus === 'started' && (
                <div className="text-[10px] text-xmr-green uppercase tracking-widest animate-pulse">
                  Rescan initiated from block {targetHeight}. Check sync progress in the vault.
                </div>
              )}
            </div>
          </Card>
        </section>

        {/* 📁 Storage Paths Section */}
        <section className="space-y-4">
          <h3 className="text-xs font-black text-xmr-green flex items-center gap-2 uppercase"><FolderOpen size={14} /> Data_Storage</h3>
          <Card className="p-6 bg-xmr-surface border-xmr-border/40 space-y-4">
            <div className="space-y-4">
              {/* App Data Path */}
              <div className="space-y-1.5">
                <div className="flex items-center justify-between text-xs font-black text-xmr-dim uppercase">
                  <span>Application_Data</span>
                  <button onClick={() => appInfo?.appDataPath && handleReveal(appInfo.appDataPath)} className="flex items-center gap-1 hover:text-xmr-accent transition-colors cursor-pointer"><ExternalLink size={10} /> Reveal</button>
                </div>
                <div className="w-full bg-xmr-base border border-xmr-border p-2 text-[11px] text-xmr-green opacity-70 font-mono select-all overflow-x-auto whitespace-nowrap custom-scrollbar">
                  {appInfo?.appDataPath || 'Loading...'}
                </div>
                <p className="text-xs text-xmr-dim uppercase opacity-60">Contains configuration, node lists, and Tor runtime data.</p>
              </div>

              {/* Wallets Path */}
              <div className="space-y-1.5 pt-2 border-t border-xmr-border/20">
                <div className="flex items-center justify-between text-xs font-black text-xmr-dim uppercase">
                  <span>Encrypted_Vault_Storage</span>
                  <button onClick={() => appInfo?.walletsPath && handleReveal(appInfo.walletsPath)} className="flex items-center gap-1 hover:text-xmr-accent transition-colors cursor-pointer"><ExternalLink size={10} /> Reveal</button>
                </div>
                <div className="w-full bg-xmr-base border border-xmr-error/30 p-2 text-[11px] text-xmr-green opacity-70 font-mono select-all overflow-x-auto whitespace-nowrap custom-scrollbar">
                  {appInfo?.walletsPath || 'Loading...'}
                </div>
                <p className="text-xs text-xmr-error/60 uppercase font-black flex items-center gap-1"><ShieldAlert size={8} /> Never share or modify these files manually. Backup regularly.</p>
              </div>
            </div>
          </Card>
        </section>

        {/* 👁️ Visuals & UI Section */}
        <section className="space-y-4">
          <h3 className="text-xs font-black text-xmr-green flex items-center gap-2 uppercase"><EyeOff size={14} /> Countermeasures & UI</h3>
          <Card className="p-6 bg-xmr-surface border-xmr-border/40 space-y-6">
            {/* Interface: classic ↔ RipleyOS (Tauri shell only — Electron's preload has no setUiMode) */}
            {(window.api as any).setUiMode && (
              <div className="flex items-center justify-between border-b border-xmr-border/10 pb-6">
                <div className="space-y-1">
                  <span className="text-xs text-xmr-green font-black uppercase">Use_RipleyOS_Desktop <span className="text-xmr-accent">(BETA)</span></span>
                  <p className="text-xs text-xmr-dim uppercase font-black">Switch to the RipleyOS interface — the app relaunches. Exit anytime via RipleyOS Settings.</p>
                </div>
                <button
                  type="button"
                  onClick={async () => {
                    const ok = await confirmDialog(
                      'Switch to RipleyOS (beta)? The app will relaunch. You can return via RipleyOS Settings → "Exit to classic wallet".',
                      { title: 'Switch to RipleyOS', kind: 'info' }
                    );
                    if (!ok) return;
                    try {
                      await (window.api as any).setUiMode('ros');
                      // On success the process relaunches — this line never runs.
                    } catch (e: any) {
                      setStatusMessage({ type: 'error', text: `SWITCH_FAILED: ${e?.message || e}` });
                    }
                  }}
                  className="px-3 py-1.5 border border-xmr-border text-[10px] uppercase font-black hover:border-xmr-green hover:text-xmr-green transition-all cursor-pointer"
                >
                  Switch_&_Relaunch
                </button>
              </div>
            )}

            <div className="flex items-center justify-between">
              <div className="space-y-1"><span className="text-xs text-xmr-green font-black uppercase">CRT_Visual_Scanlines</span><p className="text-xs text-xmr-dim uppercase font-black">Overlay_Effect</p></div>
              <button
                onClick={() => setLocalSettings({ ...localSettings, show_scanlines: !localSettings.show_scanlines })}
                className={`w-10 h-5 rounded-full relative transition-all cursor-pointer ${localSettings.show_scanlines ? 'bg-xmr-green' : 'bg-xmr-base border border-xmr-border'}`}
              >
                <div className={`absolute top-0.5 w-3 h-3 rounded-full transition-all ${localSettings.show_scanlines ? 'right-1 bg-xmr-base' : 'left-1 bg-xmr-border'}`}></div>
              </button>
            </div>

            <div className="flex items-center justify-between border-t border-xmr-border/10 pt-6">
              <div className="space-y-1">
                <span className="text-xs text-xmr-green font-black uppercase">Auto_Lock_Timeout</span>
                <p className="text-xs text-xmr-dim uppercase font-black">Lock session after inactivity (min)</p>
              </div>
              <div className="flex items-center gap-2">
                <input
                  type="number"
                  value={localSettings.auto_lock_minutes}
                  onChange={(e) => setLocalSettings({ ...localSettings, auto_lock_minutes: parseInt(e.target.value) || 0 })}
                  className="w-20 bg-xmr-base border border-xmr-border p-2 text-right text-xs text-xmr-green outline-none font-black"
                />
              </div>
            </div>

            <div className="flex items-center justify-between border-t border-xmr-border/10 pt-6">
              <div className="space-y-1">
                <span className="text-xs text-xmr-green font-black uppercase">Reset_Context_Tooltips</span>
                <p className="text-xs text-xmr-dim uppercase font-black">Restore all dismissed 'How It Works' banners</p>
              </div>
              <button
                type="button"
                onClick={() => {
                  localStorage.removeItem('hide_explainer_vault_churn');
                  localStorage.removeItem('hide_explainer_vault_splinter');
                  setStatusMessage({ type: 'success', text: 'CONTEXT_RESET: Educational banners will reappear.' });
                }}
                className="px-3 py-1.5 border border-xmr-border text-[10px] uppercase font-black hover:border-xmr-green hover:text-xmr-green transition-all cursor-pointer"
              >
                Restore_Banners
              </button>
            </div>

            {/* Custom Interface Skin */}
            <div className="flex flex-col border-t border-xmr-border/10 pt-6 space-y-4">
              <div className="space-y-1">
                <span className="text-xs text-xmr-green font-black uppercase flex items-center gap-2">
                  <ImageIcon size={12} /> Custom_Skin
                </span>
                <p className="text-xs text-xmr-dim uppercase font-black">Upload a local image (JPG/PNG/GIF) to use as background.</p>
              </div>

              <div className="flex items-center gap-3">
                <button
                  onClick={async () => {
                    const res = await window.api.selectBackgroundImage?.();
                    if (res?.success) {
                      setLocalSettings({ ...localSettings, skin_background: res.data || '' });
                    } else if (res?.error && res.error !== 'Cancelled') {
                      setStatusMessage({ type: 'error', text: `Failed to load image: ${res.error}` });
                    }
                  }}
                  className="px-4 py-2 bg-xmr-base border border-xmr-border hover:border-xmr-accent text-xmr-green text-xs font-black uppercase transition-colors cursor-pointer flex items-center gap-2"
                >
                  <FolderOpen size={12} /> Select_Image
                </button>

                {localSettings.skin_background && (
                  <button
                    onClick={() => setLocalSettings({ ...localSettings, skin_background: '' })}
                    className="px-4 py-2 bg-xmr-error/10 border border-xmr-error/30 hover:bg-xmr-error/30 text-xmr-error text-xs font-black uppercase transition-colors cursor-pointer flex items-center gap-2"
                  >
                    <Trash2 size={12} /> Clear
                  </button>
                )}

                <button
                  onClick={() => window.api.openExternal('https://x.com/search?q=%23RipleyTerminalSkin')}
                  className="px-4 py-2 bg-xmr-base border border-xmr-border hover:border-xmr-accent text-xmr-green text-xs font-black uppercase transition-colors cursor-pointer flex items-center gap-2">
                  <ExternalLink size={12} /> Find more on <X size={14} />
                </button>
              </div>

              {localSettings.skin_background && (
                <div className="grid grid-cols-2 gap-4 mt-2 p-4 bg-xmr-base border border-xmr-border/50">
                  <div className="space-y-4">
                    <div className="space-y-2">
                      <label className="text-[10px] text-xmr-dim uppercase font-black block">Skin_Opacity ({Math.round(localSettings.skin_opacity * 100)}%)</label>
                      <input
                        type="range"
                        min="0.05" max="1" step="0.05"
                        value={localSettings.skin_opacity}
                        onChange={(e) => setLocalSettings({ ...localSettings, skin_opacity: parseFloat(e.target.value) })}
                        className="w-full accent-xmr-green cursor-ew-resize"
                      />
                    </div>

                    <div className="space-y-2">
                      <label className="text-[10px] text-xmr-dim uppercase font-black block">Skin_Position</label>
                      <select
                        value={localSettings.skin_style}
                        onChange={(e) => setLocalSettings({ ...localSettings, skin_style: e.target.value as any })}
                        className="w-full bg-xmr-surface border border-xmr-border/50 p-2 text-xs text-xmr-green uppercase outline-none focus:border-xmr-accent"
                      >
                        <option value="cover">Cover (Center)</option>
                        <option value="contain">Contain (Fit)</option>
                        <option value="tile">Tile (Repeat)</option>
                        <option value="top-left">Top Left</option>
                      </select>
                    </div>
                  </div>

                  <div className="border border-xmr-border/30 rounded-sm overflow-hidden relative bg-black/50 h-24 flex items-center justify-center">
                    <div
                      className="absolute inset-0 z-0 pointer-events-none"
                      style={{
                        backgroundImage: `url(${localSettings.skin_background})`,
                        opacity: localSettings.skin_opacity,
                        backgroundSize: localSettings.skin_style === 'cover' || localSettings.skin_style === 'contain' ? localSettings.skin_style : localSettings.skin_style === 'tile' ? 'auto' : 'cover',
                        backgroundPosition: localSettings.skin_style === 'top-left' ? 'top left' : 'center',
                        backgroundRepeat: localSettings.skin_style === 'tile' ? 'repeat' : 'no-repeat'
                      }}
                    />
                    <span className="text-[10px] text-white/50 z-10 font-bold mix-blend-difference drop-shadow-md">Preview</span>
                  </div>
                </div>
              )}
            </div>
          </Card>
        </section>

        {/* ⌨️ Keyboard Command Center */}
        <section className="space-y-4">
          <h3 className="text-xs font-black text-xmr-green flex items-center gap-2 uppercase">
            <Zap size={14} /> Tactical_Shortcuts
          </h3>
          <Card className="p-6 bg-xmr-surface border-xmr-border/40 space-y-4">
            <p className="text-[10px] text-xmr-dim uppercase font-black leading-relaxed">
              Map major terminal functions to key sequences.<br />
              Format: <span className="text-xmr-green">Mod+Key</span> (e.g., Mod+S) or <span className="text-xmr-green">Mod+Alt+Key</span>.
            </p>

            <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
              {Object.entries(localSettings.shortcuts || {}).map(([action, sequence]) => (
                <div key={action} className="flex flex-col gap-1.5">
                  <label className="text-[10px] font-black text-xmr-dim uppercase">{action.replace('_', ' ')}</label>
                  <input
                    type="text"
                    value={sequence}
                    onChange={(e) => {
                      const newShortcuts = { ...localSettings.shortcuts, [action]: e.target.value };
                      setLocalSettings({ ...localSettings, shortcuts: newShortcuts });
                    }}
                    className="bg-xmr-base border border-xmr-border p-2 text-xs text-xmr-green focus:border-xmr-green outline-none font-black"
                    placeholder="e.g. Mod+S"
                  />
                </div>
              ))}
            </div>
          </Card>
        </section>

        {/* ☢️ Danger Zone */}
        <section className="space-y-4 pt-4">
          <h3 className="text-xs font-black text-xmr-error flex items-center gap-2 uppercase"><ShieldAlert size={14} /> Dangerous_Sector</h3>
          <Card noPadding={false} topGradientAccentColor='xmr-error' className="p-6 bg-xmr-error/5 border-xmr-error/30 flex items-center justify-between gap-4">
            <div className="space-y-1"><span className="text-xs font-black text-xmr-error uppercase">Nuclear_Burn_ID</span><p className="text-xs text-xmr-error/60 uppercase font-black">Erase local seed and vault keys forever.</p></div>
            <button
              type="button"
              onClick={async () => {
                const targetName = currentIdentity?.name || activeId;
                const ok = await confirmDialog(
                  `PERMANENTLY ERASE local seed, keys, and vault files for [${targetName}]?\n\nThis action CANNOT be undone. Ensure you have backed up your 25-word recovery seed first.`,
                  { title: '⚠️ BURN EVERYTHING', kind: 'warning' }
                );
                if (!ok) return;
                try {
                  await purgeIdentity(activeId, { skipConfirm: true });
                } catch (e: any) {
                  setStatusMessage({ type: 'error', text: `PURGE_FAILED: ${e?.message || e}` });
                }
              }}
              className="px-4 py-2 border border-xmr-error text-xmr-error text-xs font-black hover:bg-xmr-error hover:text-white transition-all uppercase cursor-pointer shrink-0"
            >
              Burn_Everything
            </button>
          </Card>
        </section>
      </div>

      <div className="pt-6 flex justify-end">
        <button
          onClick={handleSave}
          disabled={saveStatus !== 'idle'}
          className="px-10 py-4 font-black uppercase tracking-[0.3em] flex items-center gap-3 transition-all cursor-pointer bg-xmr-green text-xmr-base hover:opacity-90"
        >
          {saveStatus === 'saving' ? <RefreshCw size={16} className="animate-spin" /> : saveStatus === 'saved' ? <Check size={16} /> : null}
          {saveStatus === 'saving' ? 'Applying_Uplink...' : saveStatus === 'saved' ? 'Config_Synchronized' : 'Commit_Changes'}
        </button>
      </div>
    </div>
  );
}