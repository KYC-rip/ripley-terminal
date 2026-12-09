// Define standard types that match your main process models
export interface AppConfig {
  routingMode: 'tor' | 'clearnet' | 'custom';
  useSystemProxy: boolean;
  systemProxyAddress: string;
  network: 'mainnet' | 'stagenet' | 'testnet';
  customNodeAddress: string;
  show_scanlines?: boolean;
  auto_lock_minutes?: number;
  skin_background?: string;
  skin_opacity?: number;
  skin_style?: 'cover' | 'contain' | 'tile' | 'top-left';
  shortcuts?: {
    [action: string]: string;
  };
  hide_zero_balances?: boolean;
  include_prereleases?: boolean;
  sync_all_wallets?: boolean;
  fast_sync?: boolean;
  agent_config?: {
    enabled: boolean;
    apiKey: string;
    dailyLimit: string;
    totalLimit: string;
    selectedWalletId: string;
    selectedAccountIndex: number;
    accumulatedDailySpend: string;
    lastResetTimestamp: number;
    port: number;
  };
}

export interface EngineStatus {
  status: 'DISCONNECTED' | 'CONNECTING' | 'ONLINE' | 'ERROR' | 'SYNCING';
  node: string;
  nodeLabel: string;
  useTor: boolean;
  error?: string;
  isStagenet: boolean;
}

export interface VaultIdentity {
  id: string;
  name: string;
  created: number;
}

/** Native key material of the open wallet (hex, 64 chars each). `privateSpendKey`
 *  and `mnemonic` are null for watch-only vaults. `address` is the PRIMARY address. */
export interface WalletKeys {
  address: string;
  network: string;
  viewOnly: boolean;
  restoreHeight: number;
  publicSpendKey: string;
  publicViewKey: string;
  privateViewKey: string;
  privateSpendKey: string | null;
  mnemonic: string | null;
}

export interface WalletActionResponse {
  success: boolean;
  seed?: string;
  keys?: WalletKeys;
  address?: string;
  error?: string;
  isSoft?: boolean;
  snapshot?: {
    balance: number;
    height: number;
  };
}

/** Persisted wallet-session failure marker (goal #596, session_guard.rs — serde keeps
 *  the Rust snake_case field names). null/absent = no recorded failure. */
export interface WalletSessionFailure {
  failed_at: number;
  consecutive_failures: number;
  last_reason: string;
}

export interface IApi {
  // --- VPN (native host only; absent in the legacy Electron shell) ---
  vpnStatus?: () => Promise<Record<string, unknown>>;
  vpnProbeEndpoints?: (endpoints: string[]) => Promise<Array<number | null>>;
  vpnProbeExitIp?: () => Promise<{ ip: string; source?: string }>;
  vpnConnect?: (configText: string, profileName?: string) => Promise<Record<string, unknown>>;
  vpnDisconnect?: (restore: boolean) => Promise<Record<string, unknown>>;
  vpnSetKillswitch?: (on: boolean) => Promise<Record<string, unknown>>;
  vpnRecover?: () => Promise<Record<string, unknown>>;
  vpnSetDnsFilter?: (on: boolean) => Promise<Record<string, unknown>>;
  vpnCacheEndpoints?: (configs: string[]) => Promise<Record<string, unknown>>;
  vpnEmergencyRestore?: () => Promise<Record<string, unknown>>;
  vpnProfilesLoad?: () => Promise<{
    v: 1;
    selectedProfileId: string | null;
    profiles: import('./vpnProfiles').VpnProfile[];
  } | null>;
  vpnProfilesSave?: (store: {
    v: 1;
    selectedProfileId: string | null;
    profiles: import('./vpnProfiles').VpnProfile[];
  }) => Promise<void>;
  vpnProfilesClear?: () => Promise<void>;
  onVpnOpen?: (callback: () => void) => () => void;

  // --- Config & Settings ---
  getConfig: () => Promise<AppConfig>;
  saveConfigAndReload: (config: AppConfig) => Promise<{ success: boolean; error?: string }>;
  saveConfigOnly: (config: AppConfig) => Promise<{ success: boolean; error?: string }>;

  // --- Identity & Vault Management ---
  getIdentities: () => Promise<VaultIdentity[]>;
  detectLegacyWallets: () => Promise<{ id: string; name: string; est_restore_height: number }[]>;
  proxiedGet: (url: string) => Promise<string>;
  saveIdentities: (identities: VaultIdentity[]) => Promise<boolean>;
  getActiveIdentity: () => Promise<string>;
  setActiveIdentity: (id: string) => Promise<boolean>;
  renameIdentity: (id: string, name: string) => Promise<boolean>;
  deleteIdentityFiles: (id: string) => Promise<{ success: boolean; error?: string }>;

  // --- Onboarding (native host only; absent in the legacy Electron shell) ---
  inspectSeed?: (words: string) => Promise<import('./seedVerdict').SeedInspection>;
  importViewOnly?: (req: { name: string; password: string; address: string; viewKey: string; restoreHeight?: number | null }) => Promise<{ identityId: string; address: string; success: boolean }>;

