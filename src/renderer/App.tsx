import React, { useState, useEffect, useRef, useCallback } from 'react';
import { Shield, Ghost, Lock, Settings, Sun, Moon, Monitor, Terminal as TerminalIcon, ChevronUp, ChevronDown, ChevronRight, X, RefreshCw, Download, Zap, Bot, ArrowDown, Maximize2, Minimize2, Copy, Check, Clock, Search, Network, Menu } from 'lucide-react';
import { useVault } from './hooks/useVault';
import { useStats } from './hooks/useStats';
import { useTheme } from './hooks/useTheme';

import { SettingsView } from './components/SettingsView';
import { HomeView } from './components/HomeView';
import { VaultView } from './components/VaultView';
import { AuthView } from './components/AuthView';
import { AddressDisplay } from './components/common/AddressDisplay';
import { AgentTab } from './components/vault/AgentTab';
import { ExchangeView } from './components/ExchangeView';
import { VpnView } from './components/VpnView';
import { XMR402Modal } from './components/common/XMR402Modal';
import { VaultProvider } from './contexts/VaultContext';

const MemoHomeView = React.memo(HomeView);
const MemoVaultView = React.memo(VaultView);
const MemoExchangeView = React.memo(ExchangeView);
const MemoVpnView = React.memo(VpnView);
const MemoSettingsView = React.memo(SettingsView);
const MemoAgentTab = React.memo(AgentTab);

const formatUptime = (startTime: number) => {
  const seconds = Math.max(0, Math.floor((Date.now() - startTime) / 1000));
  const h = Math.floor(seconds / 3600).toString().padStart(2, '0');
  const m = Math.floor((seconds % 3600) / 60).toString().padStart(2, '0');
  const s = (seconds % 60).toString().padStart(2, '0');
  return `${h}:${m}:${s}`;
};

const Uptime = React.memo(function Uptime({ startTime, className }: { startTime: number; className?: string }) {
  const [text, setText] = useState(() => formatUptime(startTime));
  useEffect(() => {
    const tick = () => {
      if (!document.hidden) setText(formatUptime(startTime));
    };
    const timer = window.setInterval(tick, 1000);
    document.addEventListener('visibilitychange', tick);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', tick);
    };
  }, [startTime]);
  return <span className={className}>{text}</span>;
});

const SkinOverlay = ({ config }: { config: any }) => {
  if (!config?.skin_background) return null;
  return (
    <div
      className="absolute inset-0 pointer-events-none z-0"
      style={{
        backgroundImage: `url(${config.skin_background})`,
        opacity: config.skin_opacity !== undefined ? config.skin_opacity : 0.2,
        backgroundSize: config.skin_style === 'cover' || config.skin_style === 'contain' ? config.skin_style : config.skin_style === 'tile' ? 'auto' : 'cover',
        backgroundPosition: config.skin_style === 'top-left' ? 'top left' : 'center',
        backgroundRepeat: config.skin_style === 'tile' ? 'repeat' : 'no-repeat'
      }}
    />
  );
};

