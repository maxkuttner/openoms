// The brand mark (brand/logo-3d.svg, served as the favicon) and its light-theme
// variant (brand/logo-3d-light.svg). Both are copies in public/; a docs test
// keeps them byte-equal to brand/.
function Mark({ size }: { size: number }) {
  const base = import.meta.env.BASE_URL;
  return (
    <>
      <img src={`${base}favicon.svg`} width={size} height={size} alt="" className="[.light_&]:hidden" />
      <img src={`${base}logo-light.svg`} width={size} height={size} alt="" className="hidden [.light_&]:block" />
    </>
  );
}

// "openOMS" wordmark in the app font — muted "open", "OMS" in the foreground colour.
export function Logo({ size = 15 }: { size?: number }) {
  return (
    <span className="inline-flex items-center gap-2 whitespace-nowrap">
      <Mark size={size + 5} />
      <span style={{ fontSize: size, lineHeight: 1 }}>
        <span className="font-semibold text-muted-foreground">open</span>
        <span className="font-semibold text-foreground">OMS</span>
      </span>
    </span>
  );
}
