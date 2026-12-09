// Kafka messages and endpoint health (admin API, src/kafka_events_api.rs).
import { useQuery } from "@tanstack/react-query";
import { api } from "./client";
import { buildQuery, type KafkaFilters } from "../kafkaEvents";

export type KafkaKind = "orders" | "fills" | "positions" | "alerts";
export type KafkaHeader = { key: string; value: string };

export type KafkaMessage = {
  topic: string;
  kind: KafkaKind;
  partition: number;
  offset: number;
  key?: string | null;
  timestamp?: string | null;
  headers: KafkaHeader[];
  payload: unknown;
  payload_is_text: boolean;
  truncated: boolean;
};

export type KafkaPending = {
  topic: string;
  kind: KafkaKind;
  key: string;
  queued_since?: string | null;
  payload: unknown;
  truncated: boolean;
};

export type KafkaTopicError = { topic: string; error: string };

export type KafkaEventsResponse = {
  configured: boolean;
  reason?: string | null;
  generated_at: string;
  messages: KafkaMessage[];
  pending: KafkaPending[];
  pending_total: number;
  window_capped: boolean;
  errors: KafkaTopicError[];
};

export type PartitionMarks = { partition: number; low: number; high: number };
export type TopicHealth = { kind: string; topic: string; partitions: PartitionMarks[]; error?: string | null };
export type OutboxHealth = {
  pending?: number | null;
  last_send_at?: string | null;
  last_error?: string | null;
  last_error_at?: string | null;
  published_total: number;
};

/** `reachable`, `error` and the rest are missing when Kafka is not configured. */
export type KafkaEndpoint = {
  configured: boolean;
  reason?: string;
  brokers?: string[];
  client_id?: string;
  security?: string;
  topics?: TopicHealth[];
  reachable?: boolean;
  error?: string;
  checked_at: string;
  outbox?: OutboxHealth;
};

/** Messages, newest first. Polled every 15 s while the page is open. */
export function useKafkaEvents(filters: KafkaFilters) {
  const qs = buildQuery(filters);
  return useQuery<KafkaEventsResponse>({
    queryKey: ["/admin/events/kafka", qs],
    queryFn: () => api.get(`/admin/events/kafka${qs ? `?${qs}` : ""}`),
    refetchInterval: 15000,
    retry: false,
  });
}

export function useKafkaEndpoint() {
  return useQuery<KafkaEndpoint>({
    queryKey: ["/admin/events/kafka/endpoint"],
    queryFn: () => api.get("/admin/events/kafka/endpoint"),
    refetchInterval: 15000,
    retry: false,
  });
}
