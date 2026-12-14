import { useQuery } from "@tanstack/react-query";
import { api } from "../../api/client";
import { Notice } from "../common";
import { heldPosition, leverageLabel, money, sizeCheck, type MarginView } from "../../margin";
import type { Side } from "./types";

function Row({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex items-center justify-between">
      <span className="text-muted-foreground">{label}</span>
      <span className="num">{value}</span>
    </div>
  );
}

/** The venue account's margin and what the instrument can be traded for. Hidden on a venue without margin. */
export function MarginPanel({
  portfolioId,
  accountId,
  instrumentId,
  side,
  quantity,
  reduceOnly,
}: {
  portfolioId: string;
  accountId: string;
  instrumentId: string;
  side: Side;
  quantity: number;
  reduceOnly: boolean;
}) {
  const margin = useQuery<MarginView>({
    queryKey: ["/portfolios", portfolioId, "margin", accountId, instrumentId],
    queryFn: () => api.get<MarginView>(`/portfolios/${portfolioId}/margin?account_id=${accountId}&instrument_id=${instrumentId}`),
    // Only a margin venue changes: refresh it while the ticket is open.
    refetchInterval: (query) => (query.state.data?.account ? 10_000 : false),
    retry: false,
  });
  const m = margin.data;
  if (!m?.account) return null;
  const a = m.account;
  const held = heldPosition(m);
  const size = sizeCheck(m.instrument, side, quantity, reduceOnly);
  return (
    <div className="space-y-1 rounded-md border bg-background px-2.5 py-1.5 text-sm">
      <div className="flex items-center justify-between font-medium">
        <span>Margin · {a.currency}</span>
        {m.instrument && <span className="num">{leverageLabel(m.instrument.leverage, m.instrument.margin_mode)}</span>}
      </div>
      <Row label="Account value" value={money(a.account_value)} />
      <Row label="Available" value={money(a.available)} />
      <Row label="Margin used" value={money(a.margin_used)} />
      <Row label="Maintenance" value={money(a.maintenance_margin)} />
      {m.instrument && (
        <Row label="Max buy / sell" value={`${m.instrument.max_buy} / ${m.instrument.max_sell}`} />
      )}
      {held && (
        <Row
          label="Position"
          value={`${held.quantity > 0 ? "+" : ""}${held.quantity}${held.entry_price !== null ? ` @ ${held.entry_price}` : ""}${
            held.liquidation_price !== null ? ` · liq ${held.liquidation_price}` : ""
          }`}
        />
      )}
      {size?.over && (
        <Notice tone="warning">
          Above the free margin: at most {size.max} can be {side === "sell" ? "sold" : "bought"}.
        </Notice>
      )}
    </div>
  );
}
