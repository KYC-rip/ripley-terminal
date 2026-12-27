import type { MouseEvent } from 'react';
import { Copy, Check } from 'lucide-react';
import { useCopyToClipboard } from '../../hooks/useCopyToClipboard';

interface AddressDisplayProps {
  address: string;
  className?: string;
  truncate?: boolean;
  length?: number;
  showCopyIndicator?: boolean;
}

/**
 * 🛰️ Tactical Address Formatter
 * Splits per 4 digits, separates by space, and makes the first char stronger.
 * Now with click-to-copy functionality.
 */
export function AddressDisplay({ address, className = '', truncate = false, length = 12, showCopyIndicator = false }: AddressDisplayProps) {
  const { copied, copy } = useCopyToClipboard();

  const handleCopy = (e: MouseEvent) => {
    e.stopPropagation();
    copy(address);
  };

  const handleCodeClick = (e: MouseEvent) => {
    // Allow users to drag-select any part of the address or tx hash without
    // hijacking the selection; single click still copies the full address.
    const selected = typeof window !== 'undefined' ? window.getSelection()?.toString() : '';
    if (selected && selected.length > 0) return;
    handleCopy(e);
  };

  if (!address) return <span className="opacity-30 italic">WAITING_FOR_UPLINK...</span>;

  const raw = truncate ? address.substring(0, length) : address;
  const blocks = raw.match(/.{4}/g) || [raw];

  const leftOver = raw.replace(blocks.join(''), '');
  if (leftOver) blocks.push(leftOver);

  // Format each block
  const formattedBlocks = blocks.map((block, i) => {
    // First block: make first char strong
    const firstChar = block.charAt(0);
    const restOfBlock = block.substring(1);
    return (
      <span key={i} className="whitespace-nowrap">
        <span className="text-xmr-green font-bold">{firstChar}</span>
        <span className="text-xmr-green/60 font-normal">{restOfBlock}</span>
      </span>
    );
  });

  return (
    <div
      className={`group relative inline-flex items-center gap-1.5 max-w-full ${className}`}
    >
      <code
        onClick={handleCodeClick}
        className="font-mono flex flex-wrap gap-x-1 select-text cursor-text hover:opacity-80 transition-colors"
        title="Click to copy or drag to select"
      >
        {formattedBlocks}
        {truncate && address.length > length && <span className="opacity-40">...</span>}
      </code>

      <button
        type="button"
        onClick={handleCopy}
        aria-label={copied ? 'Copied full address' : 'Copy full address'}
        title={copied ? 'Copied' : 'Copy Full Address'}
        className={`inline-flex items-center gap-1 shrink-0 px-1 py-0.5 rounded-sm transition-all cursor-pointer active:scale-95 ${
          copied
            ? 'text-xmr-green'
            : showCopyIndicator
              ? 'text-xmr-dim hover:text-xmr-green'
              : 'text-xmr-dim/70 hover:text-xmr-green'
        }`}
      >
        {copied ? <Check size={11} className="text-xmr-green" /> : <Copy size={11} />}
      </button>

      <span
        role="status"
        aria-live="polite"
        className={`text-[10px] font-black bg-xmr-green text-xmr-base px-1 rounded-sm leading-tight shrink-0 transition-opacity duration-200 ${
          copied ? 'opacity-100' : 'opacity-0 pointer-events-none sr-only'
        }`}
      >
        {copied ? 'COPIED' : ''}
      </span>
    </div>
  );
}
