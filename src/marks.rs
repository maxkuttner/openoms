
use chrono::{DateTime, Utc};
use std::sync::{Arc, RwLock};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub struct Mark {
    pub bid: f64,
    pub ask: f64,
    /// Last trade price, if the source carried one. `bid`/`ask` are 0.0 for a
    /// last-only mark.
    pub last: Option<f64>,
    pub ts: DateTime<Utc>,
    /// Product code of the feed that produced this mark.
    pub source: &'static str,
    pub delayed: bool,
}

impl Mark {
    // mid-price of the mark
    pub fn mid(&self) -> f64 { (self.bid + self.ask) / 2.0 }

    /// A real book (ask > 0), as opposed to a last-only mark (bid = ask = 0).
    pub fn is_two_sided(&self) -> bool { self.ask > 0.0 }
}

// latest accepted mark per instrument; the event bus's price lane mirrors every
// write (see `mark_router::apply_accepted`)
#[derive(Clone, Default)]
pub struct MarkStore {
    // create a atomic smart pointer to a multiple-readers single-writer hashmap
    // where the key is the instrument id and the value is the ``Mark`` struct
    inner: Arc<RwLock<HashMap<i64, Mark>>>,
}

impl MarkStore {
    pub fn new() -> Self { Self::default() }

    #[cfg(test)]
    pub fn set_at(&self, instrument_id: i64, bid: f64, ask: f64, ts: DateTime<Utc>) {
        self.inner.write().unwrap().insert(instrument_id, Mark { bid, ask, last: None, ts, source: "TEST", delayed: false });
    }

    pub fn set(
        &self,
        instrument_id: i64,
        bid: f64,
        ask: f64,
        last: Option<f64>,
        source: &'static str,
        delayed: bool,
    ) {
        // acquire a write lock on the inner hashmap and insert a mark
        if let Ok(mut m) = self.inner.write() {
            m.insert(instrument_id, Mark { bid, ask, last, ts: Utc::now(), source, delayed });
        }
    }

    /// The two-sided mark, if any. A last-only mark reads as "no mark" here until
    /// the valuation ladder (`get_any`) replaces these callers.
    pub fn get(&self, instrument_id: i64) -> Option<Mark> {
        self.get_any(instrument_id).filter(Mark::is_two_sided)
    }

    /// Any stored mark, including last-only.
    pub fn get_any(&self, instrument_id: i64) -> Option<Mark> {
        self.inner.read().ok().and_then(|m| m.get(&instrument_id).copied())
    }

    /// All two-sided marks.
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

    /// Drop every mark for which `keep` is false; returns the ids removed.
    pub fn retain(&self, mut keep: impl FnMut(i64, &Mark) -> bool) -> Vec<i64> {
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
}
