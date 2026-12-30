import { useState } from "react";
import { createPortal } from "react-dom";
import { useQuery } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { Select } from "../form";
import { Notice } from "../common";
import { SideBadge } from "../status";
import { notify } from "../notify";
import { api } from "../../api/client";
import { submitOrder, RECORDED_NOT_ROUTED, type SubmitOutcome } from "../../api/submitOrder";
import type { GrantedPortfolio } from "../../access";
import type { StrategyLeg, VenueOption, OrderType, TimeInForce } from "./types";
import type { Market } from "../../strategyModel";
import { StrategyPayoff } from "./StrategyPayoff";

type LegStatus = "pending" | "sending" | SubmitOutcome["kind"];

// Outcomes where the order is actually live at the venue — the only ones
// worth calling "sent" in the summary toast/title.
const LIVE_KINDS = new Set<SubmitOutcome["kind"]>(["sent", "idempotent_live"]);
// Outcomes where the order exists in the OMS (worth following in the blotter)
// but never reached, or is no longer at, the venue.
const PERSISTED_NOT_LIVE_KINDS = new Set<SubmitOutcome["kind"]>([
  "idempotent_recorded",
  "broker_rejected",
  "no_broker",
  "idempotent_terminal",
]);

function describeOutcome(outcome: SubmitOutcome): { color: string; message: string } {
  switch (outcome.kind) {
    case "sent":
      return { color: "green", message: "Sent" };
    case "idempotent_live":
      return { color: "green", message: `Sent — status ${outcome.status}` };
    case "idempotent_recorded":
      return { color: "amber", message: `Not routed. ${RECORDED_NOT_ROUTED}` };
    case "idempotent_terminal":
      return { color: "red", message: `Already ${outcome.status}` };
    case "idempotent_unknown":
      return { color: "amber", message: "Status unknown — check the blotter" };
    case "rejected":
      return { color: "red", message: outcome.message };
    case "broker_rejected":
      return { color: "red", message: `${outcome.message} ${RECORDED_NOT_ROUTED}` };
    case "no_broker":
      return { color: "amber", message: `No broker configured. ${RECORDED_NOT_ROUTED}` };
    case "not_permitted":
      return { color: "red", message: "Not permitted" };
    case "unknown_error":
      return { color: "red", message: outcome.message };
  }
}

