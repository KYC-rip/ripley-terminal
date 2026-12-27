import { useState, useEffect, useRef } from 'react';
import { Wallet, DollarSign, Send, Loader2, CheckCircle2, ChevronDown, ChevronUp, Coins, Copy, AlertTriangle, Info, ExternalLink } from 'lucide-react';
import { useVault } from '../../contexts/VaultContext';
import { useStats } from '../../hooks/useStats';
import { WalletService } from '../../services/walletService';
import { RpcClient } from '../../services/rpcClient';
import { confirmDialog } from '../../utils/confirmDialog';

interface ParsedDest {
  address: string;
  amount: number;
}

export type MoneroNetwork = 'mainnet' | 'stagenet' | 'testnet';

/**
 * First-character prefixes of each network's standard and subaddress (vendored
 * monero-address, src-tauri/vendor/monero-oxide/monero-oxide/wallet/address/src/lib.rs:169-183:
 * mainnet legacy 18 / subaddress 42 → '4' / '8', stagenet 24 / 36 → '5' / '7',
 * testnet 53 / 63 → '9' / 'B'). The old hardcoded /^[48]/ mainnet regex made
 * Multi-send reject every valid Testnet/Stagenet recipient before the backend
 * ever saw it (audit defect D1).
 */
const NETWORK_ADDRESS_PREFIX: Record<MoneroNetwork, RegExp> = {
  mainnet: /^[48]/,
  stagenet: /^[57]/,
  testnet: /^[9AB]/
};

export function isValidAddressForNetwork(address: string, network: MoneroNetwork): boolean {
  return NETWORK_ADDRESS_PREFIX[network] !== undefined
    ? NETWORK_ADDRESS_PREFIX[network].test(address)
    : NETWORK_ADDRESS_PREFIX.mainnet.test(address);
}

export function parseMultiSend(text: string, network: MoneroNetwork = 'mainnet'): { destinations: ParsedDest[]; errors: string[] } {
  const lines = text.split('\n').map((l) => l.trim()).filter(Boolean);
  const destinations: ParsedDest[] = [];
  const errors: string[] = [];
  lines.forEach((line, i) => {
    const parts = line.split(/[,\s]+/).filter(Boolean);
    if (parts.length < 2) {
      errors.push(`Line ${i + 1}: missing amount`);
      return;
    }
    const address = parts[0];
    const amount = parseFloat(parts[parts.length - 1]);
    if (!isValidAddressForNetwork(address, network)) {
      errors.push(`Line ${i + 1}: invalid XMR address`);
      return;
    }
    if (isNaN(amount) || amount <= 0) {
      errors.push(`Line ${i + 1}: invalid amount`);
      return;
    }
    destinations.push({ address, amount });
  });
  return { destinations, errors };
}

/**
 * USD (typed decimal string, up to 6 decimals, optional leading "$" or comma
 * decimal) → an exact XMR decimal string (12 dp) at the given USD-per-XMR
 * street price. Port of ripley-os src/os/wallet/webMonero/amounts.ts
 * usdToPiconero's BigInt micro-unit floor algorithm: both sides scale to
 * micro units and integer division truncates DOWN, so piconero =
 * floor(usd_scaled * 10^12 / price_scaled) with no float multiply and no ±1
 * drift (the old `(usd / streetPrice).toFixed(12)` float chain measured
 * off-by-1 on ~50% of price/USD pairs — audit fact 5090). Null on
 * unparseable/zero/negative input, a nonsensical price, or when the result
 * rounds below 1 piconero.
 */
export function usdToXmrString(usd: string, usdPerXmr: number): string | null {
  if (!Number.isFinite(usdPerXmr) || usdPerXmr <= 0) return null;
  const v = String(usd).trim().replace(/^\$/, '').replace(',', '.');
  const m = /^(\d{0,9})(?:\.(\d{0,6}))?$/.exec(v);
  if (!m || (!m[1] && !m[2])) return null;
  const micro = BigInt((m[1] || '0') + (m[2] || '').padEnd(6, '0'));   // USD × 10^6
  const priceMicro = BigInt(Math.round(usdPerXmr * 1_000_000));
  const piconero = (micro * 1_000_000_000_000n) / priceMicro;         // truncated down
  if (piconero <= 0n) return null;
  const whole = piconero / 1_000_000_000_000n;
  const frac = (piconero % 1_000_000_000_000n).toString().padStart(12, '0');
  return `${whole}.${frac}`;
}

