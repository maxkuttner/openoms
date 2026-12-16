import { useState } from "react";
import { ChevronDown } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { NumberInput, Select } from "../form";
import { EMPTY_ADVANCED, type AdvancedState, type OrderType, type VenueInfo } from "./types";
import { ORDER_TYPE_LABEL, REFUSED_REASON, placementFor } from "./advanced";

export { placementFor };

import { ADVANCED_OPEN_BY_DEFAULT } from "./advancedDefaults";

const TYPES: OrderType[] = ["market", "limit", "stop", "stop_limit", "trailing_stop"];

export function AdvancedOrder(props: {
  /** The venue the order will go to; null when the ticket cannot tell yet. */
  venue: VenueInfo | null;
  orderType: OrderType;
  value: AdvancedState;
  onChange: (v: AdvancedState) => void;
  onOrderType: (t: OrderType) => void;
  /** False while an algo is chosen: the order-type fields then stay hidden. */
  showOrderFields?: boolean;
  /** Shown on the trigger while closed, e.g. "TWAP" or "Allocate". */
  summary?: string | null;
  /** The algo and allocation sections. */
  children?: React.ReactNode;
}) {
  const { venue, orderType, value, onChange, onOrderType, showOrderFields = true, summary = null, children } = props;
  const [open, setOpen] = useState(ADVANCED_OPEN_BY_DEFAULT);
  const set = (patch: Partial<AdvancedState>) => onChange({ ...value, ...patch });
  const placement = venue ? placementFor(venue, orderType) : null;

  // Closing drops every advanced field and goes back to the simple ticket.
  function toggle(next: boolean) {
    setOpen(next);
    if (!next) {
      onChange(EMPTY_ADVANCED);
      if (orderType !== "market" && orderType !== "limit") onOrderType("market");
    }
  }

  return (
    <Collapsible open={open} onOpenChange={toggle} className="flex flex-col gap-2">
      <CollapsibleTrigger asChild>
        <Button type="button" variant="ghost" size="sm" className="justify-between px-1">
          {summary && !open ? `Advanced · ${summary}` : "Advanced"}
          <ChevronDown className={open ? "size-3.5 rotate-180" : "size-3.5"} />
        </Button>
      </CollapsibleTrigger>
      <CollapsibleContent className="flex flex-col gap-2">
        {showOrderFields && <>
        <div className="flex items-end gap-2">
          <div className="flex-1">
            <Select
              label="Order type"
              data={TYPES.map((t) => {
                const refused = venue !== null && placementFor(venue, t) === "refused";
                return { value: t, label: refused ? `${ORDER_TYPE_LABEL[t]} (not on this venue)` : ORDER_TYPE_LABEL[t], disabled: refused };
              })}
              value={orderType}
              onChange={(v) => v && onOrderType(v as OrderType)}
            />
          </div>
          {placement && placement !== "refused" && (
            <Badge variant={placement === "native" ? "secondary" : "outline"} title={placement === "native" ? "The venue holds this order." : "The OMS holds this order and sends it when it triggers."}>
              {placement}
            </Badge>
          )}
        </div>
        {placement === "refused" && <p className="text-xs text-destructive">{REFUSED_REASON}</p>}

        {(orderType === "stop" || orderType === "stop_limit") && (
          <NumberInput label="Stop price" required min={0} step={0.0001} value={value.stopPrice}
            onChange={(v) => set({ stopPrice: String(v) })} />
        )}

        {orderType === "trailing_stop" && (
          <div className="grid grid-cols-2 gap-2">
            <Select label="Trail by" data={[{ value: "amount", label: "Amount" }, { value: "percent", label: "Percent" }]}
              value={value.trailMode} onChange={(v) => v && set({ trailMode: v as AdvancedState["trailMode"] })} />
            <NumberInput label={value.trailMode === "amount" ? "Trail amount" : "Trail percent"} required min={0}
              value={value.trailValue} onChange={(v) => set({ trailValue: String(v) })} />
          </div>
        )}

        <div className="grid grid-cols-2 gap-2">
          <NumberInput label="Take profit" min={0} step={0.0001} value={value.takeProfit}
            disabled={value.oco} onChange={(v) => set({ takeProfit: String(v) })} />
          <NumberInput label="Stop loss" min={0} step={0.0001} value={value.stopLoss}
            disabled={value.oco} onChange={(v) => set({ stopLoss: String(v) })} />
        </div>

        {venue && (value.oco || value.takeProfit.trim() !== "") && (
          <div className="flex items-center gap-2 text-xs text-muted-foreground">
            {value.oco ? "OCO" : "Bracket"}:
            <Badge variant="outline">{venue.native_contingencies.includes(value.oco ? "oco" : "bracket") ? "native" : "linked"}</Badge>
          </div>
        )}
        <div className="flex items-center gap-2">
          <Switch id="adv-oco" checked={value.oco}
            onCheckedChange={(on) => set({ oco: on, takeProfit: on ? "" : value.takeProfit, stopLoss: on ? "" : value.stopLoss })} />
          <Label htmlFor="adv-oco">OCO: add a second order, one cancels the other</Label>
        </div>
        {value.oco && (
          <div className="grid grid-cols-2 gap-2">
            <Select label="Second order" data={[{ value: "limit", label: "Limit" }, { value: "stop", label: "Stop" }]}
              value={value.ocoType} onChange={(v) => v && set({ ocoType: v as AdvancedState["ocoType"] })} />
            <NumberInput label="Second order price" required min={0} step={0.0001}
              value={value.ocoPrice} onChange={(v) => set({ ocoPrice: String(v) })} />
          </div>
        )}
        </>}
        {children}
      </CollapsibleContent>
    </Collapsible>
  );
}
