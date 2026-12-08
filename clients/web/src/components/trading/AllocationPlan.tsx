import { Plus, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import { Switch } from "@/components/ui/switch";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { NumberInput, Select } from "../form";
import { Notice } from "../common";
import {
  MODE_LABEL, fmtNum, planProblem, planShares, planSum, residualIndex,
  type AllocationMode, type AllocationPlanValue, type PlanLeg,
} from "../../allocations";
import { numeric } from "./table";

const NEW_PLAN: AllocationPlanValue = { mode: "percent", legs: [{ portfolio_id: "", weight: 0 }] };
const WEIGHT_HEAD: Record<AllocationMode, string> = { fixed: "Quantity", percent: "Percent", weight: "Weight" };

/**
 * The plan of a block order: which portfolios get the fill, and by what rule.
 * `portfolios` are the allowed children. `value` is null while Allocate is off.
 * The shares shown are estimates from the ordered quantity: the server splits
 * what was filled, in whole lots.
 */
export function AllocationPlan({
  portfolios, quantity, value, onChange,
}: {
  portfolios: { portfolio_id: string; code: string }[];
  quantity: number | string;
  value: AllocationPlanValue | null;
  onChange: (value: AllocationPlanValue | null) => void;
}) {
  const qty = Number(quantity);
  const nameOf = (id: string) => portfolios.find((p) => p.portfolio_id === id)?.code ?? id;

  const switchRow = (
    <label className="flex items-center justify-between gap-2 text-sm font-medium">
      Allocate
      <Switch checked={value !== null} onCheckedChange={(on) => onChange(on ? NEW_PLAN : null)} />
    </label>
  );
  if (!value) return switchRow;

  const setLeg = (i: number, patch: Partial<PlanLeg>) =>
    onChange({ ...value, legs: value.legs.map((l, j) => (j === i ? { ...l, ...patch } : l)) });
  const setResidual = (i: number) =>
    onChange({ ...value, legs: value.legs.map((l, j) => ({ ...l, residual: j === i })) });
  const problem = planProblem(value, qty, nameOf);
  const shares = planShares(value, qty);
  const { want, got } = planSum(value, qty);
  const taken = new Set(value.legs.map((l) => l.portfolio_id));
  const rest = residualIndex(value.legs);

  return (
    <div className="flex flex-col gap-2 rounded-md border bg-background p-2">
      {switchRow}
      <Select
        label="Split by"
        data={(Object.keys(MODE_LABEL) as AllocationMode[]).map((m) => ({ value: m, label: MODE_LABEL[m] }))}
        value={value.mode}
        onChange={(m) => m && onChange({ ...value, mode: m as AllocationMode })}
      />
      <RadioGroup value={String(rest)} onValueChange={(v) => setResidual(Number(v))}>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Portfolio</TableHead>
              <TableHead className="text-right">{WEIGHT_HEAD[value.mode]}</TableHead>
              <TableHead className="text-right">≈ Share</TableHead>
              <TableHead title="Takes the rounding rest">Rest</TableHead>
              <TableHead />
            </TableRow>
          </TableHeader>
          <TableBody>
            {value.legs.map((l, i) => (
              <TableRow key={i}>
                <TableCell className="min-w-32">
                  <Select
                    placeholder="Portfolio"
                    data={portfolios.map((p) => ({ value: p.portfolio_id, label: p.code, disabled: taken.has(p.portfolio_id) && p.portfolio_id !== l.portfolio_id }))}
                    value={l.portfolio_id || null}
                    onChange={(id) => setLeg(i, { portfolio_id: id ?? "" })}
                  />
                </TableCell>
                <TableCell className="w-24">
                  <NumberInput min={0} value={l.weight || ""} onChange={(v) => setLeg(i, { weight: Number(v) || 0 })} />
                </TableCell>
                <TableCell className={numeric}>{shares ? fmtNum(shares[i]) : "—"}</TableCell>
                <TableCell>
                  <RadioGroupItem value={String(i)} aria-label={`${l.portfolio_id ? nameOf(l.portfolio_id) : "Leg " + (i + 1)} takes the rest`} />
                </TableCell>
                <TableCell>
                  <Button type="button" size="xs" variant="ghost" aria-label="Remove leg" disabled={value.legs.length === 1}
                    onClick={() => onChange({ ...value, legs: value.legs.filter((_, j) => j !== i) })}>
                    <X className="size-3.5" />
                  </Button>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </RadioGroup>
      <div className="flex items-center justify-between">
        <Button type="button" size="xs" variant="outline"
          onClick={() => onChange({ ...value, legs: [...value.legs, { portfolio_id: "", weight: 0 }] })}>
          <Plus className="size-3.5" /> Add portfolio
        </Button>
        {want !== null && (
          <span className="num text-xs text-muted-foreground">
            {fmtNum(got)} of {fmtNum(want)}{value.mode === "percent" ? " %" : ""}
          </span>
        )}
      </div>
      {problem && <Notice tone="warning">{problem}</Notice>}
      <p className="text-xs text-muted-foreground">
        The shares are estimates. The block is split when it is done, on the filled quantity in whole lots. The rest leg takes what the rounding leaves.
      </p>
    </div>
  );
}
