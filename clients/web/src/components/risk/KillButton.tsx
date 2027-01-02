import { useState } from "react";
import { OctagonX } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import {
  AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription,
  AlertDialogFooter, AlertDialogHeader, AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Dialog, DialogContent, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Select } from "../form";
import { useKill, useRiskStatus } from "../../api/hooks";
import type { KillReport, KillScope } from "../../api/types";
import { SCOPE_LABEL, flattenAllowed, killScopes, killSummary } from "../../risk";

/** Red kill button in the top bar. Asks first; flatten is an explicit, unchecked box. */
export function KillButton() {
  const scopes = killScopes(useRiskStatus().data);
  const [open, setOpen] = useState(false);
  const [scope, setScope] = useState<KillScope>("own");
  const [flatten, setFlatten] = useState(false);
  const [report, setReport] = useState<KillReport | null>(null);
  const kill = useKill((r) => { setOpen(false); setReport(r); });

  if (scopes.length === 0) return null;
  const pick = (s: KillScope) => { setScope(s); if (!flattenAllowed(s)) setFlatten(false); };
  const reopen = (o: boolean) => { setOpen(o); if (o) { setScope(scopes[0]); setFlatten(false); } };

  return (
    <>
      <Button size="xs" variant="destructive" onClick={() => reopen(true)}><OctagonX /> Kill</Button>
      <AlertDialog open={open} onOpenChange={reopen}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Kill switch</AlertDialogTitle>
            <AlertDialogDescription>{killSummary(scope, flatten)}</AlertDialogDescription>
          </AlertDialogHeader>
          <div className="flex flex-col gap-3">
            <Select
              label="Scope"
              data={scopes.map((s) => ({ value: s, label: SCOPE_LABEL[s] }))}
              value={scope}
              onChange={(v) => v && pick(v as KillScope)}
            />
            <label className="flex items-start gap-2">
              <Checkbox
                checked={flatten}
                disabled={!flattenAllowed(scope)}
                onCheckedChange={(on) => setFlatten(on === true)}
                className="mt-0.5"
              />
              <span className="flex flex-col">
                <span>Also flatten positions</span>
                <span className="text-xs text-muted-foreground">
                  {flatten ? "Closes positions with limit orders 5% through the mid, or inside a strategy's price band. Needs a 2FA sign-in." : "Closes positions with limit orders 5% through the mid, or inside a strategy's price band. Not for the \"own\" scope."}
                </span>
              </span>
            </label>
          </div>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              disabled={kill.isPending}
              onClick={(e) => { e.preventDefault(); kill.mutate({ scope, flatten }); }}
            >
              Kill now
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
      <Dialog open={report !== null} onOpenChange={(o) => { if (!o) setReport(null); }}>
        <DialogContent className="sm:max-w-md">
          <DialogHeader><DialogTitle>Kill done</DialogTitle></DialogHeader>
          {report && <ReportView report={report} />}
        </DialogContent>
      </Dialog>
    </>
  );
}

function Failures({ title, items }: { title: string; items: string[] }) {
  if (items.length === 0) return null;
  return (
    <div className="flex flex-col gap-1">
      <span className="font-medium text-sell">{title}</span>
      <ul className="list-disc pl-5 text-xs">{items.map((f, i) => <li key={i}>{f}</li>)}</ul>
    </div>
  );
}

function ReportView({ report }: { report: KillReport }) {
  return (
    <div className="flex flex-col gap-2 text-sm">
      <p>Cancelled orders: {report.cancelled}</p>
      <p>Flatten orders sent: {report.flatten_sent}</p>
      {report.halted_strategies.length > 0 && <p>Halted strategies: {report.halted_strategies.join(", ")}</p>}
      <Failures title="Cancel failures" items={report.cancel_failures} />
      <Failures title="Flatten failures" items={report.flatten_failures} />
    </div>
  );
}
