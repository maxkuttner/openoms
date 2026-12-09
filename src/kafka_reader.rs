//! The real `KafkaSource`: a read-only rdkafka consumer.
//!
//! It only calls `assign`, never `subscribe`, and never commits. Auto commit
//! and the offset store are off, so it stores no offsets on the broker. Its
//! `group.id` is a throwaway one that librdkafka needs for `assign`.
//!
//! Every call blocks the thread, but each one has a time limit. Callers on the
//! async runtime must run it inside `tokio::task::spawn_blocking`.

use std::time::{Duration, Instant};

use rdkafka::consumer::{BaseConsumer, Consumer};
use rdkafka::message::{Headers, Message};
use rdkafka::{Offset, TopicPartitionList};

use crate::kafka::KafkaConfig;
use crate::kafka_events::{Chunk, KafkaSource, RawMessage};

/// Limit for one metadata, watermark or offset-by-time call.
const CALL_TIMEOUT: Duration = Duration::from_secs(1);
/// Limit for one poll, so the deadline is checked often.
const POLL_TIMEOUT: Duration = Duration::from_millis(200);

pub struct RdKafkaSource {
    consumer: BaseConsumer,
    /// Only the broker tests read it.
    #[cfg(test)]
    group_id: String,
}

impl RdKafkaSource {
    pub fn connect(cfg: &KafkaConfig) -> Result<Self, String> {
        let config = cfg.reader_config();
        let consumer = config.create().map_err(|e| e.to_string())?;
        Ok(Self {
            consumer,
            #[cfg(test)]
            group_id: config.get("group.id").unwrap_or_default().to_string(),
        })
    }
}

impl KafkaSource for RdKafkaSource {
    fn partitions(&self, topic: &str) -> Result<Vec<i32>, String> {
        let meta = self
            .consumer
            .fetch_metadata(Some(topic), CALL_TIMEOUT)
            .map_err(|e| e.to_string())?;
        let t = meta
            .topics()
            .iter()
            .find(|t| t.name() == topic)
            .ok_or_else(|| format!("topic {topic} not found"))?;
        if let Some(err) = t.error() {
            return Err(format!("topic {topic}: {err:?}"));
        }
        Ok(t.partitions().iter().map(|p| p.id()).collect())
    }

    fn watermarks(&self, topic: &str, partition: i32) -> Result<(i64, i64), String> {
        self.consumer
            .fetch_watermarks(topic, partition, CALL_TIMEOUT)
            .map_err(|e| e.to_string())
    }

    fn offset_for_time(&self, topic: &str, partition: i32, ms: i64) -> Result<Option<i64>, String> {
        let mut tpl = TopicPartitionList::new();
        tpl.add_partition_offset(topic, partition, Offset::Offset(ms)).map_err(|e| e.to_string())?;
        let found = self.consumer.offsets_for_times(tpl, CALL_TIMEOUT).map_err(|e| e.to_string())?;
        let elem = found
            .find_partition(topic, partition)
            .ok_or_else(|| format!("no offset answer for {topic}/{partition}"))?;
        match elem.offset() {
            Offset::Offset(o) => Ok(Some(o)),
            // All messages are older than the time.
            Offset::End => Ok(None),
            other => Err(format!("unexpected offset for time: {other:?}")),
        }
    }

    fn read(
        &self,
        topic: &str,
        partition: i32,
        from: i64,
        max: usize,
        deadline: Instant,
    ) -> Result<Chunk, String> {
        // Stop at the end offset seen now, so new traffic cannot extend the read.
        let (_, high) = self.watermarks(topic, partition)?;
        let end = high.min(from.saturating_add(max as i64));

        let mut tpl = TopicPartitionList::new();
        tpl.add_partition_offset(topic, partition, Offset::Offset(from)).map_err(|e| e.to_string())?;
        self.consumer.assign(&tpl).map_err(|e| e.to_string())?;
        let result = self.poll_until(from, end, max, deadline);
        // The next read assigns again. A failed unassign changes nothing here.
        let _ = self.consumer.unassign();
        Ok(result)
    }
}