export function StrategyTicket({
  portfolios,
  legs,
  market,
  onCancel,
  onSubmitted,
  payoffSlot = null,
}: {
  portfolios: GrantedPortfolio[];
  legs: StrategyLeg[];
  /** The model market the legs were picked in; without it only the expiry payoff is drawn. */
  market: Market | null;
  onCancel: () => void;
  onSubmitted: (orderIds: string[]) => void;
  /** Where the payoff renders (the Trade screen's analytics panel); inline without one. */
  payoffSlot?: HTMLElement | null;
}) {
  const tradeable = portfolios.filter((p) => p.can_trade && p.status === "ACTIVE");
  const [portfolioId, setPortfolioId] = useState<string | null>(
    tradeable.length === 1 ? tradeable[0].portfolio_id : null,
  );
  const [orderType, setOrderType] = useState<OrderType>("market");
  const [tif, setTif] = useState<TimeInForce>("day");
  const [phase, setPhase] = useState<"edit" | "confirm" | "done">("edit");
  const [submitting, setSubmitting] = useState(false);
  const [statuses, setStatuses] = useState<Record<string, LegStatus>>({});
  const [messages, setMessages] = useState<Record<string, string>>({});
  const [colors, setColors] = useState<Record<string, string>>({});

  // One id per leg, generated once for this ticket's lifetime — not on every
  // submit attempt. A retry after every leg failed with an unclear error
  // (idempotent_unknown / unknown_error) reuses the SAME order/tag ids, so it
  // is a true idempotent retry rather than a second, distinct set of orders.
  const [clientOrderId] = useState(() => `combo-${crypto.randomUUID().slice(0, 8)}`);
  const [legOrderIds] = useState<Record<string, string>>(() =>
    Object.fromEntries(legs.map((l) => [l.instrumentId + l.side, crypto.randomUUID()])),
  );

  // Representative venue lookup: a strategy's legs are the same underlying's
  // option contracts, so whichever accounts are eligible for the first leg
  // are assumed eligible for the rest. If that assumption is wrong for a
  // particular leg, that leg's own submitOrder call surfaces the real 422 —
  // nothing here silently forces it through.
  const firstLegId = legs[0]?.instrumentId;
  const venues = useQuery<VenueOption[]>({
    queryKey: ["/portfolios", portfolioId, "venues", firstLegId],
    queryFn: () => api.get<VenueOption[]>(`/portfolios/${portfolioId}/venues?instrument_id=${firstLegId}`),
    enabled: !!portfolioId && !!firstLegId,
  });
  const eligibleVenue = venues.data?.find((v) => v.eligible);
  const eligibleAccountId = eligibleVenue?.account_id ?? undefined;

  // Net premium is reference-only and only meaningful when every leg actually
  // has a price — a leg with no live mark (referencePrice null) makes the
  // total unknowable, never silently 0 (see types.ts's MarkRow contract note).
  const pricedLegs = legs.filter((l) => l.referencePrice != null);
  const netPremium = pricedLegs.reduce(
    (sum, l) => sum + (l.side === "buy" ? l.referencePrice! : -l.referencePrice!) * (l.quantity ?? 1),
    0,
  );
  const allLegsPriced = pricedLegs.length === legs.length;

  async function confirmSubmit() {
    if (!portfolioId) return;
    setSubmitting(true);
    const liveOrderIds: string[] = [];
    const persistedOrderIds: string[] = [];

    // Strictly sequential: leg n+1 only starts once leg n has resolved.
    // A failed leg neither rolls back an earlier one nor blocks a later one.
    for (const leg of legs) {
      const key = leg.instrumentId + leg.side;
      setStatuses((s) => ({ ...s, [key]: "sending" }));
      const orderId = legOrderIds[key];
      const outcome = await submitOrder({
        orderId,
        clientOrderId,
        portfolioId,
        accountId: eligibleAccountId,
        instrumentId: leg.instrumentId,
        side: leg.side,
        quantity: leg.quantity ?? 1,
        orderType,
        timeInForce: tif,
      });
      const { color, message } = describeOutcome(outcome);
      setStatuses((s) => ({ ...s, [key]: outcome.kind }));
      setMessages((m) => ({ ...m, [key]: message }));
      setColors((c) => ({ ...c, [key]: color }));
      if (LIVE_KINDS.has(outcome.kind)) liveOrderIds.push(orderId);
      else if (PERSISTED_NOT_LIVE_KINDS.has(outcome.kind)) persistedOrderIds.push(orderId);
    }

    setSubmitting(false);
    setPhase("done");

    const followIds = [...liveOrderIds, ...persistedOrderIds];
    if (liveOrderIds.length === legs.length) {
      notify({
        color: "green",
        title: `${liveOrderIds.length}/${legs.length} legs sent`,
        message: `Tag: ${clientOrderId}`,
      });
    } else if (followIds.length > 0) {
      notify({
        color: "amber",
        title: `${liveOrderIds.length}/${legs.length} legs sent`,
        message: `${persistedOrderIds.length} recorded but NOT routed, ${
          legs.length - followIds.length
        } failed outright. See each leg below. Tag: ${clientOrderId}`,
        autoClose: false,
      });
    } else {
      notify({
        color: "red",
        title: "No legs sent",
        message: `Nothing reached the OMS. Tag: ${clientOrderId}`,
        autoClose: false,
      });
    }
    if (followIds.length > 0) onSubmitted(followIds);
  }

  const TONE_CLASS: Record<string, string> = { green: "text-buy", red: "text-sell", amber: "text-warn" };

  return (
    <section className="flex flex-col gap-2.5 rounded-md border bg-card p-3">
      <div className="flex items-center justify-between">
        <h2 className="text-base font-semibold">Strategy ({legs.length} legs)</h2>
        <Button variant="ghost" size="xs" onClick={onCancel} disabled={submitting}>
          {phase === "done" ? "Close" : "Cancel"}
        </Button>
      </div>

      {legs.map((leg) => {
        const key = leg.instrumentId + leg.side;
        const status = statuses[key];
        return (
          <div key={key} className="flex items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <SideBadge side={leg.side} />
              <span>
                {(leg.quantity ?? 1) > 1 && <span className="num">{leg.quantity}× </span>}
                {leg.optionKind} <span className="num">{leg.strike}</span> · <span className="num">{leg.expiry}</span>
              </span>
            </div>
            <div className="flex items-center gap-2">
              <span className="num text-muted-foreground">
                {leg.referencePrice != null ? leg.referencePrice.toFixed(2) : "—"}
              </span>
              {status === "sending" && <span className="text-xs text-muted-foreground">Sending…</span>}
              {status && status !== "sending" && (
                <span className={`text-xs ${TONE_CLASS[colors[key]] ?? "text-muted-foreground"}`}>{messages[key]}</span>
              )}
            </div>
          </div>
        );
      })}

      {legs.length > 0 && (
        <div className="flex items-center justify-between border-t pt-1.5">
          <span className="font-medium">Net {allLegsPriced ? (netPremium >= 0 ? "debit" : "credit") : ""}</span>
          <span className="num font-semibold">
            {allLegsPriced ? `${Math.abs(netPremium).toFixed(2)} ($${(Math.abs(netPremium) * 100).toFixed(0)})` : "—"}
          </span>
        </div>
      )}

      {(() => {
        const payoff = allLegsPriced && legs.length > 0
          ? <StrategyPayoff legs={legs} market={market} />
          : <Notice tone="info">Payoff needs a price on every leg.</Notice>;
        return payoffSlot ? createPortal(payoff, payoffSlot) : payoff;
      })()}

      {phase !== "done" && (
        <>
          <Select
            label="Portfolio"
            data={tradeable.map((p) => ({ value: p.portfolio_id, label: p.code }))}
            value={portfolioId}
            onChange={setPortfolioId}
            disabled={phase === "confirm"}
          />
          <Select
            label="Order type"
            data={[{ value: "market", label: "Market" }]}
            value={orderType}
            onChange={(v) => v && setOrderType(v as OrderType)}
            disabled={phase === "confirm"}
          />
          <Select
            label="Time in force"
            data={[
              { value: "day", label: "Day" },
              { value: "gtc", label: "GTC" },
              { value: "ioc", label: "IOC" },
              { value: "fok", label: "FOK" },
            ]}
            value={tif}
            onChange={(v) => v && setTif(v as TimeInForce)}
            disabled={phase === "confirm"}
          />
        </>
      )}

      {phase === "edit" && (
        <Button disabled={!portfolioId || venues.isLoading} onClick={() => setPhase("confirm")}>
          {venues.isLoading && !!portfolioId ? "Loading venues…" : `Review ${legs.length} leg${legs.length === 1 ? "" : "s"}`}
        </Button>
      )}

      {phase === "confirm" && (
        <>
          <Notice tone="info" title="Confirm strategy">
            <span className="block">
              {legs.length} leg{legs.length === 1 ? "" : "s"} · {orderType} · {tif} · portfolio{" "}
              {tradeable.find((p) => p.portfolio_id === portfolioId)?.code}
            </span>
            <span className="block">
              Route:{" "}
              {eligibleVenue ? `${eligibleVenue.broker_code} ${eligibleVenue.environment ?? ""}` : "portfolio default account"}
            </span>
          </Notice>
          <div className="grid grid-cols-2 gap-2">
            <Button variant="outline" onClick={() => setPhase("edit")} disabled={submitting}>Back</Button>
            <Button disabled={submitting} onClick={confirmSubmit}>{submitting ? "Submitting…" : "Confirm & submit"}</Button>
          </div>
        </>
      )}
    </section>
  );
}
