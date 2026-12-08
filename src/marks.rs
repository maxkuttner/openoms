
use chrono::{DateTime, NaiveDate, Utc};
use std::sync::{Arc, RwLock};
use std::collections::HashMap;

use crate::risk_watch::Poke;

#[derive(Clone, Copy, Debug)]
pub struct Mark {
    pub bid: f64,
    pub ask: f64,
    /// Last trade price, if the source sent one. `bid` and `ask` are 0.0 for a last-only mark.
    pub last: Option<f64>,
    pub ts: DateTime<Utc>,
    /// Product code of the feed that produced this mark.
    pub source: &'static str,
    pub delayed: bool,
}

impl Mark {
    // Mid-price of the mark.
    pub fn mid(&self) -> f64 { (self.bid + self.ask) / 2.0 }

    /// A real book (ask > 0), as opposed to a last-only mark (bid = ask = 0).
    pub fn is_two_sided(&self) -> bool { self.ask > 0.0 }
}

// Latest accepted mark per instrument. The event bus price lane mirrors every
// write (see `mark_router::apply_accepted`).
#[derive(Clone, Default)]
pub struct MarkStore {
    // Shared map from instrument id to `Mark`. Many readers, one writer.
    inner: Arc<RwLock<HashMap<i64, Mark>>>,
    /// Per instrument, the last mark of each venue session (see `valuation::session_of`).
    /// "At close" prices from this map. After-hours quotes do not change it.
    session: Arc<RwLock<HashMap<i64, (NaiveDate, Mark)>>>,
    /// Woken on every write: the daily-loss watcher and the stop watcher each own one.
    pokes: Vec<Poke>,
}

impl MarkStore {
    #[cfg(test)]
    pub fn new() -> Self { Self::default() }

    /// A store that wakes every poke in `pokes` on every write.
    pub fn with_pokes(pokes: Vec<Poke>) -> Self { Self { pokes, ..Self::default() } }

    fn poke_all(&self) {
        for poke in &self.pokes {
            poke.poke();
        }
    }

    #[cfg(test)]
    pub fn set_at(&self, instrument_id: i64, bid: f64, ask: f64, ts: DateTime<Utc>) {
        self.inner.write().unwrap().insert(instrument_id, Mark { bid, ask, last: None, ts, source: "TEST", delayed: false });
        self.poke_all();
    }

    pub fn set(
        &self,
        instrument_id: i64,
        bid: f64,
        ask: f64,
        last: Option<f64>,
        source: &'static str,
        delayed: bool,
    ) -> Mark {
        let mark = Mark { bid, ask, last, ts: Utc::now(), source, delayed };
        // acquire a write lock on the inner hashmap and insert a mark
        if let Ok(mut m) = self.inner.write() {
            m.insert(instrument_id, mark);
        }
        self.poke_all();
        mark
    }

    /// Record `mark` as the last one of `session` for the instrument.
    pub fn set_session(&self, instrument_id: i64, session: NaiveDate, mark: Mark) {
        if let Ok(mut m) = self.session.write() {
            m.insert(instrument_id, (session, mark));
        }
    }

    /// The instrument's last mark of a venue session, with that session.
    pub fn get_session(&self, instrument_id: i64) -> Option<(NaiveDate, Mark)> {
        self.session.read().ok().and_then(|m| m.get(&instrument_id).copied())
    }

    /// The two-sided mark, if any. A last-only mark reads as "no mark" here.
    /// This stays until the valuation ladder (`get_any`) replaces these callers.
    pub fn get(&self, instrument_id: i64) -> Option<Mark> {
        self.get_any(instrument_id).filter(Mark::is_two_sided)
    }

    /// Any stored mark, including last-only.
    pub fn get_any(&self, instrument_id: i64) -> Option<Mark> {
        self.inner.read().ok().and_then(|m| m.get(&instrument_id).copied())
    }

    /// All two-sided marks.
    #[cfg(test)]
    pub fn get_all(&self) -> HashMap<i64, Mark> {
        let mut all = self.get_all_any();
        all.retain(|_, m| m.is_two_sided());
        all
    }

    /// Every stored mark, including last-only.
    pub fn get_all_any(&self) -> HashMap<i64, Mark> {
        // acquire a read lock on the inner hashmap and return a copy of it
        self.inner.read().ok().map(|m| m.clone()).unwrap_or_default()
    }

    /// Drop every mark (latest and session) for which `keep` is false;
    /// returns the ids whose latest mark was removed.
    pub fn retain(&self, mut keep: impl FnMut(i64, &Mark) -> bool) -> Vec<i64> {
        if let Ok(mut s) = self.session.write() {
            s.retain(|id, (_, mk)| keep(*id, mk));
        }
        let Ok(mut m) = self.inner.write() else { return Vec::new() };
        let gone: Vec<i64> = m.iter().filter(|(id, mk)| !keep(**id, mk)).map(|(id, _)| *id).collect();
        for id in &gone {
            m.remove(id);
        }
        gone
    }
}





#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mark_set_pokes_both_watchers() {
        let (a, b) = (Poke::default(), Poke::default());
        let s = MarkStore::with_pokes(vec![a.clone(), b.clone()]);
        s.set(1, 1.0, 2.0, None, "X", false);
        let wait = std::time::Duration::from_millis(100);
        assert!(tokio::time::timeout(wait, a.notified()).await.is_ok());
        assert!(tokio::time::timeout(wait, b.notified()).await.is_ok());
    }

    #[test]
    fn last_only_mark_is_not_two_sided_and_reads_as_no_mark() {
        let s = MarkStore::new();
        s.set(1, 0.0, 0.0, Some(5.0), "X", false);
        s.set(2, 1.0, 3.0, None, "X", false);
        assert!(s.get(1).is_none() && s.get_any(1).is_some());
        assert_eq!(s.get(2).unwrap().mid(), 2.0);
        assert_eq!(s.get_all().len(), 1);
        assert_eq!(s.get_all_any().len(), 2);
    }

    #[test]
    fn the_session_mark_is_kept_apart_and_swept_with_its_product() {
        let s = MarkStore::new();
        let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let in_session = s.set(1, 1.0, 3.0, None, "A", false);
        s.set_session(1, day, in_session);
        s.set(1, 5.0, 7.0, None, "A", false); // after hours: latest only
        assert_eq!(s.get_any(1).unwrap().mid(), 6.0);
        assert_eq!(s.get_session(1).map(|(d, m)| (d, m.mid())), Some((day, 2.0)));
        s.retain(|_, m| m.source != "A");
        assert!(s.get_session(1).is_none() && s.get_any(1).is_none());
    }
}
