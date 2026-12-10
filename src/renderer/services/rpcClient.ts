// src/renderer/src/services/RpcClient.ts

/**
 * Exact piconero conversion of a decimal XMR string (or a double whose shortest
 * round-trip decimal is that string) via BigInt string arithmetic — instead of
 * the old `Math.floor(xmr * 1e12)` float multiply, which was measured off by
 * ±1 piconero on ~50% of price/USD pairs (audit fact 5090). Digits past the
 * 12th decimal are truncated (floored). Unparseable shapes (e.g. exponent
 * notation like "1e-7") fall back to the legacy float path.
 */
export function parseXmrToPiconero(input: number | string): number {
  const s = String(input).trim();
  const m = /^(-?)(\d*)(?:\.(\d*))?$/.exec(s);
  if (!m || (!m[2] && !m[3])) return Math.floor(Number(input) * 1e12);
  const frac = (m[3] || '').padEnd(12, '0').slice(0, 12);
  const p = BigInt(m[2] || '0') * 1_000_000_000_000n + BigInt(frac);
  return Number(m[1] ? -p : p);
}

export const RpcClient = {
  async call(method: string, params: any = {}): Promise<any> {
    const response = await window.api.proxyRequest({
      method,
      params
    });

    if (!response.success) {
      throw new Error(response.error || 'RPC_BRIDGE_FAILURE');
    }

    return response.result;
  },

  formatXmr(atomicUnits: number | string): string {
    return (Number(atomicUnits) / 1e12).toFixed(12).replace(/\.?0+$/, "");
  },

  toAtomic(xmr: number | string): number {
    return parseXmrToPiconero(xmr);
  }
};