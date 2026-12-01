//! Data plans: which market data a broker connection is entitled to, per venue.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What a connection may see of a venue's data. Ordered, `Realtime` best.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    None,
    OtherMarket,
    Delayed,
    Realtime,
}

impl Level {
    pub fn as_str(&self) -> &'static str {
        match self {
            Level::Realtime => "realtime",
            Level::Delayed => "delayed",
            Level::OtherMarket => "other_market",
            Level::None => "none",
        }
    }
}

/// A named subscription tier and what it grants: venue MIC sets with a level.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    pub id: &'static str,
    pub label: &'static str,
    pub grants: &'static [(&'static [&'static str], Level)],
}

/// What a connector found out about a connection's entitlement.
#[derive(Clone, Debug)]
pub struct Detected {
    pub plan: Option<&'static str>,
    pub grants: Vec<(String, Level)>,
    pub reason: String,
}

/// One observed level for a (connection, product, venue).
#[derive(Clone, Debug)]
pub struct Observation {
    pub connection: String,
    pub product: &'static str,
    pub venue: String,
    pub level: Level,
    pub reason: String,
    pub at: DateTime<Utc>,
}

type Key = (String, &'static str, String);

/// Last known level per key, plus the changes not yet drained.
#[derive(Default)]
pub struct Observations {
    inner: Mutex<(HashMap<Key, Level>, Vec<Observation>)>,
}

impl Observations {
    /// Record an observation; true only when the level changed.
    pub fn report(&self, o: Observation) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = (o.connection.clone(), o.product, o.venue.clone());
        if g.0.get(&key) == Some(&o.level) {
            return false;
        }
        g.0.insert(key, o.level);
        g.1.push(o);
        true
    }

    /// The changes since the last drain.
    pub fn drain(&self) -> Vec<Observation> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut g.1)
    }

    /// Forget the last known level for (connection, product, venue), so the
    /// next report of it counts as a change (e.g. after its write was skipped
    /// because the connection did not exist yet).
    pub fn forget(&self, connection: &str, product: &str, venue: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.0.retain(|(c, p, v), _| !(c == connection && *p == product && v == venue));
    }

    /// Put back drained observations whose write failed, to retry on the next
    /// drain. One whose key has since reported another level is dropped: the
    /// newer change is already pending.
    pub fn requeue(&self, failed: Vec<Observation>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for o in failed {
            let key = (o.connection.clone(), o.product, o.venue.clone());
            if g.0.get(&key) == Some(&o.level) {
                g.1.push(o);
            }
        }
    }

    /// The changes not yet drained, left in place.
    #[cfg(test)]
    pub fn pending(&self) -> Vec<Observation> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).1.clone()
    }
}

/// The process-wide registry.
pub fn observations() -> &'static Observations {
    static O: OnceLock<Observations> = OnceLock::new();
    O.get_or_init(Observations::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(level: Level) -> Observation {
        Observation { connection: "c".into(), product: "equities", venue: "XNAS".into(), level, reason: "r".into(), at: chrono::Utc::now() }
    }

    #[test]
    fn level_order_prefers_realtime() {
        assert!(Level::Realtime > Level::Delayed);
        assert!(Level::Delayed > Level::OtherMarket);
        assert!(Level::OtherMarket > Level::None);
    }

    #[test]
    fn report_is_true_only_on_change() {
        let o = Observations::default();
        assert!(o.report(obs(Level::Delayed)));
        assert!(!o.report(obs(Level::Delayed)));
        assert!(o.report(obs(Level::Realtime)));
    }

    #[test]
    fn drain_returns_changes_once() {
        let o = Observations::default();
        o.report(obs(Level::Delayed));
        o.report(obs(Level::Delayed));
        assert_eq!(o.drain().len(), 1);
        assert!(o.drain().is_empty());
    }

    #[test]
    fn forget_makes_the_next_report_a_change() {
        let o = Observations::default();
        assert!(o.report(obs(Level::Delayed)));
        o.drain();
        o.forget("c", "equities", "XNAS");
        assert!(o.report(obs(Level::Delayed)), "a forgotten key re-reports");
        o.forget("other", "equities", "XNAS");
        assert!(!o.report(obs(Level::Delayed)), "only that key is forgotten");
    }

    #[test]
    fn requeue_puts_back_unless_superseded() {
        let o = Observations::default();
        o.report(obs(Level::Delayed));
        let failed = o.drain();
        o.requeue(failed.clone());
        let back = o.drain();
        assert_eq!(back.len(), 1, "a failed write is retried");
        assert_eq!(back[0].level, Level::Delayed);

        // A newer change arrived before the requeue: the newer one is pending, the old one is dropped.
        o.report(obs(Level::Realtime));
        o.requeue(failed);
        let pending = o.drain();
        assert_eq!(pending.iter().map(|p| p.level).collect::<Vec<_>>(), [Level::Realtime]);
    }
}
