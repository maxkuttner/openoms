import { useQuery } from "@tanstack/react-query";
import { API_BASE } from "../api/client";
import { useLive } from "../api/liveUpdates";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { versionView } from "../omsVersion";

/// Reachability of the OMS, polled on its own. `/health` is unauthenticated,
/// so this answers "can I reach the server", not "am I still signed in".
/// Fetched directly because `/health` answers plain `OK`, not JSON.
export function ConnectionDot() {
  const health = useQuery({
    queryKey: ["/health"],
    queryFn: async () => {
      const res = await fetch(`${API_BASE}/health`);
      if (!res.ok) throw new Error(String(res.status));
      return { version: res.headers.get("x-oms-version") };
    },
    refetchInterval: 10_000,
    retry: false,
  });
  const live = useLive();

  const { color, label } = health.isError
    ? { color: "bg-sell", label: "No connection to the OMS" }
    : health.isFetching && !health.data
      ? { color: "bg-warn", label: "Checking the connection" }
      : { color: "bg-buy", label: live ? "Live updates" : "Connected" };

  const version = versionView(health.data?.version ?? null, __OMS_VERSION__);

  return (
    <span className="flex items-center gap-3">
      {version.stale ? (
        <Tooltip>
          <TooltipTrigger asChild>
            <button
              type="button"
              onClick={() => window.location.reload()}
              className="num text-xs text-warn underline-offset-2 hover:underline"
            >
              {version.label} · reload
            </button>
          </TooltipTrigger>
          <TooltipContent>The OMS was updated to {version.label}. This tab still runs v{__OMS_VERSION__}: reload to update.</TooltipContent>
        </Tooltip>
      ) : (
        <span className="num text-xs text-muted-foreground" aria-label={`OMS version ${version.label}`}>
          {version.label}
        </span>
      )}
    <Tooltip>
      <TooltipTrigger asChild>
        <span className="flex items-center gap-1.5 text-xs text-muted-foreground" aria-label={label}>
          <span className={`size-1.5 rounded-full ${color}`} />
          {health.isError ? "Offline" : live ? "Live" : "Connected"}
        </span>
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
    </span>
  );
}
