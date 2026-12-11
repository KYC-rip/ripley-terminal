// Focused tests for the Classic Monero send-amount fixes (audit 5062 defects
// D1/D2 + the exact-math deviation, fact 5090):
//  - usdToXmrString: ripley-os usdToPiconero BigInt micro-unit floor port
//  - RpcClient.toAtomic / parseXmrToPiconero: exact 12-dp string parse
//  - parseMultiSend: network-aware address prefixes (mainnet 4/8, stagenet
//    5/7, testnet 9/B) with the SAME 'Line N: invalid XMR address' text.
import { describe, expect, it } from 'vitest';
import { parseMultiSend, usdToXmrString, isValidAddressForNetwork } from './DirectSendTab';
import { RpcClient, parseXmrToPiconero } from '../../services/rpcClient';

// Reference implementation of the intent's spec formula, computed independently
// of the shipped code path: piconero = floor(dollars_scaled * 10^12 / price_scaled),
// dollars_scaled = usd × 10^6, price_scaled = round(price) × 10^6 (micro units).
function specPiconero(usd: string, price: number): bigint | null {
  if (!Number.isFinite(price) || price <= 0) return null;
  const v = usd.trim().replace(/^\$/, '');
  const m = /^(\d+)(?:\.(\d+))?$/.exec(v);
  if (!m) return null;
  const dollarsScaled = BigInt(m[1] + (m[2] || '').padEnd(6, '0').slice(0, 6));
  const priceScaled = BigInt(Math.round(price * 1_000_000));
  const p = (dollarsScaled * 10n ** 12n) / priceScaled;
  return p > 0n ? p : null;
}

describe('usdToXmrString — exact floor math', () => {
  it('$1 at price 352.92 → 2833503343 piconero (floor), not 2833503344', () => {
    const xmr = usdToXmrString('1', 352.92);
    expect(xmr).toBe('0.002833503343');
    expect(RpcClient.toAtomic(xmr!)).toBe(2833503343);
    // The old float chain produced 0.002833503344 → 2833503344 (+1 drift).
    expect((1 / 352.92).toFixed(12)).toBe('0.002833503344');
  });

  it('$1 at price 50000 → 20000000 piconero', () => {
    const xmr = usdToXmrString('1', 50000);
    expect(xmr).toBe('0.000020000000');
    expect(RpcClient.toAtomic(xmr!)).toBe(20000000);
  });

  it('junk / zero / negative / NaN / missing price → null (no fill)', () => {
    expect(usdToXmrString('abc', 352.92)).toBeNull();
    expect(usdToXmrString('0', 352.92)).toBeNull();
    expect(usdToXmrString('0.00', 352.92)).toBeNull();
    expect(usdToXmrString('-1', 352.92)).toBeNull();
    expect(usdToXmrString('', 352.92)).toBeNull();
    expect(usdToXmrString('undefined', 352.92)).toBeNull();
    expect(usdToXmrString('1', NaN)).toBeNull();
    expect(usdToXmrString('1', 0)).toBeNull();
    expect(usdToXmrString('1', -5)).toBeNull();
    expect(usdToXmrString('1', Infinity)).toBeNull();
  });

  it('accepts $ prefix and comma decimals; truncates USD beyond 6 dp', () => {
    expect(usdToXmrString('$1', 50000)).toBe('0.000020000000');
    expect(usdToXmrString('1,5', 50000)).toBe(usdToXmrString('1.5', 50000));
  });

  it('sub-piconero results → null', () => {
    // $0.0000001 at $1e9/XMR = 1e-16 XMR < 1 piconero
    expect(usdToXmrString('0.0000001', 1_000_000_000)).toBeNull();
  });

  it('USD→XMR→USD round-trip stays within one cent and never overstates', () => {
    for (const [usd, price] of [['1', 352.92], ['12.34', 50000], ['250', 91234.56]] as const) {
      const p = usdToXmrString(usd, price)!;
      const xmr = RpcClient.toAtomic(p) / 1e12;
      const back = xmr * price;                       // XMR → USD mirror (display math)
      expect(back).toBeLessThanOrEqual(parseFloat(usd) + 1e-9);
      expect(Math.abs(back - parseFloat(usd))).toBeLessThan(0.01);
      expect(back.toFixed(2)).toBe(parseFloat(usd).toFixed(2));
    }
  });

  it('fuzz: 500 (usd, price) pairs match the spec floor exactly — zero ±1 drift', () => {
    let seed = 20261210;
    const rnd = () => (seed = (seed * 1103515245 + 12345) % 2147483648) / 2147483648;
    let checked = 0;
    for (let i = 0; i < 500; i++) {
      const price = Math.round((1 + rnd() * 90000) * 100) / 100;      // 1.00 – 90001.00
      const usd = (Math.floor(rnd() * 100000) / 100).toFixed(2);      // 0.00 – 999.99
      if (!usd.startsWith('.') && parseFloat(usd) === 0) continue;
      const want = specPiconero(usd, price);
      const xmr = usdToXmrString(usd, price);
      if (want === null) {
        expect(xmr).toBeNull();
        continue;
      }
      expect(RpcClient.toAtomic(xmr!)).toBe(Number(want));
      checked++;
    }
    expect(checked).toBeGreaterThan(400);
  });
});