interface DirectSendTabProps {
  initialAddress: string;
  sourceSubaddressIndex?: number;
  outputs: any[];
  contacts?: { name: string; address: string }[];
  onRequirePassword: (action: () => Promise<void>) => void;
  onClose: () => void;
}

export function DirectSendTab({
  initialAddress,
  sourceSubaddressIndex,
  outputs,
  contacts = [],
  onRequirePassword,
  onClose,
}: DirectSendTabProps) {
  const {
    sendXmr, sendMulti, getFeeEstimates, isSending, balance,
    selectedAccountIndex,
    deepLinkData, clearDeepLinkData
  } = useVault();

  const [sendMode, setSendMode] = useState<'single' | 'multi'>('single');
  const [destAddr, setDestAddr] = useState(initialAddress);
  const [showContacts, setShowContacts] = useState(false);
  const [contactSearch, setContactSearch] = useState('');
  const [sendAmount, setSendAmount] = useState('');
  const [multiText, setMultiText] = useState('');
  const [isBanned, setIsBanned] = useState(false);
  const [directSent, setDirectSent] = useState(false);
  const [directTxHash, setDirectTxHash] = useState('');
  const [sendError, setSendError] = useState<string | null>(null);
  const [priority, setPriority] = useState(0); // 0 = AUTO (Normal x4)
  const [feeEstimates, setFeeEstimates] = useState<Record<number, string>>({});
  const { stats } = useStats();

  // --- USD amount entry ---
  // Same street price the fee estimates and the "≈ $X USD" label use
  // (stats.price.street). Typed dollars are converted to XMR at that price;
  // sendAmount always stays the source of truth in XMR (RpcClient.toAtomic
  // floors to piconero), the USD text is only the input mirror while the
  // USD unit is selected.
  const [amountUnit, setAmountUnit] = useState<'XMR' | 'USD'>('XMR');
  const [usdInput, setUsdInput] = useState('');
  const streetPrice = (() => {
    const p = parseFloat((stats?.price?.street || '0').replace(/[$,]/g, ''));
    return isFinite(p) && p > 0 ? p : 0;
  })();

  // --- Chain network (drives the address-prefix gate: parseMultiSend D1 and
  // the xmr.bio handle classifier D2 must only accept the network's own
  // prefixes). A network switch relocks and remounts the vault UI, so loading
  // at mount is enough; the default is mainnet until the config answers.
  const [chainNetwork, setChainNetwork] = useState<MoneroNetwork>('mainnet');
  useEffect(() => {
    let alive = true;
    window.api.getConfig()
      .then((cfg: any) => {
        if (!alive) return;
        const n = cfg?.network;
        setChainNetwork(n === 'stagenet' || n === 'testnet' ? n : 'mainnet');
      })
      .catch(() => { /* keep mainnet default */ });
    return () => { alive = false; };
  }, []);

  // --- Coin Control ---
  const [showCoinControl, setShowCoinControl] = useState(sourceSubaddressIndex !== undefined);
  const [selectedOutputs, setSelectedOutputs] = useState<Set<string>>(new Set());
  const availableOutputs = outputs.filter((o: any) => o.isUnlocked);

  // --- xmr.bio Resolver ---
  const [bioProfile, setBioProfile] = useState<any>(null);
  const [isResolvingBio, setIsResolvingBio] = useState(false);
  const [bioError, setBioError] = useState('');
  const resolveBioRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    if (sendMode !== 'single') {
      setBioProfile(null);
      setBioError('');
      return;
    }

    const val = destAddr.trim();
    // D2 fix: the old mainnet-only /^[48]/ test misclassified short
    // stagenet/testnet address strings as xmr.bio handles; gate on the
    // current network's own address prefixes instead.
    if (val.length > 0 && val.length < 50 && !val.includes(' ') && !isValidAddressForNetwork(val, chainNetwork)) {
      if (resolveBioRef.current) clearTimeout(resolveBioRef.current);

      setIsResolvingBio(true);
      setBioError('');
      setBioProfile(null);

      const handle = val.startsWith('@') ? val.substring(1) : val;

      resolveBioRef.current = setTimeout(async () => {
        try {
          // Routed through the uplink so resolving an @handle doesn't leak the
          // user's IP (or who they're paying) to xmr.bio over clearnet.
          const body = await window.api.proxiedGet(`https://api.xmr.bio/${handle}`);
          const data = JSON.parse(body);
          if (data && data.address) {
            setBioProfile(data);
          } else {
            setBioError('No address found for this user.');
          }
        } catch (e) {
          setBioError('User not found on xmr.bio');
        } finally {
          setIsResolvingBio(false);
        }
      }, 600);
    } else {
      setBioProfile(null);
      setBioError('');
      setIsResolvingBio(false);
      if (resolveBioRef.current) clearTimeout(resolveBioRef.current);
    }
  }, [destAddr, sendMode, chainNetwork]);

  // 🔗 Consume Deep Link Data
  useEffect(() => {
    if (deepLinkData) {
      if (deepLinkData.address) setDestAddr(deepLinkData.address);
      if (deepLinkData.amount) setSendAmount(deepLinkData.amount);
      // Switch to single mode for standard monero: links
      setSendMode('single');
      clearDeepLinkData();
    }
  }, [deepLinkData, clearDeepLinkData]);

  // Ban check — routed through the uplink so the payee address isn't sent to a
  // clearnet server (which would reveal who you're paying) while on Tor.
  useEffect(() => {
    if (sendMode === 'single' && destAddr.length > 30) {
      window.api.proxiedGet(`https://api.kyc.rip/v1/tools/ban-list?address=${destAddr}`)
        .then((body: string) => { const data = JSON.parse(body); setIsBanned(data.results && data.results.length > 0); })
        .catch(() => setIsBanned(false));
    } else setIsBanned(false);
  }, [destAddr, sendMode]);

  const parsed = sendMode === 'multi' ? parseMultiSend(multiText, chainNetwork) : { destinations: [], errors: [] };
  const multiTotal = parsed.destinations.reduce((sum, d) => sum + d.amount, 0);

  const toggleOutput = (keyImage: string) => {
    setSelectedOutputs((prev) => {
      const next = new Set(prev);
      next.has(keyImage) ? next.delete(keyImage) : next.add(keyImage);
      return next;
    });
  };

  const isFetchingFees = useRef(false);
  useEffect(() => {
    let timer: NodeJS.Timeout;
    const fetchFees = async () => {
      if (isFetchingFees.current) return;
      isFetchingFees.current = true;
      try {
        const result = await getFeeEstimates();
        if (result && result.fees) {
          const mapped: Record<number, string> = {
            1: result.fees[0],
            0: result.fees[1],
            2: result.fees[1],
            3: result.fees[2],
            4: result.fees[3]
          };
          setFeeEstimates(mapped);
        }
      } catch (e) {
        console.warn('[DirectSend] Fee estimate failed:', e);
      } finally {
        isFetchingFees.current = false;
        timer = setTimeout(fetchFees, 10000);
      }
    };
    fetchFees();
    return () => clearTimeout(timer);
  }, [getFeeEstimates]);

  const selectedTotal = availableOutputs
    .filter((o: any) => selectedOutputs.has(o.keyImage))
    .reduce((sum: number, o: any) => sum + parseFloat(o.amount || '0'), 0);

  const handleExecute = () => {
    setSendError(null);
    if (sendMode === 'single') {
      const amount = parseFloat(sendAmount);
      if (!destAddr || isNaN(amount) || amount <= 0 || isBanned) return;

      // 🛡️ PROACTIVE BALANCE CHECK
      const unlocked = parseFloat(balance.unlocked);
      if (amount > unlocked) {
        setSendError(`INSUFFICIENT_FUNDS: Unlocked balance is ${balance.unlocked} XMR, but you requested ${amount} XMR.`);
        return;
      }

      onRequirePassword(async () => {
        try {
          const subIndices =
            selectedOutputs.size > 0 && sourceSubaddressIndex !== undefined ? [sourceSubaddressIndex] : undefined;

          let txHash: string | undefined;
          if (subIndices) {
            txHash = await sendMulti([{ address: destAddr, amount }], subIndices, priority);
          } else {
            txHash = await sendXmr(destAddr, amount, selectedAccountIndex, priority);
          }

          if (txHash) {
            setDirectTxHash(txHash);
            setDirectSent(true);
          }
        } catch (err: any) {
          setSendError(`DISPATCH_ERROR: ${err?.message || 'Transaction failed'}`);
        }
      });
    } else {
      if (parsed.destinations.length === 0 || parsed.errors.length > 0) return;

      // 🛡️ PROACTIVE BALANCE CHECK (MULTI)
      const unlocked = parseFloat(balance.unlocked);
      if (multiTotal > unlocked) {
        setSendError(`INSUFFICIENT_FUNDS: Total amount ${multiTotal.toFixed(6)} XMR exceeds unlocked balance ${balance.unlocked} XMR.`);
        return;
      }

      onRequirePassword(async () => {
        try {
          const subIndices = sourceSubaddressIndex !== undefined ? [sourceSubaddressIndex] : undefined;
          const txHash = await sendMulti(parsed.destinations, subIndices, priority);
          if (txHash) {
            setDirectTxHash(txHash);
            setDirectSent(true);
          }
        } catch (err: any) {
          setSendError(`DISPATCH_ERROR: ${err?.message || 'Transaction failed'}`);
        }
      });
    }
  };

  const handleSweepAll = async () => {
    setSendError(null);
    if (!destAddr || isBanned) return;
    const unlocked = parseFloat(balance.unlocked);
    if (unlocked <= 0) {
      setSendError("No unlocked funds to sweep.");
      return;
    }

    const ok = await confirmDialog(
      `SWEEP_ALL: This will extinguish ALL funds (~${unlocked.toFixed(6)} XMR) from Account #${selectedAccountIndex} and send them to ${destAddr}. Proceed?`,
      { title: '⚠️ SWEEP ALL FUNDS', kind: 'warning' }
    );
    if (!ok) {
      return;
    }

    onRequirePassword(async () => {
      try {
        const txHashList = await WalletService.sweepAll(destAddr, selectedAccountIndex, priority);
        if (txHashList && txHashList.length > 0) {
          setDirectTxHash(txHashList[0]);
          setDirectSent(true);
        } else {
          throw new Error("No transaction hash returned from sweep.");
        }
      } catch (err: any) {
        setSendError(`SWEEP_ERROR: ${err.message}`);
      }
    });
  };

  if (directSent) {
    return (
      <div role="status" aria-live="polite" className="py-12 flex flex-col items-center gap-4 text-center">
        <CheckCircle2 size={48} className="text-xmr-green" />
        <div className="text-sm uppercase text-xmr-green font-black">Transaction Dispatched</div>

        {directTxHash && (
          <div className="space-y-3 flex flex-col items-center">
            <div className="bg-black/20 p-3 border border-xmr-border/30 flex items-center gap-3">
              <div className="text-[11px] font-mono text-xmr-green break-all max-w-[280px] select-text">
                {directTxHash}
              </div>
              <button
                onClick={() => {
                  navigator.clipboard.writeText(directTxHash);
                  // alert could be replaced with a toast but we'll stick to a simple copy for now
                }}
                className="text-xmr-dim hover:text-xmr-green transition-colors cursor-pointer"
                title="Copy TXID"
              >
                <Copy size={16} />
              </button>
            </div>
          </div>
        )}

        {sendMode === 'multi' && (
          <div className="text-[11px] text-xmr-dim">
            {parsed.destinations.length} recipients • {multiTotal.toFixed(4)} XMR total
          </div>
        )}

        <button
          onClick={onClose}
          className="mt-4 px-8 py-2.5 bg-xmr-green text-xmr-base text-xs font-black uppercase tracking-widest cursor-pointer hover:bg-xmr-green/80 transition-all"
        >
          Close
        </button>
      </div>
    );
  }

  return (
    <div className="space-y-4">
      {/* Mode Toggle */}
      <div className="flex gap-2">
        {(['single', 'multi'] as const).map((m) => (
          <button
            key={m}
            onClick={() => setSendMode(m)}
            className={`flex-1 py-1.5 text-xs font-black uppercase tracking-widest border transition-all cursor-pointer ${
              sendMode === m
                ? 'border-xmr-accent text-xmr-accent bg-xmr-accent/5'
                : 'border-xmr-border text-xmr-dim hover:border-xmr-accent/50'
            }`}
          >
            {m === 'single' ? 'Single Send' : 'Multi-Send'}
          </button>
        ))}
      </div>

      {sendMode === 'single' ? (
        <>
          <div className="space-y-1.5">
            <div className="flex justify-between items-center">
              <label className="text-[11px] text-xmr-dim uppercase tracking-widest flex items-center gap-1.5">
                <Wallet size={10} /> Destination
                {isResolvingBio && <Loader2 size={10} className="animate-spin text-xmr-accent ml-1" />}
              </label>
              <div className="flex items-center gap-2">
                {isBanned && <span className="text-xs text-xmr-error animate-pulse uppercase">Intercepted</span>}
                {contacts.length > 0 && (
                  <button
                    type="button"
                    onClick={() => setShowContacts(v => !v)}
                    className="text-[10px] font-black uppercase tracking-widest text-xmr-accent hover:text-xmr-green transition-colors cursor-pointer flex items-center gap-1"
                  >
                    Contacts <ChevronDown size={10} className={`transition-transform ${showContacts ? 'rotate-180' : ''}`} />
                  </button>
                )}
              </div>
            </div>
            <input
              type="text"
              value={destAddr}
              onChange={(e) => setDestAddr(e.target.value)}
              placeholder="4... / 8... / @xbtoshi"
              className={`w-full bg-xmr-base border p-3 text-xs text-xmr-green focus:border-xmr-accent outline-none transition-colors ${
                isBanned ? 'border-xmr-error' : 'border-xmr-border'
              }`}
            />

            {/* Contact picker — fill the destination from the address book.
                Searchable so it scales to a large address book without a drawer. */}
            {showContacts && contacts.length > 0 && (() => {
              const q = contactSearch.trim().toLowerCase();
              const filtered = q
                ? contacts.filter(c => c.name.toLowerCase().includes(q) || c.address.toLowerCase().includes(q))
                : contacts;
              return (
                <div className="mt-1 border border-xmr-border/40 bg-xmr-surface/50 animate-in fade-in slide-in-from-top-1">
                  {contacts.length > 6 && (
                    <input
                      autoFocus
                      value={contactSearch}
                      onChange={(e) => setContactSearch(e.target.value)}
                      placeholder="Search contacts…"
                      className="w-full bg-xmr-base border-b border-xmr-border/40 px-3 py-2 text-[11px] text-xmr-green placeholder:text-xmr-dim/40 focus:outline-none"
                    />
                  )}
                  <div className="max-h-44 overflow-y-auto divide-y divide-xmr-border/20">
                    {filtered.length === 0 ? (
                      <div className="px-3 py-3 text-[10px] text-xmr-dim/60 uppercase tracking-widest text-center">No matches</div>
                    ) : filtered.map((c, i) => (
                      <button
                        key={i}
                        type="button"
                        onClick={() => { setDestAddr(c.address); setShowContacts(false); setContactSearch(''); }}
                        className="w-full flex flex-col items-start px-3 py-2 hover:bg-xmr-green/10 transition-colors cursor-pointer text-left"
                      >
                        <span className="text-xs font-black text-xmr-green uppercase">{c.name}</span>
                        <code className="text-[10px] opacity-40 truncate w-full">{c.address}</code>
                      </button>
                    ))}
                  </div>
                </div>
              );
            })()}

            {/* xmr.bio Profile Card */}
            {bioProfile && (
              <div className="mt-2 p-3 border border-xmr-green/30 bg-xmr-green/5 flex flex-col gap-3 animate-in fade-in slide-in-from-top-2">
                <div className="flex justify-between items-start">
                  <div className="flex items-center gap-3">
                    {bioProfile.avatar && (
                      <img
                        src={bioProfile.avatar}
                        alt="Avatar"
                        className="w-10 h-10 rounded-sm bg-black object-cover border border-xmr-green/30"
                      />
                    )}
                    <div>
                      <div className="text-xs font-black text-xmr-green flex items-center gap-2">
                        {bioProfile.display_name}
                      </div>
                      <div className="text-[10px] text-xmr-dim uppercase font-mono tracking-widest">
                        @{bioProfile.handle}
                      </div>
                    </div>
                  </div>
                  <button
                    onClick={() => {
                      setDestAddr(bioProfile.address);
                      setBioProfile(null);
                    }}
                    className="px-3 py-1.5 bg-xmr-green text-xmr-base text-[10px] font-black uppercase hover:bg-xmr-green/80 transition-colors cursor-pointer"
                  >
                    Use_Address
                  </button>
                </div>
                {bioProfile.bio && (
                  <div className="text-[10px] text-xmr-green/80 italic font-mono border-l-2 border-xmr-green/50 pl-2 leading-relaxed">
                    {bioProfile.bio}
                  </div>
                )}
              </div>
            )}
          </div>
          <div className="space-y-1.5">
            <div className="flex justify-between items-center">
              <label className="text-[11px] text-xmr-dim uppercase tracking-widest flex items-center gap-1.5">
                <DollarSign size={10} /> Amount ({amountUnit})
              </label>
              <div className="flex items-center gap-2">
                <div className="flex rounded-sm border border-xmr-border/50 overflow-hidden">
                  {(['XMR', 'USD'] as const).map((unit) => (
                    <button
                      key={unit}
                      onClick={() => {
                        if (unit === amountUnit) return;
                        if (unit === 'USD') {
                          // XMR → USD: mirror the current XMR amount into the dollar field.
                          const amt = parseFloat(sendAmount);
                          setUsdInput(isFinite(amt) && amt > 0 && streetPrice > 0 ? (amt * streetPrice).toFixed(2) : '');
                        } else {
                          // USD → XMR: exact BigInt micro-unit floor conversion
                          // (port of ripley-os usdToPiconero; 12 dp = piconero-exact).
                          setSendAmount(usdToXmrString(usdInput, streetPrice) ?? '');
                        }
                        setAmountUnit(unit);
                      }}
                      className={`px-2 py-0.5 text-[9px] font-black uppercase transition-all cursor-pointer ${
                        amountUnit === unit
                          ? 'bg-xmr-accent text-xmr-base'
                          : 'text-xmr-dim hover:text-xmr-green hover:bg-xmr-green/5'
                      }`}
                    >
                      {unit}
                    </button>
                  ))}
                </div>
                <div className="text-[10px] font-black text-xmr-green/60 uppercase tracking-widest">
                  Unlocked: {balance.unlocked} XMR
                </div>
              </div>
            </div>
            <div className="relative group">
              <input
                type="number"
                min="0"
                value={amountUnit === 'USD' ? usdInput : sendAmount}
                onChange={(e) => {
                  const val = e.target.value;
                  if (parseFloat(val) < 0) return;
                  if (amountUnit === 'USD') {
                    setUsdInput(val);
                    // Exact fill: usdToXmrString floors with BigInt integer math
                    // (never float), yielding the 12-dp decimal string that
                    // RpcClient.toAtomic parses piconero-exactly when building
                    // the tx — review value ≡ sent value.
                    setSendAmount(usdToXmrString(val, streetPrice) ?? '');
                  } else {
                    setSendAmount(val);
                  }
                }}
                placeholder="0.00"
                className="w-full bg-xmr-base border border-xmr-border p-3 text-2xl font-black text-xmr-accent focus:border-xmr-accent outline-none pr-24"
              />
              <div className="absolute right-2 top-1/2 -translate-y-1/2 flex gap-1">
                <button
                  onClick={handleSweepAll}
                  className="px-2 py-1 bg-xmr-green/10 text-xmr-green text-[9px] font-black uppercase border border-xmr-green/30 hover:bg-xmr-green hover:text-xmr-base transition-all cursor-pointer"
                >
                  Sweep_All
                </button>
              </div>
            </div>

            {/* Live USD equivalent of the entered amount (same street price the fee uses);
                in USD mode the dollars are what was typed, so warn only when the feed
                that should convert them is missing. */}
            {(() => {
              if (amountUnit === 'USD') {
                if (!streetPrice) {
                  return (
                    <div className="mt-1 text-[11px] text-xmr-error font-mono">
                      ⚠ No price feed — USD cannot be converted yet
                    </div>
                  );
                }
                if (!sendAmount) return null;
                return (
                  <div className="mt-1 text-[11px] text-xmr-dim font-mono">
                    ≈ {RpcClient.formatXmr(RpcClient.toAtomic(sendAmount))} XMR (1 XMR ≈ ${streetPrice.toFixed(2)})
                  </div>
                );
              }
              const amt = parseFloat(sendAmount);
              if (!isFinite(amt) || amt <= 0 || !streetPrice) return null;
              return (
                <div className="mt-1 text-[11px] text-xmr-dim font-mono">
                  ≈ ${(amt * streetPrice).toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 })} USD
                </div>
              );
            })()}

            {/* Percentage Slider / Quick Select */}
            <div className="grid grid-cols-4 gap-1 mt-2">
              {[25, 50, 75, 100].map(pct => (
                <button
                  key={pct}
                  onClick={() => {
                    const unlocked = parseFloat(balance.unlocked);
                    if (unlocked > 0) {
                      // For 100% selection in the UI, we subtract a small fee buffer 
                      // but ensure it never goes below zero.
                      // Note: Users should use the 'Sweep_All' button for percision.
                      const xmr = pct === 100 ? Math.max(0, unlocked - 0.0001) : unlocked * (pct / 100);
                      setSendAmount(xmr.toFixed(6));
                      // Keep the USD input mirror in sync while USD mode is active.
                      if (streetPrice > 0) setUsdInput((xmr * streetPrice).toFixed(2));
                    }
                  }}
                  className="py-1.5 bg-xmr-surface/50 border border-xmr-border/30 text-[9px] text-xmr-dim font-black uppercase hover:border-xmr-accent hover:text-xmr-accent transition-all cursor-pointer"
                >
                  {pct}%
                </button>
              ))}
            </div>
          </div>
        </>
      ) : (
        <div className="space-y-1.5">
          <label className="text-[11px] text-xmr-dim uppercase tracking-widest flex items-center gap-1.5">
            <Send size={10} /> Recipients (address, amount per line)
          </label>
          <textarea
            value={multiText}
            onChange={(e) => setMultiText(e.target.value)}
            placeholder={'4...address1, 0.5\n8...address2, 1.2\n4...address3, 0.05'}
            rows={5}
            className="w-full bg-xmr-base border border-xmr-border p-3 text-xs text-xmr-green focus:border-xmr-accent outline-none font-mono resize-y"
          />
          {parsed.destinations.length > 0 && (
            <div className="flex justify-between text-xs uppercase">
              <span className="text-xmr-green">{parsed.destinations.length} recipient(s)</span>
              <span className="text-xmr-accent">Total: {multiTotal.toFixed(6)} XMR</span>
            </div>
          )}
          {parsed.errors.length > 0 && (
            <div className="text-xs text-xmr-error space-y-0.5">
              {parsed.errors.map((e, i) => (
                <div key={i}>{e}</div>
              ))}
            </div>
          )}
        </div>
      )}

      {/* ── Fee Priority Selection (CakeWallet Style) ── */}
      <div className="space-y-2">
        <label className="text-[11px] text-xmr-dim uppercase tracking-widest flex items-center gap-1.5 px-1">
          <Coins size={10} /> Network_Fee_Priority
        </label>
        <div className="grid grid-cols-5 gap-1 bg-xmr-surface/30 p-1 border border-xmr-border/30 rounded-sm">
          {[
            { label: 'Slow', val: 1 },
            { label: 'Auto', val: 0 },
            { label: 'Med', val: 2 },
            { label: 'Fast', val: 3 },
            { label: 'Urgent', val: 4 }
          ].map((lvl) => {
            const xmrFee = feeEstimates[lvl.val];
            const streetPriceStr = stats?.price?.street || '0';
            const streetPrice = parseFloat(streetPriceStr.replace(/[$,]/g, ''));
            // get_fee_estimate is per-byte. Average tx is ~3000 bytes.
            const usdFee = xmrFee && streetPrice ? (parseFloat(xmrFee) * streetPrice * 3000).toFixed(4) : null;

            return (
              <button
                key={lvl.val}
                onClick={() => setPriority(lvl.val)}
                className={`h-[42px] px-1 flex flex-col items-center justify-center transition-all cursor-pointer rounded-sm ${priority === lvl.val
                  ? 'bg-xmr-accent text-xmr-base'
                  : 'text-xmr-dim hover:text-xmr-green hover:bg-xmr-green/5'
                  }`}
              >
                <span className="text-[10px] font-black uppercase">{lvl.label}</span>
                {usdFee && (
                  <span className={`text-[10px] font-mono mt-0.5 font-bold ${priority === lvl.val ? 'text-xmr-base' : 'text-xmr-green/80'}`}>
                    ${usdFee}
                  </span>
                )}
              </button>
            );
          })}
        </div>
      </div>

      {/* ── Advanced Coin Control ── */}
      <div className="border border-xmr-border/30 rounded-sm overflow-hidden">
        <button
          onClick={() => setShowCoinControl(!showCoinControl)}
          className="w-full flex items-center justify-between px-3 py-2 text-xs text-xmr-dim uppercase tracking-widest hover:bg-xmr-green/5 transition-colors cursor-pointer"
        >
          <span className="flex items-center gap-1.5">
            <Coins size={10} /> Coin Control {selectedOutputs.size > 0 && `(${selectedOutputs.size} selected)`}
          </span>
          {showCoinControl ? <ChevronUp size={10} /> : <ChevronDown size={10} />}
        </button>
        {showCoinControl && (
          <div className="border-t border-xmr-border/20 max-h-[150px] overflow-y-auto custom-scrollbar">
            {availableOutputs.length === 0 ? (
              <div className="px-3 py-4 text-xs text-xmr-dim text-center uppercase">
                No unlocked outputs available
              </div>
            ) : (
              <table className="w-full text-xs">
                <tbody>
                  {availableOutputs.map((o: any, i: number) => (
                    <tr
                      key={i}
                      onClick={() => toggleOutput(o.keyImage)}
                      className={`cursor-pointer transition-colors ${
                        selectedOutputs.has(o.keyImage) ? 'bg-xmr-accent/10' : 'hover:bg-xmr-green/5'
                      }`}
                    >
                      <td className="px-3 py-1.5 w-6">
                        <div
                          className={`w-3 h-3 border rounded-sm flex items-center justify-center ${
                            selectedOutputs.has(o.keyImage)
                              ? 'bg-xmr-accent border-xmr-accent'
                              : 'border-xmr-border'
                          }`}
                        >
                          {selectedOutputs.has(o.keyImage) && <CheckCircle2 size={8} className="text-xmr-base" />}
                        </div>
                      </td>
                      <td className="px-1 py-1.5 text-xmr-green font-black">{o.amount} XMR</td>
                      <td className="px-1 py-1.5 text-xmr-dim font-mono opacity-40">
                        {o.keyImage?.substring(0, 16)}...
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
            {selectedOutputs.size > 0 && (
              <div className="px-3 py-1.5 border-t border-xmr-border/20 text-xs flex justify-between text-xmr-accent uppercase">
                <span>Selected: {selectedOutputs.size} coins</span>
                <span>{selectedTotal.toFixed(6)} XMR</span>
              </div>
            )}
          </div>
        )}
      </div>

      <div className="flex justify-end pt-2">
        <a
          href="#"
          onClick={(e) => {
            e.preventDefault();
            window.api.openExternal('https://xmr.bio');
          }}
          className="text-[10px] text-xmr-dim hover:text-xmr-green underline transition-colors font-black tracking-widest"
        >
          CLAIM_XMR_BIO_PAGE
        </a>
      </div>

      {/* ── Pre-confirm review (single send): recipient, XMR amount, USD value ── */}
      {sendMode === 'single' && (() => {
        const amt = parseFloat(sendAmount);
        if (!destAddr || !isFinite(amt) || amt <= 0) return null;
        return (
          <div className="border border-xmr-accent/30 bg-xmr-accent/5 rounded-sm p-3 space-y-1.5 mt-2">
            <div className="text-[10px] font-black uppercase tracking-widest text-xmr-accent flex items-center gap-1.5">
              <Info size={10} /> Review_Dispatch
            </div>
            <div className="flex justify-between items-center text-xs font-mono gap-2">
              <span className="text-xmr-dim uppercase shrink-0">To</span>
              <span className="text-xmr-green truncate">{destAddr.slice(0, 14)}…{destAddr.slice(-10)}</span>
            </div>
            <div className="flex justify-between items-center text-xs font-mono gap-2">
              <span className="text-xmr-dim uppercase shrink-0">Amount</span>
              {/* SAME helper on the SAME source string as the send path:
                  RpcClient.toAtomic parses this exact 12-dp decimal (BigInt,
                  no float), and WalletService.sendTransaction runs the identical
                  toAtomic on parseFloat(sendAmount) — review value ≡ sent value. */}
              <span className="text-xmr-green">{RpcClient.formatXmr(RpcClient.toAtomic(sendAmount))} XMR</span>
            </div>
            {streetPrice > 0 && (
              <div className="flex justify-between items-center text-xs font-mono gap-2">
                <span className="text-xmr-dim uppercase shrink-0">Value</span>
                <span className="text-xmr-accent">
                  ≈ ${(amt * streetPrice).toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 })} USD
                </span>
              </div>
            )}
          </div>
        );
      })()}

      <div role="alert" aria-live="polite">
        {sendError && (
          <div className="border border-xmr-error/40 bg-xmr-error/10 p-3 rounded-sm flex items-start gap-2 text-xs text-xmr-error font-black uppercase">
            <AlertTriangle size={14} className="shrink-0 mt-0.5" />
            <span className="break-words">{sendError}</span>
          </div>
        )}
      </div>

      <button
        type="button"
        disabled={
          isSending ||
          (sendMode === 'single'
            ? isBanned || !destAddr || !sendAmount
            : parsed.destinations.length === 0 || parsed.errors.length > 0)
        }
        onClick={handleExecute}
        className={`w-full py-4 font-black uppercase tracking-[0.3em] transition-all flex items-center justify-center gap-3 mt-2 cursor-pointer ${
          isBanned && sendMode === 'single'
            ? 'bg-xmr-error/10 text-xmr-error cursor-not-allowed'
            : 'bg-xmr-accent text-xmr-base hover:bg-xmr-green hover:text-xmr-base disabled:opacity-50 disabled:cursor-not-allowed'
        }`}
      >
        <Send size={18} />
        {isSending
          ? 'Dispatching...'
          : isBanned && sendMode === 'single'
          ? 'Mission_Aborted'
          : sendMode === 'multi'
          ? `Dispatch ${parsed.destinations.length} Transfers`
          : 'Confirm_Dispatch'}
      </button>
    </div>
  );
}