impl RdKafkaSource {
    fn poll_until(&self, from: i64, end: i64, max: usize, deadline: Instant) -> Chunk {
        let mut out = Vec::new();
        let mut next = from;
        while next < end && out.len() < max {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait = POLL_TIMEOUT.min(deadline - now);
            match self.consumer.poll(wait) {
                None => continue,
                // Keep what was read. Report the error with it.
                Some(Err(e)) => return Chunk { messages: out, error: Some(e.to_string()) },
                Some(Ok(m)) => {
                    next = m.offset() + 1;
                    let headers = m
                        .headers()
                        .map(|hs| {
                            (0..hs.count())
                                .map(|i| {
                                    let h = hs.get(i);
                                    (h.key.to_string(), h.value.map(<[u8]>::to_vec).unwrap_or_default())
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    out.push(RawMessage {
                        partition: m.partition(),
                        offset: m.offset(),
                        timestamp_ms: m.timestamp().to_millis(),
                        key: m.key().map(<[u8]>::to_vec),
                        headers,
                        payload: m.payload().map(<[u8]>::to_vec),
                    });
                }
            }
        }
        Chunk { messages: out, error: None }
    }
}

// These tests need a local broker. Run them by hand:
// OMS_TEST_KAFKA_BROKER=localhost:9092 cargo test --bin oms real_kafka -- --ignored
#[cfg(test)]
mod tests {
    use super::*;
    use rdkafka::admin::{AdminClient, AdminOptions, NewTopic, TopicReplication};
    use rdkafka::client::DefaultClientContext;
    use rdkafka::config::ClientConfig;
    use rdkafka::producer::{BaseProducer, BaseRecord, Producer};
    use uuid::Uuid;

    fn broker() -> String {
        std::env::var("OMS_TEST_KAFKA_BROKER").expect("set OMS_TEST_KAFKA_BROKER")
    }

    fn cfg(brokers: &str) -> KafkaConfig {
        KafkaConfig {
            brokers: brokers.into(),
            client_id: "oms-test".into(),
            orders_topic: "t".into(),
            fills_topic: "t".into(),
            positions_topic: "t".into(),
            alerts_topic: "t".into(),
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    // No broker needed: assign only sets local state.
    #[test]
    fn the_consumer_can_assign_and_unassign() {
        let src = RdKafkaSource::connect(&cfg("127.0.0.1:1")).unwrap();
        let mut tpl = TopicPartitionList::new();
        tpl.add_partition_offset("t", 0, Offset::Offset(0)).unwrap();
        src.consumer.assign(&tpl).unwrap();
        src.consumer.unassign().unwrap();
    }

    /// A new one-partition topic with `n` records. Record i has key `k<i>`.
    async fn topic_with(n: usize) -> String {
        let topic = format!("oms-test-{}", Uuid::new_v4());
        let admin: AdminClient<DefaultClientContext> =
            ClientConfig::new().set("bootstrap.servers", broker()).create().unwrap();
        let new = NewTopic::new(&topic, 1, TopicReplication::Fixed(1));
        admin.create_topics([&new], &AdminOptions::new()).await.unwrap();
        let producer: BaseProducer = ClientConfig::new().set("bootstrap.servers", broker()).create().unwrap();
        for i in 0..n {
            let key = format!("k{i}");
            let body = format!("{{\"i\":{i}}}");
            producer.send(BaseRecord::to(&topic).key(&key).payload(&body)).unwrap();
            // Distinct times, so the since test has something to find.
            std::thread::sleep(Duration::from_millis(20));
            producer.poll(Duration::from_millis(0));
        }
        producer.flush(Duration::from_secs(10)).unwrap();
        topic
    }

    #[tokio::test]
    #[ignore]
    async fn real_kafka_reads_the_newest_messages_without_moving_offsets() {
        let topic = topic_with(5).await;
        let src = RdKafkaSource::connect(&cfg(&broker())).unwrap();
        let (low, high) = src.watermarks(&topic, 0).unwrap();
        assert_eq!((low, high), (0, 5));
        let got = src.read(&topic, 0, 2, 10, soon()).unwrap().messages;
        assert_eq!(got.iter().map(|m| m.offset).collect::<Vec<_>>(), vec![2, 3, 4]);
        assert_eq!(got[0].key.as_deref(), Some(&b"k2"[..]));
        // The reader's group has committed nothing for this topic.
        let probe: BaseConsumer = ClientConfig::new()
            .set("bootstrap.servers", broker())
            .set("group.id", &src.group_id)
            .create()
            .unwrap();
        let mut tpl = TopicPartitionList::new();
        tpl.add_partition(&topic, 0);
        let committed = probe.committed_offsets(tpl, Duration::from_secs(5)).unwrap();
        assert_eq!(committed.find_partition(&topic, 0).unwrap().offset(), Offset::Invalid);
    }

    #[tokio::test]
    #[ignore]
    async fn real_kafka_since_finds_the_first_offset() {
        let topic = topic_with(5).await;
        let src = RdKafkaSource::connect(&cfg(&broker())).unwrap();
        assert_eq!(src.offset_for_time(&topic, 0, 0).unwrap(), Some(0));
        let future = chrono::Utc::now().timestamp_millis() + 3_600_000;
        assert_eq!(src.offset_for_time(&topic, 0, future).unwrap(), None);
    }

    #[test]
    #[ignore]
    fn real_kafka_unreachable_broker_returns_an_error_before_the_deadline() {
        // Nothing listens on port 1.
        let src = RdKafkaSource::connect(&cfg("127.0.0.1:1")).unwrap();
        let started = Instant::now();
        assert!(src.partitions("nope").is_err());
        assert!(src.watermarks("nope", 0).is_err());
        assert!(src.read("nope", 0, 0, 10, soon()).is_err());
        assert!(started.elapsed() < Duration::from_secs(8));
    }
}
