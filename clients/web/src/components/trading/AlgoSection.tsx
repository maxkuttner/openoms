import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { FormRow, Notice } from "../common";
import { NumberInput, Select } from "../form";
import {
  ALGO_KINDS, DEFAULT_SLICE_SECS, MAX_PERCENT, QUICK_ENDS, durationLabel, quickEnd,
  sliceCount, windowSecs, type AlgoForm, type AlgoKind,
} from "../../algos";

const NONE = "none";

/**
 * The algo of a parent order: TWAP, VWAP or POV over a window.
 * The caller hides it for stop, trailing, contingent and block orders.
 * `errors` come from algoErrors; they show once the user has chosen an algo.
 */
export function AlgoSection({
  value, onChange, errors, disabledReason,
}: {
  value: AlgoForm;
  onChange: (value: AlgoForm) => void;
  errors: string[];
  /** Set when another choice rules the algo out: the Algo field is disabled and shows this on hover. */
  disabledReason?: string;
}) {
  const set = (patch: Partial<AlgoForm>) => onChange({ ...value, ...patch });
  const on = value.kind !== NONE;
  const now = Date.now();
  const window = windowSecs(value, now);
  const slices = sliceCount(value, now);

  return (
    <div className="flex flex-col gap-2 rounded-md border bg-background p-2">
      <div title={disabledReason}>
      <Select
        label="Algo"
        disabled={disabledReason !== undefined}
        data={[{ value: NONE, label: "None" }, ...ALGO_KINDS]}
        value={value.kind}
        // POV's percent is dropped when another kind is chosen.
        onChange={(k) => k && set({ kind: k as AlgoKind | "none", percent: k === "pov" ? value.percent : "" })}
      />
      </div>
      {on && (
        <>
          <FormRow label="Start (empty is now)">
            <Input type="datetime-local" className="num h-8" value={value.start} onChange={(e) => set({ start: e.currentTarget.value })} />
          </FormRow>
          <FormRow label="End">
            <Input type="datetime-local" className="num h-8" value={value.end} onChange={(e) => set({ end: e.currentTarget.value })} />
            <div className="flex gap-1">
              {QUICK_ENDS.map((q) => (
                <Button key={q.value} type="button" size="xs" variant="outline" onClick={() => set({ end: quickEnd(q.value, value, Date.now()) })}>
                  {q.label}
                </Button>
              ))}
            </div>
          </FormRow>
          <NumberInput
            label="Slice interval (seconds)"
            min={10}
            step={1}
            placeholder={String(DEFAULT_SLICE_SECS)}
            value={value.sliceSecs}
            onChange={(v) => set({ sliceSecs: String(v) })}
          />
          {value.kind === "pov" && (
            <NumberInput
              label="Participation (% of market volume)"
              required
              min={0}
              max={MAX_PERCENT}
              value={value.percent}
              onChange={(v) => set({ percent: String(v) })}
            />
          )}
          <Label className="flex items-center gap-2 text-sm font-normal">
            <Checkbox checked={value.completeAtEnd} onCheckedChange={(c) => set({ completeAtEnd: c === true })} />
            Complete at end
          </Label>
          {window > 0 && slices > 0 && (
            <p className="text-xs text-muted-foreground">
              About {slices} slices over {durationLabel(window)}.
            </p>
          )}
          {errors.length > 0 && <Notice tone="warning">{errors.join(" ")}</Notice>}
        </>
      )}
    </div>
  );
}
