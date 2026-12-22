import { useState } from "react";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { ListView, type ListColumn } from "../components/ListView";
import { SampleBadge } from "../components/market/SampleBadge";
import { Pill } from "../components/status";
import { sampleEvents, type BusEvent, type EventsSource } from "../sampleFeeds";
import { KafkaEvents } from "./KafkaEvents";

/** Message bus events (sample until they exist) and the live Kafka messages. */
export function EventsPage({ source = sampleEvents }: { source?: EventsSource }) {
  const [stream, setStream] = useState<"bus" | "published">("bus");
  const rows = source.events("bus", "");
  const tabs = (
    <Tabs value={stream} onValueChange={(v) => setStream(v as "bus" | "published")}>
      <TabsList><TabsTrigger value="bus">Message bus</TabsTrigger><TabsTrigger value="published">Published (Kafka)</TabsTrigger></TabsList>
    </Tabs>
  );
  if (stream === "published") return <KafkaEvents tabs={tabs} />;
  const columns: ListColumn<BusEvent>[] = [
    { id: "at", label: "Time", value: (e) => e.at, cell: (e) => <span className="num text-muted-foreground">{e.at.slice(11, 23)}</span> },
    { id: "topic", label: "Topic", value: (e) => e.topic, filter: "list", cell: (e) => <Pill tone="warn" className="font-mono">{e.topic}</Pill> },
    { id: "key", label: "Key", value: (e) => e.key, filter: "text", className: "font-mono text-xs" },
    { id: "summary", label: "Summary", value: (e) => e.summary, filter: "text" },
  ];
  return (
    <ListView
      id="events-bus"
      rows={rows}
      columns={columns}
      rowKey={(e) => `${e.at}${e.topic}${e.key}`}
      noun={{ one: "event", many: "events" }}
      search={(e) => `${e.topic} ${e.key} ${e.summary}`}
      searchPlaceholder="Topic, key…"
      initialSort={{ id: "at", dir: "desc" }}
      tools={<>{tabs}{source.sample && <SampleBadge />}</>}
      empty="No events."
    />
  );
}
