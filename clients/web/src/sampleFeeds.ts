// Events behind a small interface. There is no message-bus listing or Kafka
// publishing yet, so the only implementation is a fixed sample; the screen shows
// a "Sample data" badge.

export type BusEvent = { at: string; topic: string; key: string; summary: string; stream: "bus" | "published" };
export interface EventsSource { sample: boolean; events(stream: BusEvent["stream"], q: string): BusEvent[] }

const EVENTS: BusEvent[] = [
  { at: "2026-11-23T10:42:11.204Z", topic: "order.filled", key: "ord-8f21", summary: "BTCUSDT BUY 0.01 @ 61,004.5", stream: "bus" },
  { at: "2026-11-23T10:42:11.198Z", topic: "fill.booked", key: "ord-8f21", summary: "Booked into MAIN", stream: "bus" },
  { at: "2026-11-23T10:42:10.951Z", topic: "order.acked", key: "ord-8f21", summary: "Venue accepted", stream: "bus" },
  { at: "2026-11-23T10:42:10.902Z", topic: "order.new", key: "ord-8f21", summary: "Limit BUY 0.01 BTCUSDT", stream: "bus" },
  { at: "2026-11-23T10:41:03.440Z", topic: "order.partial", key: "ord-7c09", summary: "ETHUSDT SELL 0.10 of 0.25", stream: "bus" },
  { at: "2026-11-23T10:40:00.000Z", topic: "job.run", key: "recon-orders", summary: "Order recon started", stream: "bus" },
  { at: "2026-11-23T10:39:12.333Z", topic: "reported.batch", key: "abc-1a2b3c4d5e6f", summary: "5 fills, 5 breaks", stream: "bus" },
  { at: "2026-11-23T10:42:11.210Z", topic: "oms.fills", key: "ord-8f21", summary: "Published to Kafka", stream: "published" },
  { at: "2026-11-23T10:42:10.960Z", topic: "oms.orders", key: "ord-8f21", summary: "Published to Kafka", stream: "published" },
  { at: "2026-11-23T10:41:03.450Z", topic: "oms.fills", key: "ord-7c09", summary: "Published to Kafka", stream: "published" },
];

export const sampleEvents: EventsSource = {
  sample: true,
  events(stream, q) {
    const needle = q.trim().toLowerCase();
    return EVENTS.filter((e) => e.stream === stream && (!needle || [e.key, e.topic, e.summary].join(" ").toLowerCase().includes(needle)));
  },
};
