// The flat brand mark (brand/logo.svg), drawn inline: green bids over amber asks
// on a dark tile. It looks the same in both themes, from the --logo-* tokens.
function Mark({ size }: { size: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 32 32" aria-hidden="true" className="shrink-0">
      <rect x=".5" y=".5" width="31" height="31" rx="4" fill="var(--logo-tile)" stroke="var(--logo-tile)" />
      <rect x="7" y="6" width="11" height="3" rx="1" fill="var(--logo-green)" />
      <rect x="7" y="11" width="16" height="3" rx="1" fill="var(--logo-green)" />
      <rect x="7" y="15.5" width="18" height="2" rx="1" fill="var(--logo-bar)" />
      <rect x="7" y="19" width="14" height="3" rx="1" fill="var(--logo-amber)" />
      <rect x="7" y="24" width="17" height="3" rx="1" fill="var(--logo-amber)" />
    </svg>
  );
}

// "OpenOMS" wordmark in the app font, one colour, spelled as on the landing page.
export function Logo({ size = 15 }: { size?: number }) {
  return (
    <span className="inline-flex items-center gap-2 whitespace-nowrap">
      <Mark size={size + 7} />
      <span className="font-semibold text-foreground" style={{ fontSize: size, lineHeight: 1 }}>
        OpenOMS
      </span>
    </span>
  );
}
