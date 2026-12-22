import { useState } from "react";
import { Drawer } from "../../components/overlay";
import { CrudResource } from "../../components/CrudResource";
import { statusOptions } from "../../lifecycle";
import { api } from "../../api/client";
import { useList } from "../../api/hooks";
import { autoCode, environmentOptions, venueOptions, type Venue } from "../../venues";
import { CredentialsPanel } from "../../components/CredentialsPanel";
import { StreamHealthStrip } from "../../components/StreamHealthStrip";
import { UniverseStatus } from "../../components/UniverseStatus";
import { ReconPanel } from "../../components/ReconPanel";
import type { BrokerConnection } from "../../api/types";

const STATUS = statusOptions("brokerConnection");

export function BrokerConnectionsPage() {
  const [selected, setSelected] = useState<BrokerConnection | null>(null);
  const [recon, setRecon] = useState<BrokerConnection | null>(null);
  const venues = useList<Venue>("/admin/venues").data ?? [];
  const venueOf = (code: string) => venues.find((v) => v.code === code);

  return (
    <div className="flex flex-col gap-4">
      <StreamHealthStrip
        kind="execution"
        title="Live execution streams"
        emptyText="No execution streams — no broker credentials configured in this process."
      />
      <CrudResource
      title="Broker connections"
      path="/admin/broker-connections"
      idKey="code"
      editable
      lifecycle={{ resource: "brokerConnection", afterChange: () => api.post("/admin/connections/reload", {}) }}
      derive={(previous, next) => ({ code: autoCode(previous as any, next as any) })}
      // Credentials are the next step for a new connection, so open them.
      onCreated={(row: BrokerConnection) => setSelected(row)}
      noun={{ one: "broker connection", many: "broker connections" }}
      actions={[
        { label: "Credentials", onSelect: (row: BrokerConnection) => setSelected(row) },
        { label: "Reconciliation", onSelect: (row: BrokerConnection) => setRecon(row) },
      ]}
      columns={[
        { key: "code", label: "Code" },
        { key: "broker_code", label: "Broker", filter: "list" },
        { key: "environment", label: "Environment", filter: "list" },
        { key: "status", label: "Status" },
        {
          key: "universe",
          label: "Instrument universe",
          noSort: true,
          render: (row: BrokerConnection) => <UniverseStatus code={row.code} broker={row.broker_code} environment={row.environment} />,
        },
      ]}
      fields={[
        {
          name: "broker_code",
          label: "Venue",
          type: "select",
          required: true,
          inEdit: false,
          options: venueOptions(venues),
        },
        {
          name: "environment",
          label: "Environment",
          type: "select",
          required: true,
          options: (values) => environmentOptions(venueOf(values.broker_code)),
        },
        {
          name: "code",
          label: "Code",
          required: true,
          inEdit: false,
        },
        { name: "status", label: "Status", type: "select", required: true, options: STATUS, default: "ACTIVE" },
      ]}
      />

      <Drawer open={!!selected} onClose={() => setSelected(null)} title={selected ? `Credentials — ${selected.code}` : ""} className="sm:max-w-md">
        {selected && (
          <CredentialsPanel
            kind="broker"
            code={selected.code}
            providerCode={selected.broker_code}
            environment={selected.environment}
          />
        )}
      </Drawer>

      <Drawer open={!!recon} onClose={() => setRecon(null)} title={recon ? `Reconciliation — ${recon.code}` : ""} className="sm:max-w-lg">
        {recon && <ReconPanel connection={recon} venues={venues} />}
      </Drawer>
    </div>
  );
}
