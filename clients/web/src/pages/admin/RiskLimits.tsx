import { CrudResource } from "../../components/CrudResource";
import { hasGrant } from "../../accessGrants";
import { useSession } from "../../shell/session";

const TRADING_STATE = [
  { value: "ACTIVE", label: "ACTIVE" },
  { value: "REDUCING", label: "REDUCING" },
  { value: "HALTED", label: "HALTED" },
];

export function RiskLimitsPage() {
  const { me } = useSession();
  if (!hasGrant(me, "limits_view")) return <p className="text-muted-foreground">You are not granted to view risk limits.</p>;
  const canSet = hasGrant(me, "limits_set");
  return (
    <div className="flex flex-col gap-6">
      <PortfolioLimits canSet={canSet} />
      <InstrumentLimits canSet={canSet} />
    </div>
  );
}

const BREACH_ACTION = [
  { value: "REDUCING", label: "REDUCING (only reduce)" },
  { value: "HALTED", label: "HALTED (no orders)" },
];

function PortfolioLimits({ canSet }: { canSet: boolean }) {
  return (
    <CrudResource
      title="Portfolio limits"
      path="/admin/portfolio-limits"
      idKey="portfolio_id"
      creatable={false}
      editable={canSet}
      partialPut
      columns={[
        { key: "code", label: "Portfolio" },
        { key: "max_daily_loss", label: "Max daily loss" },
        { key: "max_gross_exposure", label: "Max gross exposure" },
        { key: "max_net_exposure", label: "Max net exposure" },
        { key: "max_open_orders", label: "Max open orders" },
        { key: "breach_action", label: "On breach" },
        { key: "trading_state", label: "State" },
      ]}
      fields={[
        { name: "max_daily_loss", label: "Max daily loss", type: "number", description: () => "In the portfolio currency. Empty clears the limit." },
        { name: "max_gross_exposure", label: "Max gross exposure", type: "number" },
        { name: "max_net_exposure", label: "Max net exposure", type: "number" },
        { name: "max_open_orders", label: "Max open orders", type: "number" },
        { name: "breach_action", label: "On breach", type: "select", options: BREACH_ACTION },
        {
          name: "trading_state",
          label: "Trading state",
          type: "select",
          options: TRADING_STATE,
          description: () => "To lift a halt, set ACTIVE. Going from HALTED to REDUCING is refused: resume first.",
        },
      ]}
    />
  );
}

function InstrumentLimits({ canSet }: { canSet: boolean }) {
  return (
    <CrudResource
      title="Risk limits"
      path="/admin/risk-limits"
      creatable={canSet}
      editable={canSet}
      deletable={canSet}
      columns={[
        { key: "portfolio_id", label: "Portfolio" },
        { key: "instrument_id", label: "Instrument" },
        { key: "trading_state", label: "State" },
        { key: "max_order_quantity", label: "Max order qty" },
        { key: "max_order_notional", label: "Max order $" },
        { key: "max_position_quantity", label: "Max pos qty" },
        { key: "max_position_notional", label: "Max pos $" },
      ]}
      fields={[
        {
          name: "portfolio_id",
          label: "Portfolio",
          type: "select",
          required: true,
          inEdit: false,
          optionsPath: "/admin/portfolios",
          optionValue: "id",
          optionLabel: "code",
        },
        { name: "instrument_id", label: "Instrument", type: "instrument", required: true, inEdit: false },
        { name: "trading_state", label: "Trading state", type: "select", options: TRADING_STATE },
        { name: "max_order_quantity", label: "Max order quantity", type: "number" },
        { name: "max_order_notional", label: "Max order notional", type: "number" },
        { name: "max_position_quantity", label: "Max position quantity", type: "number" },
        { name: "max_position_notional", label: "Max position notional", type: "number" },
      ]}
    />
  );
}