describe('RpcClient.toAtomic — exact 12-dp parse, no float multiply', () => {
  it('parses the 12-dp decimal string exactly', () => {
    expect(RpcClient.toAtomic('0.002833503343')).toBe(2833503343);
    expect(parseXmrToPiconero('1')).toBe(1_000_000_000_000);
    expect(parseXmrToPiconero('.5')).toBe(500_000_000_000);
    expect(parseXmrToPiconero('0.0000000000005')).toBe(0);   // sub-piconero floors to 0
  });

  it('truncates digits past the 12th decimal (floor, never rounds up)', () => {
    expect(parseXmrToPiconero('0.123456789012999')).toBe(123456789012);
  });

  it('accepts numbers via shortest round-trip decimal (send path: parseFloat)', () => {
    expect(parseXmrToPiconero(0.002833503343)).toBe(2833503343);
    expect(RpcClient.toAtomic(0.5)).toBe(500_000_000_000);
  });

  it('falls back to the legacy float path on exponent notation', () => {
    expect(parseXmrToPiconero(Number('1e-7'))).toBe(100000);   // 0.0000001 XMR
  });
});

describe('parseMultiSend — network-aware address prefixes (D1)', () => {
  const T = '9AbCdEfGHiJkLmNoPqRsTuVwXyZ1234567890abcdefghij';   // testnet standard '9'
  const B = 'BbCdEfGHiJkLmNoPqRsTuVwXyZ1234567890abcdefghij';   // testnet subaddress 'B'
  const F = '4rBnmjxFHXpLA2wrZ5LwDAVcroX72whPFXfx3KEUaQSqvkP4UzQw2QYdmtUgVkxXpwQgnQsMyjZzHVNYJfJ66KjF66K'; // mainnet '4'
  const E = '8RBC8CFFQCbcrjKQ6fGThJ9Y5nTLKVSpYB6U4LpwDc8pujJFXHi4jZ3tCLZfJ66KjF66KjF66KjF66KjF66KjF66'; // mainnet '8'

  it('accepts testnet 9/B prefixes on testnet, rejects them on mainnet', () => {
    const onTestnet = parseMultiSend(`${T}, 1\n${B}, 2`, 'testnet');
    expect(onTestnet.errors).toHaveLength(0);
    expect(onTestnet.destinations).toHaveLength(2);

    const onMainnet = parseMultiSend(`${T}, 1\n${B}, 2`, 'mainnet');
    expect(onMainnet.destinations).toHaveLength(0);
    expect(onMainnet.errors).toEqual([
      'Line 1: invalid XMR address',
      'Line 2: invalid XMR address'
    ]);
  });

  it('accepts mainnet 4/8 on mainnet, rejects them on testnet', () => {
    expect(parseMultiSend(`${F}, 1\n${E}, 2`, 'mainnet').errors).toHaveLength(0);
    const onTestnet = parseMultiSend(`${F}, 1`, 'testnet');
    expect(onTestnet.errors).toEqual(['Line 1: invalid XMR address']);
  });

  it('accepts stagenet 5/7 on stagenet only', () => {
    expect(parseMultiSend('5Addr, 1\n7Addr, 2', 'stagenet').errors).toHaveLength(0);
    expect(parseMultiSend('5Addr, 1', 'mainnet').errors).toEqual(['Line 1: invalid XMR address']);
    expect(parseMultiSend('7Addr, 1', 'testnet').errors).toEqual(['Line 1: invalid XMR address']);
  });

  it('keeps amount and missing-amount validation after the address gate', () => {
    expect(parseMultiSend(`${F}, abc`, 'mainnet').errors).toEqual(['Line 1: invalid amount']);
    expect(parseMultiSend(`${F}, 0`, 'mainnet').errors).toEqual(['Line 1: invalid amount']);
    expect(parseMultiSend(`${F}`, 'mainnet').errors).toEqual(['Line 1: missing amount']);
  });

  it('isValidAddressForNetwork defaults unknown networks to the mainnet gate', () => {
    expect(isValidAddressForNetwork('4x', 'mainnet')).toBe(true);
    expect(isValidAddressForNetwork('9x', 'testnet')).toBe(true);
    expect(isValidAddressForNetwork('Ax', 'testnet')).toBe(true);
    expect(isValidAddressForNetwork('Bx', 'testnet')).toBe(true);
    expect(isValidAddressForNetwork('9x', 'mainnet')).toBe(false);
  });
});