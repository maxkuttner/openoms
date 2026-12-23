// The flat brand mark (brand/logo.svg, brand/logo-light.svg), drawn inline so it
// follows the theme: green bids over amber asks on a tile in the sidebar colour.
function Mark({ size }: { size: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 32 32" aria-hidden="true" className="shrink-0">
      <rect x=".5" y=".5" width="31" height="31" rx="4" fill="var(--logo-tile)" stroke="var(--border)" />
      <rect x="7" y="6" width="11" height="3" rx="1" fill="var(--primary)" />
      <rect x="7" y="11" width="16" height="3" rx="1" fill="var(--primary)" />
      <rect x="7" y="15.5" width="18" height="2" rx="1" fill="var(--logo-bar)" />
      <rect x="7" y="19" width="14" height="3" rx="1" fill="var(--warn)" />
      <rect x="7" y="24" width="17" height="3" rx="1" fill="var(--warn)" />
    </svg>
  );
}

// "openOMS" wordmark in the app font — muted "open", "OMS" in the foreground colour.
export function Logo({ size = 15 }: { size?: number }) {
  return (
    <span className="inline-flex items-center gap-2 whitespace-nowrap">
      <Mark size={size + 7} />
      <span style={{ fontSize: size, lineHeight: 1 }}>
        <span className="font-semibold text-muted-foreground">open</span>
        <span className="font-semibold text-foreground">OMS</span>
      </span>
    </span>
  );
}
