import { useState } from "react";
import { Button } from "@/components/ui/button";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Dialog, DialogContent, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Spinner } from "../common";
import { Pill } from "../status";
import { useResume, useRiskStatus } from "../../api/hooks";
import { useSession } from "../../shell/session";
import { killScopes } from "../../risk";

/** Halted portfolios and people with Resume, and the last risk events. */
export function RiskStatus() {
  const { me } = useSession();
  const status = useRiskStatus();
  const resume = useResume();
  const mayResume = killScopes(me).length > 0;
  const s = status.data;
  if (!s) return <Spinner />;
  const halted = s.portfolios.filter((p) => p.state !== "ACTIVE");
  const nothing = halted.length === 0 && s.halted_principals.length === 0;

  return (
    <div className="flex flex-col gap-3">
      <div className="rounded-md border">
        <Table>
          <TableHeader>
            <TableRow><TableHead>Who</TableHead><TableHead>State</TableHead><TableHead /></TableRow>
          </TableHeader>
          <TableBody>
            {halted.map((p) => (
              <TableRow key={p.portfolio_id}>
                <TableCell>Portfolio {p.code}</TableCell>
                <TableCell><Pill tone="sell">{p.state}</Pill></TableCell>
                <TableCell className="text-right">
                  {mayResume && (
                    <Button size="xs" variant="secondary" disabled={resume.isPending}
                      onClick={() => resume.mutate({ portfolio_id: p.portfolio_id })}>Resume</Button>
                  )}
                </TableCell>
              </TableRow>
            ))}
            {s.halted_principals.map((h) => (
              <TableRow key={h.principal_id}>
                <TableCell>{h.principal_id === me.principal_id ? "You" : `Person ${h.principal_id.slice(0, 8)}`}</TableCell>
                <TableCell><Pill tone="sell">HALTED</Pill></TableCell>
                <TableCell className="text-right">
                  {mayResume && (
                    <Button size="xs" variant="secondary" disabled={resume.isPending}
                      onClick={() => resume.mutate({ principal_id: h.principal_id })}>Resume</Button>
                  )}
                </TableCell>
              </TableRow>
            ))}
            {nothing && (
              <TableRow><TableCell colSpan={3} className="py-4 text-center text-muted-foreground">Nothing is halted.</TableCell></TableRow>
            )}
          </TableBody>
        </Table>
      </div>
      <div className="rounded-md border">
        <Table>
          <TableHeader>
            <TableRow><TableHead>When</TableHead><TableHead>Action</TableHead><TableHead>Scope</TableHead><TableHead>Cancelled</TableHead><TableHead>Detail</TableHead></TableRow>
          </TableHeader>
          <TableBody>
            {s.events.map((e) => (
              <TableRow key={e.id}>
                <TableCell>{new Date(e.at).toLocaleString()}</TableCell>
                <TableCell>{e.action}{e.flatten ? " + flatten" : ""}</TableCell>
                <TableCell>{e.scope}</TableCell>
                <TableCell>{e.cancelled}</TableCell>
                <TableCell>{e.detail ?? "—"}</TableCell>
              </TableRow>
            ))}
            {s.events.length === 0 && (
              <TableRow><TableCell colSpan={5} className="py-4 text-center text-muted-foreground">No risk events.</TableCell></TableRow>
            )}
          </TableBody>
        </Table>
      </div>
    </div>
  );
}

/** Top-bar button that opens the status; shows how many halts there are. */
export function RiskStatusButton() {
  const { me } = useSession();
  const [open, setOpen] = useState(false);
  const status = useRiskStatus();
  if (killScopes(me).length === 0) return null;
  const count = (status.data?.portfolios.filter((p) => p.state !== "ACTIVE").length ?? 0) + (status.data?.halted_principals.length ?? 0);
  return (
    <>
      <Button size="xs" variant="outline" onClick={() => setOpen(true)}>Risk{count > 0 ? ` (${count} halted)` : ""}</Button>
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent className="sm:max-w-3xl">
          <DialogHeader><DialogTitle>Risk status</DialogTitle></DialogHeader>
          <RiskStatus />
        </DialogContent>
      </Dialog>
    </>
  );
}