  // --- Core Wallet Operations (Delegated to RPC) ---
  walletAction: (action: 'create' | 'open' | 'close' | 'hard-close' | 'label_account' | 'mnemonic' | 'keys', payload?: { name?: string; pwd?: string, seed?: string, height?: number, language?: string, account_index?: number, label?: string }) => Promise<WalletActionResponse>;

  // --- Wallet-session failure marker (native host only; absent in the legacy Electron shell) ---
  getWalletSessionFailure?: () => Promise<WalletSessionFailure | null>;
  recordWalletSessionFailure?: (reason: string) => Promise<WalletSessionFailure | null>;
  clearWalletSessionFailure?: () => Promise<void>;

  // --- Engine Telemetry ---
  getUplinkStatus: () => Promise<EngineStatus>;
  retryEngine: () => Promise<void>;

  // --- Event Listeners (Main -> Renderer) ---
  onEngineStatus: (callback: (status: EngineStatus) => void) => () => void;
  onCoreLog: (callback: (log: { source: string; level: 'info' | 'error'; message: string }) => void) => () => void;
  onTorStatus: (callback: (status: { status: 'bootstrapping' | 'connected' | 'error'; percent: number; message: string }) => void) => () => void;
  onWalletEvent: (callback: (event: { type: 'SYNC_UPDATE' | 'BALANCE_CHANGED'; payload: any }) => void) => () => void;
  onVaultShutdown: (callback: () => void) => () => void;
  onDeepLink: (callback: (url: string) => void) => () => void;

  // --- Shutdown Acknowledgment ---
  confirmShutdown: () => void;

  // --- Proxy RPC ---
  proxyRequest: (payload: { method: string; params: any }) => Promise<{ success: boolean; result?: any; error?: string }>;
  fetchPriceHistory: (pair: string) => Promise<{ success: boolean; points?: { time: number; value: number }[]; error?: string }>;

  verifyPassword: (identityId: string, password: string) => Promise<boolean>;

  // --- Vigil strike wallet + session persistence ---
  vigilSaveStrikeKey: (identityId: string, blob: { v: number; salt: string; iv: string; ct: string }) => Promise<{ success: boolean; error?: string }>;
  vigilGetStrikeKey: (identityId: string) => Promise<{ v: number; salt: string; iv: string; ct: string } | null>;
  vigilDeleteStrikeKey: (identityId: string) => Promise<{ success: boolean; error?: string }>;
  vigilArchiveStrikeKey: (identityId: string) => Promise<{ success: boolean; error?: string }>;
  vigilSaveSession: (identityId: string, session: object) => Promise<{ success: boolean; error?: string }>;
  vigilGetSession: (identityId: string) => Promise<Record<string, any> | null>;
  vigilClearSession: (identityId: string) => Promise<{ success: boolean; error?: string }>;

  // --- Network ---
  reselectNode: () => Promise<void>;

  // --- App Info & Updates ---
  getAppInfo: () => Promise<{ version: string; appDataPath: string; walletsPath: string; platform: NodeJS.Platform; isPackaged: boolean }>;
  openPath: (targetPath: string) => Promise<{ success: boolean; error?: string }>;
  openExternal: (url: string, options?: { width?: number; height?: number }) => Promise<{ success: boolean; error?: string }>;
  checkForUpdates: (include_prereleases: boolean) => Promise<{ success: boolean; hasUpdate?: boolean; latestVersion?: string; releaseUrl?: string; body?: string; publishedAt?: string; error?: string }>;
  selectBackgroundImage: () => Promise<{ success: boolean; data?: string; error?: string }>;
  saveGhostTrade: (txHash: string, tradeId: string) => Promise<{ success: boolean; error?: string }>;
  getGhostTrades: () => Promise<{ success: boolean; trades: any[]; error?: string }>;

  // XMR402 Payment Cache
  saveXmr402Payment: (nonce: string, txid: string, proof: string, amount: string, returnUrl?: string) => Promise<{ success: boolean; error?: string }>;
  getXmr402Payment: (nonce: string) => Promise<{ success: boolean; payment?: any; error?: string }>;
  getAllXmr402Payments: () => Promise<{ success: boolean; payments?: Record<string, any>; error?: string }>;

  updateAgentConfig: (config: any) => Promise<{ success: boolean; error?: string }>;
  onAgentActivity: (callback: (activity: any) => void) => () => void;
  onAgentPay402: (callback: (data: any) => void) => () => void;
  onXmr402Challenge: (callback: (url: string) => void) => () => void;
  authorizeXmr402: (id: string, password: string | null) => Promise<{ success: boolean; error?: string }>;
  clearCache: () => Promise<{ success: boolean; error?: string }>;
  sendXmr: (address: string, amountAtomic: string, accountIndex?: number) => Promise<{ success: boolean; txid?: string; error?: string }>;
  getTxProof: (txHash: string, address: string, message: string) => Promise<{ success: boolean; signature?: string; error?: string }>;
}

declare global {
  interface Window {
    api: IApi;
  }
}
