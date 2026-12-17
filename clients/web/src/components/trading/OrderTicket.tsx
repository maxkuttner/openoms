import { useEffect, useRef, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { cn } from "@/lib/utils";
import { api } from "../../api/client";
import { notify, notifyError } from "../notify";
import { NumberInput, Select } from "../form";
import { submitOrder, RECORDED_NOT_ROUTED } from "../../api/submitOrder";
import type { Instrument } from "../InstrumentSelect";
import { FormRow } from "../common";
import type { GrantedPortfolio } from "../../access";
import { AdvancedOrder } from "./AdvancedOrder";
import { AllocationPlan } from "./AllocationPlan";
import { AlgoSection } from "./AlgoSection";
import { MarginPanel } from "./MarginPanel";
import { Checkbox } from "@/components/ui/checkbox";
import { Label } from "@/components/ui/label";
import { NO_FLAGS, flagsConfirmText, flagsOffered, flagsSent, type OrderFlags } from "../../margin";
import { allocateOffered, allocationBody, childChoices, planProblem, refusalText, type AllocationPlanValue } from "../../allocations";
import { EMPTY_ALGO, algoBody, algoErrors, algoOffered, algoRefusalText, durationLabel, endNote, windowSecs, type AlgoForm } from "../../algos";
import { advancedProblem, contingencyFor, effectiveTif as pickTif, orderFields, placementFor, ORDER_TYPE_LABEL } from "./advanced";
import { EMPTY_ADVANCED, type AdvancedState, type VenueOption, type Side, type OrderType, type TimeInForce } from "./types";

const ALGO_VS_ALLOCATE = "An algo order cannot also be allocated. Turn one off to use the other.";

// Only what this ticket actually renders from a selected instrument: the
// confirmation label ("SYMBOL@VENUE") and, if the pick came from outside
// InstrumentSelect's own search (a Watchlist row), enough to also show it as
// selected inside InstrumentSelect's own dropdown ("SYMBOL · name"). A
// strict subset of Instrument — never fabricates asset_class/status, which a
// Watchlist row (see Watchlist.tsx's WatchlistRow) doesn't carry.
type InstrumentLabel = Pick<Instrument, "symbol" | "venue" | "name">;

/// Buy and sell as two halves of one control, coloured from the book's own
/// pair: `depth` for bids, `offer` for asks.
///
/// This is deliberately the loudest thing on the ticket. Side is the single
/// field that, when wrong, sends the opposite order — a dropdown renders it as
/// one row of text among six, which is not the weight it deserves.
function SideSelector({ value, onChange }: { value: Side; onChange: (s: Side) => void }) {
  const half = (s: Side, label: string) => {
    const selected = value === s;
    const on = s === "buy" ? "bg-buy text-primary-foreground" : "bg-sell text-primary-foreground";
    const off = s === "buy" ? "text-buy" : "text-sell";
    return (
      <button
        type="button"
        onClick={() => onChange(s)}
        aria-pressed={selected}
        className={cn("flex-1 py-2 text-center text-xs font-bold tracking-wider uppercase transition-colors", selected ? on : off)}
      >
        {label}
      </button>
    );
  };

  return (
    <div className="flex flex-col gap-1">
      <span className="text-xs text-muted-foreground">Side</span>
      <div className="flex overflow-hidden rounded-md border">
        {half("buy", "Buy")}
        {half("sell", "Sell")}
      </div>
    </div>
  );
}

// The order ticket. Sits beside the blotter on the trade screen: fills out an
// order, forces a confirmation step that states the order in words, and only
// the confirmation's own button ever calls the API.
export function OrderTicket({
  portfolios,
  onSubmitted,
  selectedWatchlistInstrument,
}: {
  portfolios: GrantedPortfolio[];
  onSubmitted: (orderId: string) => void;
  // Set by TradePage when the trader clicks a row in the Watchlist — the
  // full row (id/symbol/venue/name), not just the id: this effect must set
  // BOTH instrumentId AND selectedInstrument, since the confirmation modal's
  // label (instrumentLabel, below) is built from selectedInstrument, not
  // instrumentId. Setting only the id left the modal (and success toast)
  // naming whatever instrument was selected before, not the one just
  // clicked — the ticket's one safety step stating the wrong instrument.
  // This component still owns instrumentId/selectedInstrument itself (the
  // InstrumentSelect dropdown, clearing/reset, etc.) — this just adopts an
  // externally-picked value on change, it does not make the fields fully
  // controlled.
  // `fromChain` marks a contract clicked in the Options tab; its `price` (the clicked bid/ask,
  // when quoted) starts the order as a limit at that price.
  selectedWatchlistInstrument?: { id: string; symbol: string; venue: string; name: string; side?: Side; price?: number; fromChain?: boolean } | null;
}) {
  // 403 from the server should be unreachable because of this filter — see the
  // 403 branch below, which treats it as a bug report rather than a routine
  // rejection.
  //
  // `can_trade` alone is not enough: the grant outlives the portfolio's own
  // lifecycle, so a CLOSED portfolio with a stale grant would still be offered
  // and every order against it would fail downstream. Both must hold.
  const tradeable = portfolios.filter((p) => p.can_trade && p.status === "ACTIVE");

  const [portfolioId, setPortfolioId] = useState<string | null>(
    tradeable.length === 1 ? tradeable[0].portfolio_id : null,
  );
  const [instrumentId, setInstrumentId] = useState<string | null>(null);

  // The full row for the currently selected instrument — either handed up by
  // InstrumentSelect's onSelected alongside its onChange (it already holds
  // this in memory from the search results, so there is no second fetch), or
  // adopted from a Watchlist click below. Since it can only ever be a row the
  // user just picked, this is correct for ANY instrument, not just a sample
  // of the catalog.
  const [selectedInstrument, setSelectedInstrument] = useState<InstrumentLabel | null>(null);

  const [selectedAccountId, setSelectedAccountId] = useState<string | null>(null);

  // Adopts a Watchlist click: TradePage passes the clicked row down as
  // selectedWatchlistInstrument, and this effect pulls it into local state —
  // BOTH instrumentId AND selectedInstrument, together. instrumentId alone
  // drives the actual order (instrument_id on the POST below); selectedInstrument
  // alone drives instrumentLabel, which the confirmation modal and success
  // toast are built from. Setting only one of the two is exactly the bug this
  // effect used to have: the modal would keep showing whatever instrument was
  // selected before, while the POST silently used the newly clicked one.
  useEffect(() => {
    if (selectedWatchlistInstrument) {
      setInstrumentId(selectedWatchlistInstrument.id);
      setSelectedInstrument({
        symbol: selectedWatchlistInstrument.symbol,
        venue: selectedWatchlistInstrument.venue,
        name: selectedWatchlistInstrument.name,
      });
      // A single-leg pick from the option chain carries the side the trader
      // actually clicked (a Bid means sell) — defaulting to "buy" here would
      // silently flip that intent. A Watchlist click never carries a side,
      // so it keeps the ticket's existing default.
      if (selectedWatchlistInstrument.side) setSide(selectedWatchlistInstrument.side);
      if (selectedWatchlistInstrument.fromChain) {
        // The first contract from the chain saves the ticket as it was, so "← back to"
        // the underlying gets it back; a clicked bid/ask starts a limit at that price.
        if (!beforeChain.current) beforeChain.current = { side, quantity, orderType, tif, limitPrice };
        const price = selectedWatchlistInstrument.price;
        if (price !== undefined) {
          setOrderType("limit");
          setLimitPrice(price);
        }
      } else if (beforeChain.current) {
        // Leaving the chain (back, or a new pick): the option's side, size and premium never
        // stay on the ticket; it returns to what it held before the first contract.
        const saved = beforeChain.current;
        beforeChain.current = null;
        setSide(selectedWatchlistInstrument.side ?? saved.side);
        setQuantity(saved.quantity);
        setOrderType(saved.orderType);
        setTif(saved.tif);
        setLimitPrice(saved.limitPrice);
      }
    }
  }, [selectedWatchlistInstrument]); // eslint-disable-line react-hooks/exhaustive-deps

  const venues = useQuery<VenueOption[]>({
    queryKey: ["/portfolios", portfolioId, "venues", instrumentId],
    queryFn: () => api.get<VenueOption[]>(`/portfolios/${portfolioId}/venues?instrument_id=${instrumentId}`),
    enabled: !!portfolioId && !!instrumentId,
  });

  useEffect(() => {
    setSelectedAccountId(null);
  }, [portfolioId, instrumentId]);

  // The block's own portfolio cannot also be a child.
  useEffect(() => {
    setPlan((p) => p && { ...p, legs: p.legs.map((l) => (l.portfolio_id === portfolioId ? { ...l, portfolio_id: "" } : l)) });
  }, [portfolioId]);

  const [side, setSide] = useState<Side>("buy");
  const [quantity, setQuantity] = useState<number | string>("");
  const [orderType, setOrderType] = useState<OrderType>("market");
  const [tif, setTif] = useState<TimeInForce>("day");
  const [limitPrice, setLimitPrice] = useState<number | string>("");
  const [adv, setAdv] = useState<AdvancedState>(EMPTY_ADVANCED);
  // The block plan; null while Allocate is off.
  const [plan, setPlan] = useState<AllocationPlanValue | null>(null);
  // The algo; kind "none" while it is off.
  const [algo, setAlgo] = useState<AlgoForm>(EMPTY_ALGO);
  // Key of the second order of an OCO pair. Rolled with orderId.
  const [otherOrderId, setOtherOrderId] = useState(() => crypto.randomUUID());
  // The ticket's fields as they were before the first Options-tab contract came on it.
  const beforeChain = useRef<{ side: Side; quantity: number | string; orderType: OrderType; tif: TimeInForce; limitPrice: number | string } | null>(null);

  // The idempotency key. POST /orders/submit takes a client-generated order_id
  // which IS the idempotency key — a repeat of the same id is answered with
  // 409, and the server treats that as the same order, not a new one. It is
  // generated exactly once per ticket, here, at mount. It is regenerated in
  // exactly two other places, both below in this file: at the end of
  // `reset()` (covers an explicit reset AND the state right after a
  // successful/409-absorbed submit, since submit calls reset()) — never on
  // every click, and never inside the click handler that opens the
  // confirmation modal.
  const [orderId, setOrderId] = useState(() => crypto.randomUUID());

  const [confirmOpen, setConfirmOpen] = useState(false);
  const [flags, setFlags] = useState<OrderFlags>(NO_FLAGS);
  const [submitting, setSubmitting] = useState(false);

  // "SYMBOL@VENUE" for the confirmation text, from the row InstrumentSelect
  // handed up — real for any instrument the user could have picked, since it
  // is that same picked row, not a lookup against a capped/alphabetical list.
  const instrumentLabel = selectedInstrument
    ? `${selectedInstrument.symbol}@${selectedInstrument.venue}`
    : (instrumentId ?? "");

  const portfolioLabel = tradeable.find((p) => p.portfolio_id === portfolioId)?.code ?? (portfolioId ?? "");

  // The venue the order goes to: the chosen account, else the only eligible one.
  const eligible = venues.data?.filter((v) => v.eligible) ?? [];
  const venue =
    eligible.find((v) => v.account_id === selectedAccountId) ?? (eligible.length === 1 ? eligible[0] : null);
  const placement = venue ? placementFor(venue, orderType) : null;
  const refused = placement === "refused";
  // A synthetic stop is held by the OMS and must be good till canceled.
  const ocoStopSynthetic = adv.oco && adv.ocoType === "stop" && venue !== null && placementFor(venue, "stop") === "synthetic";
  // An algo parent is held by the OMS and stored good till canceled.
  const algoAllowed = algoOffered(orderType, adv, plan !== null && allocateOffered(tradeable.find((p) => p.portfolio_id === portfolioId), orderType, adv));
  const algoShown = algoOffered(orderType, adv, false);
  const algoActive = algoAllowed && algo.kind !== "none";
  const algoProblems = algoActive ? algoErrors(algo, Date.now()) : [];
  const forcedGtc = placement === "synthetic" || ocoStopSynthetic || algoActive;
  const effectiveTif: TimeInForce = pickTif(orderType, tif, forcedGtc);
  const hasAccount = eligible.some((v) => v.account_id === selectedAccountId);
  const stopOnly = orderType === "stop" || orderType === "stop_limit";
  const problem = advancedProblem(orderType, adv, limitPrice, { side, hasAccount });
  // Reduce-only and post-only: single orders on a venue that takes them.
  const singleOrder = !algoActive && plan === null && !adv.oco && !adv.takeProfit && !adv.stopLoss;
  const offeredFlags = flagsOffered(venue, orderType, effectiveTif, singleOrder);
  const sentFlags = flagsSent(flags, offeredFlags);

  // Allocate needs can_allocate on the chosen portfolio and a plain market or limit order.
  // The server checks again (403 without the grant).
  const chosen = tradeable.find((p) => p.portfolio_id === portfolioId);
  const canAllocate = allocateOffered(chosen, orderType, adv);
  const activePlan = canAllocate ? plan : null;
  const children = childChoices(tradeable, portfolioId);
  const childCode = (id: string) => children.find((p) => p.portfolio_id === id)?.code ?? id;
  const planBad = activePlan ? planProblem(activePlan, Number(quantity), childCode) !== null : false;

  const canConfirm =
    !planBad &&
    !!portfolioId &&
    !!instrumentId &&
    Number(quantity) > 0 &&
    !refused &&
    problem === null &&
    algoProblems.length === 0 &&
    (orderType === "market" || orderType === "stop" || orderType === "trailing_stop" || Number(limitPrice) > 0);

  // Quantity × limit price only — there is no live quote feed wired into this
  // screen, so a market order has no reference price to estimate against.
  // Never invented from a stale or unrelated price: null means "not shown",
  // not "zero".
  const notional =
    (orderType === "limit" || orderType === "stop_limit") && Number(quantity) > 0 && Number(limitPrice) > 0
      ? Number(quantity) * Number(limitPrice)
      : null;

  // Clears every field AND rolls the idempotency key. Called both for an
  // explicit reset and right after a submit lands (success or the 409 that
  // means "already landed") — a ticket that starts a new order must never
  // carry a key that already identifies a previous one.
  function reset() {
    setInstrumentId(null);
    setSelectedInstrument(null);
    setSelectedAccountId(null);
    setSide("buy");
    setQuantity("");
    setOrderType("market");
    setTif("day");
    setLimitPrice("");
    setAdv(EMPTY_ADVANCED);
    setPlan(null);
    setAlgo(EMPTY_ALGO);
    setFlags(NO_FLAGS);
    setOtherOrderId(crypto.randomUUID());
    setOrderId(crypto.randomUUID());
  }

  async function confirmSubmit() {
    setSubmitting(true);
    try {
      const accountId =
        venues.data?.find((v) => v.eligible && v.account_id === selectedAccountId)?.account_id ?? undefined;
      const outcome = await submitOrder({
        orderId,
        clientOrderId: orderId,
        portfolioId: portfolioId!,
        accountId,
        instrumentId: instrumentId!,
        side,
        quantity: Number(quantity),
        timeInForce: effectiveTif,
        ...orderFields(orderType, limitPrice, adv),
        contingency: contingencyFor(adv, {
          otherOrderId,
          portfolio_id: portfolioId!,
          account_id: accountId,
          instrument_id: instrumentId!,
          side,
          quantity: Number(quantity),
          time_in_force: effectiveTif,
        }),
        allocation: activePlan ? allocationBody(activePlan) : undefined,
        algo: algoActive ? (algoBody(algo) ?? undefined) : undefined,
        reduceOnly: sentFlags.reduceOnly,
        postOnly: sentFlags.postOnly,
      });

      switch (outcome.kind) {
        case "sent":
          notify({
            color: "green",
            title: "Order sent",
            message: `${side === "buy" ? "Buy" : "Sell"} ${quantity} ${instrumentLabel}`,
          });
          setConfirmOpen(false);
          onSubmitted(orderId);
          reset();
          break;
        case "idempotent_live":
          notify({
            color: "green",
            title: "Order sent",
            message: `${side === "buy" ? "Buy" : "Sell"} ${quantity} ${instrumentLabel} — status ${outcome.status}.`,
          });
          setConfirmOpen(false);
          onSubmitted(orderId);
          reset();
          break;
        case "idempotent_recorded":
          notify({
            color: "amber",
            title: "Order NOT sent",
            message: `This order id already exists and is still \`submitted\`. ${RECORDED_NOT_ROUTED}`,
            autoClose: false,
          });
          setConfirmOpen(false);
          onSubmitted(orderId);
          reset();
          break;
        case "idempotent_terminal":
          notify({
            color: "red",
            title: `Order NOT sent — already ${outcome.status}`,
            message: `An order with this id already exists and its status is ${outcome.status}. See the blotter.`,
            autoClose: false,
          });
          setConfirmOpen(false);
          onSubmitted(orderId);
          reset();
          break;
        case "idempotent_unknown":
          notify({
            color: "amber",
            title: "Already submitted — status unknown",
            message:
              "An order with this id already exists, but reading it back failed. " +
              "Check the blotter before sending anything else.",
            autoClose: false,
          });
          setConfirmOpen(false);
          onSubmitted(orderId);
          reset();
          break;
        case "rejected":
          notify({ color: "red", title: "Rejected", message: algoActive ? algoRefusalText(outcome.message) : refusalText(outcome.message), autoClose: algoActive ? false : undefined });
          break;
        case "broker_rejected":
          notify({
            color: "red",
            title: "Broker rejected — order NOT sent",
            message: `${outcome.message} ${RECORDED_NOT_ROUTED}`,
            autoClose: false,
          });
          onSubmitted(orderId);
          break;
        case "no_broker":
          notify({
            color: "amber",
            title: "No broker configured — order NOT sent",
            message: `An operator needs to configure a broker connection. ${RECORDED_NOT_ROUTED}`,
            autoClose: false,
          });
          onSubmitted(orderId);
          break;
        case "not_permitted":
          // portfolios is already filtered to can_trade above, so this
          // should be unreachable. Presented as a bug to report, not a
          // routine rejection.
          notify({
            color: "red",
            title: "Not permitted",
            message: "This portfolio is not tradeable by your account. Please report this.",
          });
          break;
        case "unknown_error":
          notify({ message: algoActive ? algoRefusalText(outcome.message) : refusalText(outcome.message), color: "red" });
          break;
      }
    } finally {
      setSubmitting(false);
    }
  }

  // A trader with no tradeable portfolio is never shown a ticket they cannot
  // submit (the spec's rule for a view-only trader). Showing the form with an
  // empty portfolio dropdown invites them to fill it in and discover at the
  // confirmation that there is nothing to send it against.
  if (tradeable.length === 0) {
    return (
      <section className="flex flex-col gap-2 rounded-md border bg-card p-3">
        <h2 className="text-base font-semibold">Order ticket</h2>
        <p className="text-muted-foreground">
          None of your portfolios can be traded.
        </p>
      </section>
    );
  }

  return (
    <section className="flex flex-col gap-3 rounded-md border bg-card p-3">
      <h2 className="text-base font-semibold">Order ticket</h2>

      <Select
        label="Portfolio"
        placeholder="Select portfolio"
        required
        data={tradeable.map((p) => ({ value: p.portfolio_id, label: p.code }))}
        value={portfolioId}
        onChange={setPortfolioId}
      />

      {/* The instrument is picked once, in the header search above ("/"). */}
      <FormRow label="Instrument">
        {selectedInstrument ? (
          <div className="text-sm">
            <span className="font-semibold">{selectedInstrument.symbol}</span>
            <span className="text-muted-foreground"> · {selectedInstrument.venue}{selectedInstrument.name ? ` · ${selectedInstrument.name}` : ""}</span>
          </div>
        ) : (
          <div className="text-sm text-muted-foreground">—</div>
        )}
      </FormRow>

      {venues.data && venues.data.length > 0 && (
        <Select
          label="Venue"
          placeholder="Default (portfolio's own account)"
          // Every option needs a UNIQUE value. Eligible rows always carry a
          // real account_id (see classify_venue in src/handlers.rs), but
          // ineligible rows all have account_id: null. Give each ineligible
          // row its own synthetic, collision-free value; it is never sent
          // anywhere (see selectedAccountId's uses below, which only ever
          // treat it as a real account id when it matches an ELIGIBLE row).
          data={venues.data.map((v) => ({
            value: v.account_id ?? `none:${v.broker_code}:${v.broker_connection_code ?? ""}`,
            label: `${v.broker_code}${v.environment ? ` (${v.environment})` : ""}${
              !v.eligible && v.reason ? ` — ${v.reason}` : ""
            }`,
            disabled: !v.eligible,
          }))}
          value={selectedAccountId}
          onChange={setSelectedAccountId}
          clearable
        />
      )}

      <SideSelector value={side} onChange={setSide} />

      <NumberInput label="Quantity" required min={0} value={quantity} onChange={setQuantity} />

      <div className="grid grid-cols-2 gap-2">
        {(orderType === "market" || orderType === "limit") && (
          <Select
            label="Order type"
            data={[
              { value: "market", label: "Market" },
              { value: "limit", label: "Limit" },
            ]}
            value={orderType}
            onChange={(v) => v && setOrderType(v as OrderType)}
          />
        )}
        <Select
          label="Time in force"
          disabled={forcedGtc}
          data={[
            { value: "day", label: "Day" },
            { value: "gtc", label: "GTC" },
            { value: "ioc", label: "IOC", disabled: stopOnly },
            { value: "fok", label: "FOK", disabled: stopOnly },
          ]}
          value={effectiveTif}
          onChange={(v) => v && setTif(v as TimeInForce)}
        />
      </div>

      {(orderType === "limit" || orderType === "stop_limit") && (
        <NumberInput label="Limit price" required min={0} step={0.0001} value={limitPrice} onChange={setLimitPrice} />
      )}

      {(offeredFlags.reduceOnly || offeredFlags.postOnly) && (
        <div className="flex gap-4">
          {offeredFlags.reduceOnly && (
            <Label className="flex items-center gap-2 text-sm font-normal">
              <Checkbox checked={flags.reduceOnly} onCheckedChange={(c) => setFlags((f) => ({ ...f, reduceOnly: c === true }))} />
              Reduce-only
            </Label>
          )}
          {offeredFlags.postOnly && (
            <Label className="flex items-center gap-2 text-sm font-normal">
              <Checkbox checked={flags.postOnly} onCheckedChange={(c) => setFlags((f) => ({ ...f, postOnly: c === true }))} />
              Post-only
            </Label>
          )}
        </div>
      )}

      <AdvancedOrder
        venue={venue} orderType={orderType} value={adv} onChange={setAdv} onOrderType={setOrderType}
        showOrderFields={!algoActive}
        summary={algoActive ? algo.kind.toUpperCase() : activePlan ? "Allocate" : null}
      >
        {algoShown && (
          <AlgoSection value={algo} onChange={setAlgo} errors={algoProblems} disabledReason={activePlan ? ALGO_VS_ALLOCATE : undefined} />
        )}
        {canAllocate && (
          <AllocationPlan portfolios={children} quantity={quantity} value={plan} onChange={setPlan} disabledReason={algoActive ? ALGO_VS_ALLOCATE : undefined} />
        )}
      </AdvancedOrder>
      {problem && <p className="text-xs text-muted-foreground">{problem}</p>}

      {portfolioId && instrumentId && venue?.account_id && (
        <MarginPanel
          portfolioId={portfolioId}
          accountId={venue.account_id}
          instrumentId={instrumentId}
          side={side}
          quantity={Number(quantity)}
          reduceOnly={sentFlags.reduceOnly}
        />
      )}

      {Number(quantity) > 0 && (
        <div className="flex items-center justify-between rounded-md border bg-background px-2.5 py-1.5">
          <span className="text-muted-foreground">Est. notional</span>
          <span className="num font-semibold">
            {notional !== null ? notional.toFixed(2) : "Set by the venue (market order)"}
          </span>
        </div>
      )}

      <div className="flex justify-end gap-2">
        <Button variant="ghost" onClick={reset}>Reset</Button>
        <Button disabled={!canConfirm} onClick={() => setConfirmOpen(true)}>Review order</Button>
      </div>

      {/* The confirmation is the only path to the API: no other button here
          ever calls submitOrder. It restates the resolved order in words so
          the trader confirms what will actually be sent, not just that they
          clicked a button. */}
      <Dialog open={confirmOpen} onOpenChange={(open) => { if (!open && !submitting) setConfirmOpen(false); }}>
        <DialogContent className="sm:max-w-md">
          <DialogHeader><DialogTitle>Confirm order</DialogTitle></DialogHeader>
          <p>
            {side === "buy" ? "Buy" : "Sell"} <span className="num">{quantity}</span> {instrumentLabel}
            {orderType === "limit"
              ? ` · limit ${limitPrice}`
              : orderType === "market"
                ? " · market"
                : ` · ${ORDER_TYPE_LABEL[orderType].toLowerCase()}${adv.stopPrice ? ` ${adv.stopPrice}` : ""}${orderType === "stop_limit" ? ` limit ${limitPrice}` : ""}${orderType === "trailing_stop" ? ` ${adv.trailValue}${adv.trailMode === "percent" ? "%" : ""}` : ""}${placement ? ` (${placement})` : ""}`}
            {adv.takeProfit && ` · take profit ${adv.takeProfit}, stop loss ${adv.stopLoss}`}
            {adv.oco && ` · OCO ${adv.ocoType} ${adv.ocoPrice}`}
            {algoActive && ` · ${algo.kind.toUpperCase()}${algo.kind === "pov" ? ` ${algo.percent} %` : ""} over ${durationLabel(windowSecs(algo, Date.now()))}, ${endNote(algo.completeAtEnd)}`}
            {activePlan && ` · block (${activePlan.mode}: ${activePlan.legs.map((l) => `${childCode(l.portfolio_id)} ${l.weight}`).join(", ")})`} · {effectiveTif} · portfolio {portfolioLabel}
            {selectedAccountId &&
              (() => {
                // Same defensive `eligible` check as the submit payload above
                // — never resolve a synthetic `none:...` value back to a
                // venue. Environment is included: ambiguous otherwise when a
                // portfolio has eligible accounts on both PAPER and LIVE of
                // the same broker, on the last screen before submission.
                const venue = venues.data?.find((v) => v.eligible && v.account_id === selectedAccountId);
                return venue ? ` · via ${venue.broker_code}${venue.environment ? ` (${venue.environment})` : ""}` : "";
              })()}
            {notional !== null && ` · est. notional ${notional.toFixed(2)}`}
            {flagsConfirmText(sentFlags)}
          </p>
          <DialogFooter>
            <Button variant="outline" onClick={() => setConfirmOpen(false)} disabled={submitting}>Cancel</Button>
            <Button
              className={side === "buy" ? "bg-buy text-primary-foreground hover:bg-buy/90" : "bg-sell text-primary-foreground hover:bg-sell/90"}
              disabled={submitting}
              onClick={confirmSubmit}
            >
              {submitting ? "Sending…" : `Confirm ${side}`}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </section>
  );
}
