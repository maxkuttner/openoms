import { useQuery, useMutation, useQueryClient } from "@tanstack/react-query";
import { api, ApiError } from "./client";
import { notify } from "../components/notify";
import { positionsRefetchMs } from "./liveUpdatesCore";
import { riskErrorText } from "../risk";
import type {
  AlertRow, FutureRoot, KillReport, KillScope, PortfolioTotals, ResumeRequest, RiskStatusData, RollIds, RollRequest, RollTargetRow, SaveVenueSources, VenueCheck, VenueSources,
} from "./types";

export function useList<T>(path: string, enabled = true) {
  return useQuery<T[]>({ queryKey: [path], queryFn: () => api.get<T[]>(path), enabled });
}

export function notifyError(err: unknown) {
  const msg = err instanceof ApiError ? `${err.status}: ${err.message}` : String(err);
  notify({ color: "red", title: "Error", message: msg });
}

export function notifyOk(message: string) {
  notify({ color: "green", message });
}

export function notifyWarn(message: string) {
  notify({ color: "amber", message });
}

// Mutation that invalidates the given list paths and shows a toast on success/error.
export function useApiMutation<TArgs>(
  fn: (args: TArgs) => Promise<unknown>,
  opts: { invalidate: string[]; success: string; onDone?: (result: unknown) => void; onError?: (err: unknown) => void },
) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: fn,
    onSuccess: (result) => {
      opts.invalidate.forEach((p) => qc.invalidateQueries({ queryKey: [p] }));
      notifyOk(opts.success);
      opts.onDone?.(result);
    },
    onError: opts.onError ?? notifyError,
  });
}

export function useFutureRoots() {
  return useQuery<FutureRoot[]>({ queryKey: ["/futures/roots"], queryFn: () => api.get<FutureRoot[]>("/futures/roots"), staleTime: 60_000 });
}

/** Held futures positions of one portfolio with the contract each rolls into; follows the live `positions` notice. */
export function useRollTargets(portfolioId: string | null, live: boolean) {
  return useQuery<RollTargetRow[]>({
    queryKey: ["/futures/roll-targets", portfolioId],
    queryFn: () => api.get<RollTargetRow[]>(`/futures/roll-targets?portfolio_id=${portfolioId}`),
    enabled: portfolioId !== null,
    refetchInterval: live ? false : 30_000,
  });
}

/** Unacknowledged alerts on the portfolios the caller can view; refreshed by the live `alerts` notice. */
export function useAlerts(live: boolean) {
  return useQuery<AlertRow[]>({
    queryKey: ["/alerts"],
    queryFn: () => api.get<AlertRow[]>("/alerts"),
    refetchInterval: live ? false : 30_000,
  });
}

export function useAckAlert() {
  return useApiMutation((id: string) => api.post(`/alerts/${id}/ack`, {}), { invalidate: ["/alerts"], success: "Alert dismissed" });
}

export function useSubmitRoll(onDone?: () => void) {
  return useApiMutation((req: RollRequest) => api.post<RollIds>("/orders/roll", req), {
    invalidate: ["/orders", "/portfolios", "/alerts", "/futures/roll-targets"],
    success: "Roll submitted",
    onDone,
  });
}

/** Per-currency totals of one portfolio, priced by the server; follows the live `positions` and `marks` notices, and a timer (the ladder moves with the clock). */
export function usePortfolioTotals(portfolioId: string | null, live: boolean) {
  return useQuery<PortfolioTotals>({
    queryKey: ["/portfolios", portfolioId, "totals"],
    queryFn: () => api.get<PortfolioTotals>(`/portfolios/${portfolioId}/totals`),
    enabled: portfolioId !== null,
    refetchInterval: positionsRefetchMs(live),
  });
}

/** The Data feeds board: each venue and the products that can price it. Status moves with streams, so poll. */
export function useVenueSources() {
  return useQuery<VenueSources[]>({
    queryKey: ["/admin/venue-sources"],
    queryFn: () => api.get<VenueSources[]>("/admin/venue-sources"),
    refetchInterval: 15_000,
  });
}

/** Save the order and disabled set of several venues, one after another; refetches the board afterwards. */
export function useSaveVenueSources(onDone?: () => void) {
  const qc = useQueryClient();
  const refetch = () =>
    Promise.all([
      qc.invalidateQueries({ queryKey: ["/admin/venue-sources"] }),
      qc.invalidateQueries({ queryKey: ["/admin/venue-sources/check"] }),
    ]);
  return useMutation({
    mutationFn: async (saves: { venue: string; body: SaveVenueSources }[]) => {
      for (const { venue, body } of saves) await api.put(`/admin/venue-sources/${encodeURIComponent(venue)}`, body);
    },
    // Keep the edits (and the pending state) until the board has refetched,
    // so the old order never flashes back in between.
    onSuccess: async () => {
      await refetch();
      notifyOk("Data sources saved");
      onDone?.();
    },
    // A failed save may still have saved earlier venues.
    onError: (err) => {
      notifyError(err);
      void refetch();
    },
  });
}

/** Which source prices one listing, and why the others do not. 404 unknown, 409 on several venues. */
export function useVenueCheck(symbol: string, venue: string | null) {
  return useQuery<VenueCheck>({
    queryKey: ["/admin/venue-sources/check", symbol, venue],
    queryFn: () =>
      api.get<VenueCheck>(
        `/admin/venue-sources/check?symbol=${encodeURIComponent(symbol)}${venue ? `&venue=${encodeURIComponent(venue)}` : ""}`,
      ),
    enabled: symbol.length > 0,
    retry: false,
  });
}

// The global mfa_required prompt runs (and retries) before this; a toast shows only if it still failed.
const notifyRiskError = (what: "kill" | "resume") => (err: unknown) =>
  notify({ color: "red", title: "Error", message: err instanceof ApiError ? riskErrorText(err.status, err.message, what) : String(err) });

/** Halts, halted people and the last risk events the caller may see. */
export function useRiskStatus() {
  return useQuery<RiskStatusData>({ queryKey: ["/risk/status"], queryFn: () => api.get<RiskStatusData>("/risk/status"), refetchInterval: 15_000 });
}

export function useKill(onDone: (report: KillReport) => void) {
  return useApiMutation((req: { scope: KillScope; flatten: boolean }) => api.post<KillReport>("/risk/kill", req), {
    invalidate: ["/risk/status", "/orders", "/portfolios"],
    success: "Kill sent",
    onDone: (r) => onDone(r as KillReport),
    onError: notifyRiskError("kill"),
  });
}

export function useResume() {
  return useApiMutation((req: ResumeRequest) => api.post("/risk/resume", req), {
    invalidate: ["/risk/status", "/admin/portfolio-limits"],
    success: "Resumed",
    onError: notifyRiskError("resume"),
  });
}