function MainApp() {
  const [view, setView] = useState<'home' | 'vault' | 'settings' | 'agent' | 'exchange' | 'vpn'>('home');
  const [showConsole, setShowConsole] = useState(false);
  const [consoleMaximized, setConsoleMaximized] = useState(false);
  const [consoleCopied, setConsoleCopied] = useState(false);
  const [consoleTimestamps, setConsoleTimestamps] = useState(true);
  const [consoleFilter, setConsoleFilter] = useState('');
  const [showFeedbackModal, setShowFeedbackModal] = useState(false);
  const [feedbackText, setFeedbackText] = useState('');
  const [mobileNavOpen, setMobileNavOpen] = useState(false);
  const [appVersion, setAppVersion] = useState('1.0');
  const [isPackaged, setIsPackaged] = useState(true);
  const [expandedGroups, setExpandedGroups] = useState<Record<string, boolean>>({ exchange: true, tools: true });

  useEffect(() => {
    window.api.getAppInfo().then(info => { setAppVersion(info.version); setIsPackaged(info.isPackaged); });
  }, []);

  const [appConfig, setAppConfig] = useState<any>(null);

  const vault = useVault();
  const {
    address, logs, status, isAppLoading, isInitializing, syncPercent, currentHeight, totalHeight, isLocked, unlock, importViewOnly, lock, purgeIdentity,
    hasVaultFile, identities, activeId, switchIdentity, sessionFailed, sessionFailure, clearSessionFailure
  } = vault;

  const fmtLogTime = (ts: number) => {
    const d = new Date(ts);
    return `${d.toLocaleTimeString([], { hour12: false })}.${String(ts % 1000).padStart(3, '0')}`;
  };

  const copyConsoleLogs = useCallback(async () => {
    const q = consoleFilter.trim().toLowerCase();
    const text = logs
      .filter((l: any) => !q || String(l.msg).toLowerCase().includes(q))
      .map((l: any) => (consoleTimestamps ? `[${fmtLogTime(l.timestamp)}] ${l.msg}` : l.msg))
      .join('\n');
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      // Fallback for webviews without async clipboard access
      const ta = document.createElement('textarea');
      ta.value = text;
      document.body.appendChild(ta);
      ta.select();
      try { document.execCommand('copy'); } catch { /* ignore */ }
      document.body.removeChild(ta);
    }
    setConsoleCopied(true);
    setTimeout(() => setConsoleCopied(false), 1500);
  }, [logs, consoleTimestamps, consoleFilter]);

  const { stats, loading: statsLoading } = useStats();
  const { mode, cycleTheme, resolvedTheme, skin, skinLabel, cycleSkin, contrast, toggleContrast } = useTheme();

  const activeIdentity = identities.find(i => i.id === activeId);

  const [showScanlines, setShowScanlines] = useState(resolvedTheme === 'dark');
  const [autoLockMinutes, setAutoLockMinutes] = useState(0);

  const [uplink, setUplink] = useState<string>('SCANNING...');
  const [uplinkUrl, setUplinkUrl] = useState<string>('');
  const [sessionStartTime] = useState(Date.now());

  const handleBurn = useCallback(() => {
    void purgeIdentity(activeId).catch(() => {});
  }, [purgeIdentity, activeId]);

  const handleAuthPurge = useCallback((id: string) => {
    void purgeIdentity(id, { skipConfirm: true }).catch(() => {});
  }, [purgeIdentity]);

  const handleCreateIdentity = useCallback((name: string) => {
    void unlock('', name, '', 0);
  }, [unlock]);

  const [updateBanner, setUpdateBanner] = useState<{ show: boolean; version: string; url: string } | null>(null);

  // Tor bootstrap progress (Phase 3B). Updated from the TOR_STATUS channel.
  const [torStatus, setTorStatus] = useState<{ status: string; percent: number } | null>(null);
  useEffect(() => {
    const off = window.api.onTorStatus?.((s) => setTorStatus({ status: s.status, percent: s.percent }));
    return () => { off?.(); };
  }, []);

  // VPN is independent from Tor. Keep a small read-only snapshot for the
  // status affordance; mutations remain inside the dedicated VPN surface.
  const [vpnStatus, setVpnStatus] = useState<Record<string, unknown> | null>(null);
  useEffect(() => {
    const read = async () => {
      if (!window.api.vpnStatus) return;
      try { setVpnStatus(await window.api.vpnStatus()); } catch { setVpnStatus(null); }
    };
    void read();
    const timer = window.setInterval(read, 5000);
    return () => window.clearInterval(timer);
  }, []);

  // The embedded ROS VPN app is read-only. Its "Open VPN controls" action is
  // delivered here by the native host, which routes the trusted shell to this
  // host-owned view rather than granting ROS mutation commands.
  useEffect(() => {
    const off = window.api.onVpnOpen?.(() => setView('vpn'));
    return () => { off?.(); };
  }, []);

  const lastActivityRef = useRef(Date.now());
  const resetActivity = useCallback(() => { lastActivityRef.current = Date.now(); }, []);

  useEffect(() => {
    const loadConfig = async () => {
      const config = await window.api.getConfig();
      setAppConfig(config);

      // Maintain compatibility with legacy single-setting logic
      if (config.show_scanlines !== undefined) setShowScanlines(config.show_scanlines && resolvedTheme === 'dark');
      if (config.auto_lock_minutes !== undefined) setAutoLockMinutes(config.auto_lock_minutes);
    };
    loadConfig();
  }, [view, resolvedTheme]); // Refresh configuration on view change

  // --- Auto Update Check on Boot ---
  useEffect(() => {
    if (isAppLoading || isInitializing || !appConfig) return;

    const checkOnBoot = async () => {
      try {
        const res = await window.api.checkForUpdates(appConfig.include_prereleases);
        if (res.success && res.hasUpdate && res.latestVersion && res.releaseUrl) {
          setUpdateBanner({ show: true, version: res.latestVersion, url: res.releaseUrl });
        }
      } catch (e) { console.warn('[App] Update check failed:', e); }
    };

    // Delay check slightly so it doesn't interrupt the user's initial orientation
    const timer = setTimeout(checkOnBoot, 5000);
    return () => clearTimeout(timer);
  }, [isAppLoading, isInitializing, appConfig]);
  // ---------------------------------

  const toggleTor = async () => {
    if (!appConfig) return;
    // Custom SOCKS (Whonix) is set in Settings; never flip it to built-in Tor here.
    if (appConfig.routingMode === 'custom') return;
    const newConfig = {
      ...appConfig,
      routingMode: appConfig.routingMode === 'tor' ? 'clearnet' : 'tor'
    };
    await window.api.saveConfigAndReload(newConfig);
    setAppConfig(newConfig); // Sync local state
  };

  useEffect(() => {
    if (isLocked) return;
    const checkLock = setInterval(() => {
      if (autoLockMinutes <= 0) return;
      const now = Date.now();
      const elapsedMs = now - lastActivityRef.current;
      if (elapsedMs > autoLockMinutes * 60 * 1000) {
        lock();
      }
    }, 10000);
    window.addEventListener('mousemove', resetActivity);
    window.addEventListener('keydown', resetActivity);
    window.addEventListener('mousedown', resetActivity);
    return () => {
      clearInterval(checkLock);
      window.removeEventListener('mousemove', resetActivity);
      window.removeEventListener('keydown', resetActivity);
      window.removeEventListener('mousedown', resetActivity);
    };
  }, [isLocked, autoLockMinutes, lock, resetActivity]);

  useEffect(() => {
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        if (showFeedbackModal) {
          setShowFeedbackModal(false);
          return;
        }
        if (mobileNavOpen) {
          setMobileNavOpen(false);
          return;
        }
        if (showConsole) {
          setShowConsole(false);
          return;
        }
      }

      if (!appConfig?.shortcuts || isLocked) return;

      const isMod = e.metaKey || e.ctrlKey;
      const isAlt = e.altKey;
      const key = e.key.toUpperCase();

      // Helper to match key sequence strings like "Mod+S" or "Mod+Alt+C"
      const matchShortcut = (id: string) => {
        const seq = appConfig.shortcuts[id];
        if (!seq) return false;
        const parts = seq.split('+');
        const wantsMod = parts.includes('Mod');
        const wantsAlt = parts.includes('Alt');
        const targetKey = parts[parts.length - 1].toUpperCase();

        return isMod === wantsMod && isAlt === wantsAlt && key === targetKey;
      };

      if (matchShortcut('LOCK')) {
        e.preventDefault();
        lock();
      } else if (matchShortcut('SEND')) {
        e.preventDefault();
        setView('vault');
        vault.setRequestedAction('OPEN_SEND');
      } else if (matchShortcut('RECEIVE')) {
        e.preventDefault();
        setView('vault');
        vault.setRequestedAction('OPEN_RECEIVE');
      } else if (matchShortcut('CHURN')) {
        e.preventDefault();
        setView('vault');
        vault.setRequestedAction('OPEN_CHURN');
      } else if (matchShortcut('SPLIT')) {
        e.preventDefault();
        setView('vault');
        vault.setRequestedAction('OPEN_SPLINTER');
      } else if (matchShortcut('SYNC')) {
        e.preventDefault();
        vault.refresh();
      } else if (matchShortcut('SETTINGS')) {
        e.preventDefault();
        setView('settings');
      } else if (matchShortcut('TERMINAL')) {
        e.preventDefault();
        setShowConsole(prev => !prev);
      }
    };
    window.addEventListener('keydown', handleKeyDown);
    return () => window.removeEventListener('keydown', handleKeyDown);
  }, [showConsole, showFeedbackModal, mobileNavOpen, appConfig, isLocked, lock, setView, vault]);

  useEffect(() => {
    const fetchStatus = async () => {
      try {
        const s = await window.api.getUplinkStatus();
        if (s) {
          if (s.nodeLabel) {
            setUplink(s.nodeLabel);
            setUplinkUrl(s.node);
          } else if (s.node) {
            let cleanUrl = s.node.replace('http://', '').replace('https://', '');
            if (cleanUrl.includes('.onion')) {
              const parts = cleanUrl.split('.');
              if (parts[0].length > 12) {
                cleanUrl = `${parts[0].substring(0, 12)}...onion${parts[1] ? ':' + parts[1].split(':')[1] : ''}`;
              }
            }
            setUplink(cleanUrl);
            setUplinkUrl(s.node);
          }
        }
      } catch (e) {
        setUplink('LINK_OFFLINE');
        setUplinkUrl('');
      }
    };
    fetchStatus();
    const interval = setInterval(fetchStatus, 5000);
    return () => clearInterval(interval);
  }, []);

  // --- 🔗 DEEP LINK LISTENER ---
  useEffect(() => {
    const cleanup = window.api.onDeepLink((url: string) => {
      console.log('[App] Received deep link:', url);
      try {
        const protocolRegex = /^(monero|ghost|ripley):([^?]+)(\?.*)?$/i;
        const match = url.match(protocolRegex);
        if (!match) return;

        const address = match[2];
        const searchParams = new URLSearchParams(match[3] || '');

        const data = {
          address,
          amount: searchParams.get('tx_amount') || searchParams.get('amount') || '',
          description: searchParams.get('tx_description') || searchParams.get('tx_note') || searchParams.get('note') || '',
          name: searchParams.get('recipient_name') || ''
        };

        vault.setDeepLinkData(data);
        setView('vault');
        vault.setRequestedAction('OPEN_SEND');

        // If app is locked, we'll wait for unlock. If not, DirectSendTab will pick it up.
      } catch (err) {
        console.error('[App] Failed to parse deep link:', err);
      }
    });
    return cleanup;
  }, [vault]);

  // --- 🔒 LOCK / AUTH RENDERING LOGIC ---

  // 1. Splash Screen: Only during initial app data load
  if (isAppLoading || !appConfig) {
    return (
      <div className="flex flex-col items-center justify-center min-h-screen bg-xmr-base text-xmr-green font-mono p-10 relative overflow-hidden">
        <Shield size={48} className="animate-pulse mb-6 text-xmr-green" />
        <div className="text-xs text-xmr-dim uppercase tracking-[0.4em] animate-pulse">Establishing_Uplink...</div>
      </div>
    );
  }

  // 1b. Recovery screen (goal #596): the PREVIOUS wallet session failed (persisted
  // marker). Offer an explicit reset instead of auto-routing into the wallet flow
  // that just crashed — the user chooses when to try again.
  if (isLocked && sessionFailed) {
    const failedAt = sessionFailure?.failed_at ? new Date(sessionFailure.failed_at * 1000).toLocaleString() : 'an earlier session';
    return (
      <div className="relative min-h-screen bg-xmr-base text-xmr-green font-mono overflow-hidden">
        <SkinOverlay config={appConfig} />
        <div className="relative z-10 flex flex-col items-center justify-center min-h-screen p-10 text-center">
          <div className="w-16 h-16 rounded-full border-2 border-xmr-accent/60 flex items-center justify-center mb-6">
            <Lock size={28} className="text-xmr-accent" />
          </div>
          <div className="text-sm font-black uppercase tracking-[0.3em] mb-3">Wallet Session Recovery</div>
          <p className="text-[11px] text-xmr-dim max-w-md leading-relaxed mb-2">
            The last wallet session ended unexpectedly{failedAt !== 'an earlier session' ? ` (${failedAt})` : ''}.
            To avoid repeating the failure, the wallet was not reopened automatically.
          </p>
          {sessionFailure?.last_reason && (
            <p className="text-[10px] text-xmr-dim/80 max-w-md mb-2 break-all">
              Last reason: {sessionFailure.last_reason}
            </p>
          )}
          <p className="text-[10px] text-xmr-dim/60 max-w-md mb-8">
            Consecutive failed sessions: {sessionFailure?.consecutive_failures ?? 1}
          </p>
          <div className="flex gap-3">
            <button
              onClick={() => { void clearSessionFailure(); }}
              className="px-6 py-3 border border-xmr-green/40 text-[11px] font-black uppercase tracking-[0.2em] hover:bg-xmr-green/10 transition-colors cursor-pointer"
            >
              Try Again
            </button>
          </div>
          <p className="text-[9px] text-xmr-dim/50 mt-6 max-w-sm">
            "Try Again" resets the failure marker and returns you to the unlock screen. Your wallet files are untouched.
          </p>
        </div>
      </div>
    );
  }

  // 2. Auth View: Visible whenever locked
  if (isLocked) {
    return (
      <div className="relative min-h-screen bg-xmr-base text-xmr-green font-mono overflow-hidden">
        <SkinOverlay config={appConfig} />
        <div className="relative z-10 w-full h-full">
          <AuthView
            onUnlock={unlock}
            onImportViewOnly={importViewOnly}
            isInitialSetup={!hasVaultFile}
            identities={identities}
            activeId={activeId}
            onSwitchIdentity={switchIdentity}
            onCreateIdentity={handleCreateIdentity}
            onPurgeIdentity={handleAuthPurge}
            logs={logs}
          />
        </div>
      </div>
    );
  }

  const isSyncing = currentHeight < totalHeight - 1 && totalHeight > 0;

  const toggleGroup = (g: string) => setExpandedGroups(prev => ({ ...prev, [g]: !prev[g] }));

  const NavButton = ({ id, label, icon: Icon, badge }: any) => (
    <button
      type="button"
      onClick={() => { setView(id); setMobileNavOpen(false); }}
      className={`w-full flex items-center justify-between px-5 py-3 border-l-2 transition-all cursor-pointer group ${view === id ? 'bg-xmr-green/5 border-xmr-green text-xmr-green' : 'border-transparent text-xmr-dim hover:text-xmr-green hover:bg-xmr-green/5'}`}
    >
      <div className="flex items-center gap-3">
        <Icon size={16} className={view === id ? 'drop-shadow-[0_0_8px_rgba(0,255,65,0.5)]' : 'opacity-50 group-hover:opacity-100'} />
        <span className="text-[11px] font-black uppercase tracking-[0.15em]">{label}</span>
      </div>
      {badge && (
        <span className="text-[9px] font-black bg-xmr-green/10 px-1.5 py-0.5 rounded-sm border border-xmr-green/20 animate-pulse">
          {badge}
        </span>
      )}
    </button>
  );

  const NavGroup = ({ label, groupKey, children }: { label: string; groupKey: string; children: React.ReactNode }) => {
    const childArray = React.Children.toArray(children).filter(Boolean);
    if (childArray.length === 1) return <>{childArray[0]}</>;
    return (
      <div>
        <button
          onClick={() => toggleGroup(groupKey)}
          className="w-full flex items-center gap-2 px-5 py-1.5 text-[9px] font-black uppercase tracking-[0.25em] text-xmr-dim/60 hover:text-xmr-dim transition-colors cursor-pointer"
        >
          <ChevronRight size={10} className={`transition-transform duration-200 ${expandedGroups[groupKey] ? 'rotate-90' : ''}`} />
          {label}
        </button>
        {expandedGroups[groupKey] && children}
      </div>
    );
  };

  return (
    <div className="flex h-screen bg-xmr-base text-xmr-green font-mono relative overflow-hidden transition-colors duration-300">
      <SkinOverlay config={appConfig} />
      <style>{` .scanline-overlay { background: linear-gradient(to bottom, transparent 50%, rgba(0, 77, 19, var(--scanline-opacity, 0)) 50%); background-size: 100% 4px; pointer-events: none; z-index: 100; display: block; } `}</style>
      <div className="fixed inset-0 scanline-overlay pointer-events-none z-[100]"></div>

      {mobileNavOpen && (
        <div
          className="fixed inset-0 z-40 bg-black/70 backdrop-blur-xs md:hidden"
          onClick={() => setMobileNavOpen(false)}
          aria-hidden="true"
        />
      )}

      <aside
        className={`fixed inset-y-0 left-0 w-56 shrink-0 flex flex-col border-r border-xmr-border/40 bg-xmr-surface backdrop-blur-xl z-50 select-none transition-transform duration-200 md:static md:translate-x-0 ${mobileNavOpen ? 'translate-x-0' : '-translate-x-full'}`}
        style={{ WebkitAppRegion: 'drag' } as any}
      >
        {/* ─── Header ─── */}
        <div className="relative px-5 pt-6 pb-5 mt-3 flex flex-col items-center gap-2.5" style={{ WebkitAppRegion: 'no-drag' } as any}>
          <button
            type="button"
            onClick={() => setMobileNavOpen(false)}
            aria-label="Close navigation menu"
            className="md:hidden absolute top-2 right-3 p-1.5 text-xmr-dim hover:text-xmr-green cursor-pointer"
          >
            <X size={16} />
          </button>
          <div className="relative group cursor-pointer" onClick={() => { setView('home'); setMobileNavOpen(false); }}>
            <svg viewBox="0 0 100 100" xmlns="http://www.w3.org/2000/svg" className="w-12 h-12 drop-shadow-[0_0_12px_rgba(0,255,65,0.4)] overflow-visible transition-transform duration-500 ease-in-out group-hover:scale-[1.15]">
              <defs>
                <mask id="cutMask">
                  <rect width="100" height="100" fill="white" />
                  <line x1="85" y1="15" x2="15" y2="85" stroke="black" strokeWidth="16" strokeLinecap="round" className="origin-center transition-all duration-300 ease-out group-hover:scale-x-125 group-hover:stroke-[24]" />
                </mask>
              </defs>
              <g mask="url(#cutMask)" className="origin-center transition-all duration-500 ease-out group-hover:opacity-75">
                <circle cx="50" cy="50" r="45" fill="none" stroke={resolvedTheme === 'light' ? '#0bc43a' : '#ffffff'} strokeWidth="6" />
                <path d="M30,50 a20,20 0 0,1 40,0" fill="none" stroke={resolvedTheme === 'light' ? '#000000' : '#ffffff'} strokeWidth="6" strokeLinecap="round" className="transition-transform duration-[600ms] ease-[cubic-bezier(0.34,1.56,0.64,1)] origin-bottom group-hover:-translate-y-3 group-hover:opacity-0" />
                <path d="M30,50 a20,20 0 0,0 40,0" fill="none" stroke={resolvedTheme === 'light' ? '#000000' : '#ffffff'} strokeWidth="4" strokeLinecap="round" strokeDasharray="2 6" className="transition-all duration-[600ms] ease-out opacity-0 group-hover:opacity-100 group-hover:translate-y-3" />
              </g>
              <line x1="85" y1="15" x2="15" y2="85" stroke="#ff3333" strokeWidth="8" strokeLinecap="round" className="origin-center transition-transform duration-[400ms] ease-[cubic-bezier(0.34,1.56,0.64,1)] group-hover:scale-[1.4]" />
            </svg>
          </div>
          <div className="text-center">
            <div className="text-[11px] font-black tracking-[0.3em] text-xmr-green">RIPLEY_TERMINAL</div>
            <div className="text-[9px] text-xmr-dim font-bold tracking-[0.2em] uppercase truncate max-w-[180px]" title={activeIdentity?.name || 'TACTICAL_UPLINK'}>
              {activeIdentity?.name || 'TACTICAL_UPLINK'}
            </div>
          </div>
        </div>

        {/* ─── Portfolio Card ─── */}
        {vault.accounts.length > 0 && (
          <div
            className="mx-3 mt-1 p-3 bg-gradient-to-br from-xmr-green/10 to-transparent border border-xmr-border/30 rounded-sm cursor-pointer hover:border-xmr-green/30 transition-all"
            style={{ WebkitAppRegion: 'no-drag' } as any}
            onClick={() => { setView('vault'); setMobileNavOpen(false); }}
          >
            <div className="text-[8px] font-bold uppercase tracking-[0.25em] text-xmr-dim mb-1">Total Portfolio</div>
            <div className="font-[var(--font-display)] text-base font-black text-xmr-green leading-tight">
              {vault.accounts.reduce((sum, a) => sum + parseFloat(a.balance || '0'), 0).toFixed(4)}
              <span className="text-[9px] text-xmr-dim font-normal ml-1">XMR</span>
            </div>
            <div className="text-[8px] text-xmr-dim/50 mt-0.5 uppercase tracking-wider">
              {vault.accounts.length} accounts
            </div>
          </div>
        )}

        {/* ─── Grouped Navigation ─── */}
        <nav className="flex-grow overflow-y-auto custom-scrollbar space-y-1 pb-2" style={{ WebkitAppRegion: 'no-drag' } as any}>
          <NavButton id="home" label="Dashboard" icon={Ghost} />
          <NavButton id="vault" label="Vault" icon={Shield} badge={isSyncing ? `${syncPercent.toFixed(1)}%` : null} />

          <NavGroup label="Exchange" groupKey="exchange">
            <NavButton id="exchange" label="Exchange" icon={ArrowDown} />
          </NavGroup>

          <NavGroup label="Tools" groupKey="tools">
            <NavButton id="agent" label="Agent" icon={Bot} />
            <NavButton id="settings" label="Settings" icon={Settings} />
            <NavButton id="vpn" label="VPN" icon={Network} />
          </NavGroup>
          <button
            type="button"
            onClick={() => { setShowFeedbackModal(true); setFeedbackText(''); setMobileNavOpen(false); }}
            className="w-full flex items-center gap-2.5 px-5 py-2.5 border-l-2 border-transparent text-xmr-dim hover:text-xmr-accent hover:bg-xmr-accent/5 transition-all cursor-pointer group"
          >
            <RefreshCw size={15} className="opacity-50 group-hover:opacity-100 group-hover:animate-spin-slow" />
            <span className="text-[10px] font-black uppercase tracking-[0.15em]">Feedback</span>
          </button>
        </nav>

        {/* ─── Compact Bottom Panel ─── */}
        <div className="px-4 py-3 border-t border-xmr-border/20 bg-xmr-green/[0.02] space-y-2" style={{ WebkitAppRegion: 'no-drag' } as any}>
          {/* Lock + Console row */}
          <div className="flex gap-1.5">
            <button onClick={lock} className="flex-grow flex items-center justify-center gap-1.5 py-2 bg-red-950/20 border border-red-900/50 text-red-500 hover:bg-red-500 hover:text-white transition-all cursor-pointer group uppercase text-[10px] font-black rounded-sm">
              <Lock size={12} className="group-hover:scale-110 transition-transform" /> LOCK
            </button>
            <button onClick={() => setShowConsole(!showConsole)} className={`px-2.5 py-2 border transition-all cursor-pointer rounded-sm ${showConsole ? 'border-xmr-green text-xmr-green bg-xmr-green/10' : 'border-xmr-border text-xmr-dim hover:border-xmr-green'}`}>
              <TerminalIcon size={12} />
            </button>
          </div>

          {/* Theme + Skin + Network in one compact grid */}
          <div className="grid grid-cols-4 gap-1.5">
            <button onClick={cycleTheme} className="flex flex-col items-center gap-0.5 py-1.5 rounded-sm border border-xmr-border/50 hover:bg-xmr-green/10 transition-all cursor-pointer text-xmr-green" title={`Theme: ${mode}`}>
              {mode === 'dark' ? <Moon size={12} /> : mode === 'light' ? <Sun size={12} /> : <Monitor size={12} />}
              <span className="text-[8px] font-black uppercase tracking-wide">{mode === 'system' ? 'SYS' : mode.substring(0, 4).toUpperCase()}</span>
            </button>
            <button onClick={cycleSkin} className="flex flex-col items-center gap-0.5 py-1.5 rounded-sm border border-xmr-border/50 hover:bg-xmr-green/10 transition-all cursor-pointer text-xmr-green" title={`Skin: ${skinLabel}`}>
              <span className="text-[10px]">◈</span>
              <span className="text-[8px] font-black uppercase tracking-wide">{skinLabel.substring(0, 4).toUpperCase()}</span>
            </button>
            {(() => {
              const bootstrapping = appConfig.routingMode !== 'clearnet' && torStatus?.status === 'bootstrapping';
              const label = appConfig.routingMode === 'clearnet'
                ? 'CLR'
                : bootstrapping
                  ? `${torStatus?.percent ?? 0}%`
                  : appConfig.routingMode === 'custom' ? 'PRXY' : 'TOR';
              const title = bootstrapping
                ? `Bootstrapping Tor… ${torStatus?.percent ?? 0}%`
                : appConfig.routingMode === 'clearnet' ? 'Clearnet'
                : appConfig.routingMode === 'custom' ? 'Custom proxy — change it in Settings' : 'Tor Only';
              return (
                <button onClick={toggleTor} className={`flex flex-col items-center gap-0.5 py-1.5 rounded-sm border cursor-pointer ${appConfig.routingMode !== 'clearnet' ? 'border-xmr-green/50 text-xmr-green' : 'border-xmr-accent/50 text-xmr-accent'}`} title={title}>
                  <Shield size={12} className={bootstrapping ? 'animate-pulse' : ''} />
                  <span className="text-[8px] font-black uppercase tracking-wide">{label}</span>
                </button>
              );
            })()}
            {(() => {
              const phase = String(vpnStatus?.phase ?? 'unknown');
              const egress = String(vpnStatus?.egress ?? 'unknown');
              const connected = phase === 'connected';
              const blocked = egress === 'blocked';
              const label = connected ? 'VPN' : blocked ? 'LOCK' : 'VPN';
              const title = connected ? 'VPN connected · open controls' : blocked ? 'VPN blocked · open controls' : 'VPN inactive · open controls';
              return (
                <button onClick={() => setView('vpn')} className={`flex flex-col items-center gap-0.5 py-1.5 rounded-sm border cursor-pointer ${connected ? 'border-xmr-green/50 text-xmr-green' : blocked ? 'border-yellow-500/50 text-yellow-400' : 'border-xmr-border/50 text-xmr-dim'}`} title={title}>
                  <Network size={12} className={connected ? 'animate-pulse' : ''} />
                  <span className="text-[8px] font-black uppercase tracking-wide">{label}</span>
                </button>
              );
            })()}
          </div>

          {/* Status row */}
          <div className="flex items-center justify-between text-[9px] font-bold uppercase tracking-wider text-xmr-dim">
            <span className="flex items-center gap-1">
              <div className={`w-1 h-1 rounded-full ${status === 'SYNCING' || status === 'READY' ? 'bg-xmr-accent animate-pulse' : 'bg-xmr-green'}`} />
              {status === 'SYNCING' || status === 'READY' ? `SYNC ${syncPercent ? syncPercent.toFixed(0) + '%' : ''}` : status}
            </span>
            <Uptime startTime={sessionStartTime} className="text-xmr-dim/80" />
          </div>
        </div>
      </aside>

      <div className="flex-grow flex flex-col min-w-0 bg-transparent relative z-10">
        <header className="h-14 flex items-center justify-between md:justify-end px-4 md:px-8 border-b border-xmr-border/20 bg-xmr-surface/80 backdrop-blur-md shrink-0 select-none" style={{ WebkitAppRegion: 'drag' } as any}>
          <button
            type="button"
            onClick={() => setMobileNavOpen(true)}
            aria-label="Open navigation menu"
            aria-expanded={mobileNavOpen}
            className="md:hidden p-2 -ml-1 border border-xmr-border/40 text-xmr-green hover:bg-xmr-green/10 transition-colors cursor-pointer"
            style={{ WebkitAppRegion: 'no-drag' } as any}
          >
            <Menu size={18} />
          </button>
          <div className="flex gap-3 md:gap-6 text-[10px] font-black uppercase tracking-[0.15em] md:tracking-[0.2em]" style={{ WebkitAppRegion: 'no-drag' } as any}>
            <span className="hidden sm:flex items-center gap-2 text-xmr-dim">SESSION: <Uptime startTime={sessionStartTime} className="text-xmr-green opacity-80 font-black" /></span>
            <span className="flex items-center gap-2 text-xmr-dim">XMR: <span className="text-xmr-accent font-black">${stats?.price.street || '---.--'}</span></span>
            <span className="flex items-center gap-2 text-xmr-dim">POOL: <span className={(stats?.network.mempool || 0) > 50 ? "text-orange-500" : "text-xmr-green"}>{stats?.network.mempool ?? '--'} TXs</span></span>
          </div>
        </header>

        <main className="flex-grow overflow-y-auto p-4 sm:p-6 md:p-10 custom-scrollbar relative transition-colors duration-300">
          <div className={`absolute top-0 left-0 w-full h-32 bg-gradient-to-b from-xmr-green/5 to-transparent pointer-events-none`}></div>

          {isInitializing ? (
            <div className="h-full flex flex-col items-center justify-center space-y-6 animate-in fade-in duration-500">
              <div className="relative">
                <Shield size={48} className="text-xmr-green animate-pulse" />
                <RefreshCw size={24} className="absolute -bottom-2 -right-2 text-xmr-accent animate-spin" />
              </div>
              <div className="text-center space-y-2">
                <h3 className="text-sm font-black uppercase tracking-[0.3em] text-xmr-green">Waking_Stealth_Engine</h3>
                <p className="text-[11px] text-xmr-dim uppercase tracking-widest leading-relaxed">
                  Decrypting vault keys and preparing Wasm runtime...<br />
                  <span className="opacity-50 italic">This may take a moment for large wallets.</span>
                </p>
              </div>
              <div className="w-48 h-1 bg-xmr-border/20 rounded-full overflow-hidden">
                <div className="h-full bg-xmr-green animate-progress-indeterminate"></div>
              </div>
            </div>
          ) : (
            <>
                {/* Update Banner */}
                {updateBanner?.show && (
                  <div className="mb-6 p-4 border border-xmr-accent/30 bg-xmr-accent/5 rounded-sm flex items-center justify-between animate-in slide-in-from-top-4 duration-500">
                    <div className="flex items-center gap-3">
                      <Zap size={16} className="text-xmr-accent animate-pulse" />
                      <div>
                        <div className="text-[10px] font-black uppercase text-xmr-accent tracking-widest">Update_Detected</div>
                        <div className="text-[10px] text-xmr-dim uppercase font-mono mt-0.5">Version {updateBanner.version} is available for deployment.</div>
                      </div>
                    </div>
                    <div className="flex items-center gap-3">
                      <button
                        onClick={() => window.api.openExternal(updateBanner.url)}
                        className="px-4 py-2 bg-xmr-accent text-xmr-base font-black text-[11px] uppercase hover:bg-white transition-all cursor-pointer flex items-center gap-2"
                      >
                        <Download size={12} /> Init_Download
                      </button>
                      <button
                        onClick={() => setUpdateBanner(prev => prev ? { ...prev, show: false } : null)}
                        className="p-2 text-xmr-dim hover:text-xmr-accent transition-colors cursor-pointer"
                      >
                        <X size={14} />
                      </button>
                    </div>
                  </div>
                )}

              <div className={view === 'home' ? 'block' : 'hidden'}><MemoHomeView setView={setView} stats={stats} loading={statsLoading} /></div>
              <div className={view === 'vault' ? 'block' : 'hidden'}><MemoVaultView setView={setView} vault={vault} handleBurn={handleBurn} appConfig={appConfig} /></div>
              <div className={view === 'exchange' ? 'block' : 'hidden'}><MemoExchangeView localXmrAddress={address} /></div>
              <div className={view === 'vpn' ? 'block' : 'hidden'}><MemoVpnView /></div>

              <div className={view === 'settings' ? 'block' : 'hidden'}><MemoSettingsView /></div>
              <div className={view === 'agent' ? 'block' : 'hidden'}><MemoAgentTab /></div>
            </>
          )}
        </main>

        {showConsole && (
          <>
            <div className="fixed inset-0 z-50 bg-black/5" onClick={() => setShowConsole(false)} />
            <div className={`absolute inset-x-0 bg-xmr-base/95 backdrop-blur-xl border-t border-xmr-green/30 z-[60] flex flex-col animate-in slide-in-from-bottom-4 duration-300 shadow-[0_-20px_50px_rgba(0,0,0,0.5)] select-text ${consoleMaximized ? 'top-10 bottom-8' : 'bottom-8 h-64'}`}>
              <div className="px-4 py-2 border-b border-xmr-green/10 flex justify-between items-center bg-xmr-green/5">
                <div className="flex items-center gap-2 text-[11px] font-black text-xmr-green uppercase tracking-widest"><TerminalIcon size={12} /> System_Log_Output</div>
                <div className="flex items-center gap-3">
                  <button
                    onClick={() => setConsoleTimestamps(t => !t)}
                    title={consoleTimestamps ? 'Hide timestamps' : 'Show timestamps'}
                    className={`flex items-center gap-1 text-[10px] uppercase font-black transition-all cursor-pointer ${consoleTimestamps ? 'text-xmr-green' : 'text-xmr-dim hover:text-xmr-green'}`}
                  >
                    <Clock size={13} /> Time
                  </button>
                  <button
                    onClick={copyConsoleLogs}
                    title="Copy log contents"
                    className={`flex items-center gap-1 text-[10px] uppercase font-black transition-all cursor-pointer ${consoleCopied ? 'text-xmr-green' : 'text-xmr-dim hover:text-xmr-green'}`}
                  >
                    {consoleCopied ? <Check size={13} /> : <Copy size={13} />}
                    {consoleCopied ? 'Copied' : 'Copy'}
                  </button>
                  <button
                    onClick={() => setConsoleMaximized(m => !m)}
                    title={consoleMaximized ? 'Restore' : 'Maximize'}
                    className="text-xmr-dim hover:text-xmr-green transition-all cursor-pointer"
                  >
                    {consoleMaximized ? <Minimize2 size={13} /> : <Maximize2 size={13} />}
                  </button>
                  <button onClick={() => setShowConsole(false)} title="Close" className="text-xmr-dim hover:text-xmr-green transition-all cursor-pointer"><X size={14} /></button>
                </div>
              </div>
              {/* Filter bar */}
              <div className="px-4 py-1.5 border-b border-xmr-green/10 flex items-center gap-2 bg-xmr-base/40">
                <Search size={12} className="text-xmr-dim shrink-0" />
                <input
                  type="text"
                  value={consoleFilter}
                  onChange={(e) => setConsoleFilter(e.target.value)}
                  placeholder="Filter logs… (e.g. spent, Detected, Scanned)"
                  className="flex-grow bg-transparent text-[11px] font-mono text-xmr-green placeholder:text-xmr-dim/50 outline-none"
                />
                {consoleFilter && (
                  <>
                    <span className="text-[10px] text-xmr-dim font-black uppercase shrink-0">
                      {logs.filter((l: any) => String(l.msg).toLowerCase().includes(consoleFilter.toLowerCase())).length} match
                    </span>
                    <button onClick={() => setConsoleFilter('')} title="Clear filter" className="text-xmr-dim hover:text-xmr-green transition-all cursor-pointer shrink-0"><X size={12} /></button>
                  </>
                )}
              </div>
              <div className="flex-grow overflow-y-auto p-4 font-mono text-[11px] space-y-1.5 custom-scrollbar">
                {logs.filter((log: any) => !consoleFilter.trim() || String(log.msg).toLowerCase().includes(consoleFilter.toLowerCase())).map((log, i) => (
                  <div key={i} className="flex gap-3 group">
                    {consoleTimestamps && (
                      <span className="text-xmr-dim opacity-60 shrink-0 tabular-nums">[{fmtLogTime(log.timestamp)}]</span>
                    )}
                    <span className={`break-all ${log.type === 'error' ? 'text-red-500 font-bold' :
                      log.type === 'success' ? 'text-xmr-green font-bold' :
                        log.type === 'process' ? 'text-xmr-accent' :
                          log.type === 'warning' ? 'text-orange-500' :
                            log.msg.includes('❌') || log.msg.includes('ERROR') ? 'text-red-500' :
                              log.msg.includes('✅') || log.msg.includes('SUCCESS') ? 'text-xmr-green' :
                                'text-xmr-green/70'
                      }`}>{'>'} {log.msg}</span>
                  </div>
                ))}
              </div>
            </div>
          </>
        )}

        <footer className="h-8 border-t border-xmr-border/10 px-3 md:px-8 flex justify-between items-center text-[10px] font-black text-xmr-dim uppercase tracking-widest shrink-0 bg-xmr-surface/80 backdrop-blur-md">
          <div className="flex items-center gap-3 md:gap-4 min-w-0">
            <button type="button" onClick={() => setShowConsole(!showConsole)} className={`flex items-center gap-1.5 transition-all cursor-pointer select-none ${showConsole ? 'text-xmr-green' : 'text-xmr-dim hover:text-xmr-green'}`}><TerminalIcon size={10} /><span className="font-mono font-black tracking-tighter">CONSOLE</span>{showConsole ? <ChevronDown size={10} /> : <ChevronUp size={10} />}</button>
            <span className="opacity-20">|</span>
            <div className="flex items-center gap-1 min-w-0">
              <span className="select-none">ID:</span>
              <AddressDisplay address={address} truncate length={12} className="text-xmr-dim" />
            </div>
          </div>
          <div className="flex gap-4 shrink-0 select-none">
            <span className="animate-pulse flex items-center gap-1">
              <div className={`w-1 h-1 rounded-full ${isSyncing ? 'bg-xmr-accent' : 'bg-xmr-green'}`}></div>
              {isSyncing ? 'Sync_In_Progress' : 'System_Operational'}
            </span>
            <span className="hidden sm:inline opacity-75">© 2026 kyc.rip // ripley_terminal_v{appVersion}</span>
          </div>
        </footer>
        {showFeedbackModal && (
          <div
            className="fixed inset-0 z-[100] flex items-center justify-center p-4 bg-black/80 backdrop-blur-sm animate-in fade-in duration-300"
            onClick={(e) => { if (e.target === e.currentTarget) setShowFeedbackModal(false); }}
          >
            <div
              role="dialog"
              aria-modal="true"
              aria-labelledby="feedback-modal-title"
              className="w-full max-w-[500px] mx-4 bg-xmr-base border border-xmr-accent/30 p-6 sm:p-8 shadow-2xl relative animate-in zoom-in-95 duration-300"
            >
              <button
                type="button"
                aria-label="Close feedback modal"
                onClick={() => setShowFeedbackModal(false)}
                className="absolute top-4 right-4 text-xmr-dim hover:text-xmr-accent transition-colors cursor-pointer"
              >
                <X size={20} />
              </button>

              <div className="flex items-center gap-3 mb-6">
                <RefreshCw size={24} className="text-xmr-accent" />
                <div>
                  <h2 id="feedback-modal-title" className="text-xl font-black uppercase tracking-tighter text-xmr-accent italic leading-none">Transmission_Input</h2>
                  <p className="text-[10px] text-xmr-dim uppercase font-black tracking-widest mt-1">Found a bug? Want a feature? Report it.</p>
                </div>
              </div>

              <textarea
                autoFocus
                aria-label="Feedback message"
                value={feedbackText}
                onChange={(e) => setFeedbackText(e.target.value)}
                placeholder="TYPE_YOUR_TACTICAL_FEEDBACK_HERE..."
                className="w-full h-40 bg-xmr-surface border border-xmr-border p-4 text-xs text-xmr-green font-black outline-none focus:border-xmr-accent transition-all resize-none custom-scrollbar"
              />

              <div className="mt-6 flex gap-4">
                <button
                  type="button"
                  onClick={() => {
                    const template = encodeURIComponent(`Hi @XBToshi, I have a feedback for Ripley Terminal:\n\n"${feedbackText}"\n\n#kycrip #privacy #RipleyTerminal`);
                    window.api.openExternal(`https://x.com/intent/tweet?text=${template}`);
                    setShowFeedbackModal(false);
                  }}
                  disabled={!feedbackText.trim()}
                  className="flex-grow py-4 bg-xmr-accent text-xmr-base font-black uppercase text-xs tracking-[0.2em] hover:bg-white transition-all disabled:opacity-50 flex items-center justify-center gap-2 cursor-pointer"
                >
                  <RefreshCw size={16} /> Submit_To_Uplink
                </button>
                <button
                  type="button"
                  onClick={() => setShowFeedbackModal(false)}
                  className="px-6 py-4 border border-xmr-border text-xmr-dim font-black uppercase text-xs tracking-widest hover:border-xmr-green hover:text-xmr-green transition-all cursor-pointer"
                >
                  Cancel
                </button>
              </div>
            </div>
          </div>
        )}
        <XMR402Modal />
      </div>
    </div>
  );
}

export default function App() {
  // A dedicated host-owned window created by `vpn_open_window`. Keeping this
  // branch outside VaultProvider/MainApp ensures it mounts no wallet, updater,
  // browser or identity UI. Its Tauri capability is independently restricted
  // to the structured VPN broker commands.
  if (new URLSearchParams(window.location.search).get('vpn-control') === '1') {
    return <VpnControlApp />;
  }
  return (
    <VaultProvider>
      <MainApp />
    </VaultProvider>
  );
}

function VpnControlApp() {
  // Apply the exact same mode, skin and contrast tokens as the main native
  // window. A trusted, allow-listed hint supplied by the ROS opener takes
  // precedence without overwriting the native renderer's own preference.
  const rawTheme = new URLSearchParams(window.location.search).get('theme');
  const theme = rawTheme === 'light' || rawTheme === 'dark' || rawTheme === 'system' ? rawTheme : undefined;
  useTheme(theme);
  return (
    <div className="h-screen overflow-hidden bg-xmr-base text-xmr-text transition-colors duration-300">
      <VpnView />
    </div>
  );
}
