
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
    pub fn mid(&self) -> f64 {
        match self.last {
            Some(l) if self.ask <= 0.0 => l,
            _ => (self.bid + self.ask) / 2.0,
        }
    }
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

    pub fn get(&self, instrument_id: i64) -> Option<Mark> {
        self.inner.read().ok().and_then(|m| m.get(&instrument_id).copied())
    }
    
    pub fn get_all(&self) -> HashMap<i64, Mark> {
        // acquire a read lock on the inner hashmap and return a copy of it
        self.inner.read().ok().map(|m| m.clone()).unwrap_or_default()
    }
}




