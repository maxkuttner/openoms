//! Official daily closes: what a connector can tell about a venue session's
//! closing price. The core walks the venue's ordered products, asks each
//! registered [`CloseSource`] in turn, and stores the first answer.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use chrono::NaiveDate;
use dataprovider::InstrumentRef;

/// What a close number is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseKind {
    /// A futures settlement price.
    Settlement,
    /// A stock or option official closing price.
    OfficialClose,
    /// The 00:00 UTC daily candle close of a 24/7 market.
    UtcClose,
}

impl CloseKind {
    /// The value stored in `daily_close.kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            CloseKind::Settlement => "settlement",
            CloseKind::OfficialClose => "official_close",
            CloseKind::UtcClose => "utc_close",
        }
    }
}

/// One data product's way of fetching a session's close.
#[async_trait]
pub trait CloseSource: Send + Sync {
    /// The product code (see `products::products()`) this source serves.
    fn product(&self) -> &'static str;
    /// The official close of `session` for `inst`. `Ok(None)` = not available
    /// (yet, or this source does not know it); `Err` = the fetch itself failed.
    async fn close(&self, inst: &InstrumentRef, session: NaiveDate) -> Result<Option<(f64, CloseKind)>, String>;
}

/// The close sources currently live, by product code. Cheap to clone; the
/// reload path replaces entries as connections come and go.
#[derive(Clone, Default)]
pub struct CloseSources(Arc<RwLock<HashMap<&'static str, Arc<dyn CloseSource>>>>);

impl CloseSources {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register (or replace) the source for its product.
    pub fn set(&self, source: Arc<dyn CloseSource>) {
        self.0.write().unwrap().insert(source.product(), source);
    }

    /// Drop the source for `product`.
    pub fn remove(&self, product: &str) {
        self.0.write().unwrap().remove(product);
    }

    pub fn get(&self, product: &str) -> Option<Arc<dyn CloseSource>> {
        self.0.read().unwrap().get(product).cloned()
    }
}

impl CloseKind {
    /// The kind an instrument's close normally is: futures settle, spot crypto
    /// closes at the UTC candle, everything else has an official close. A
    /// source may still report otherwise.
    pub fn for_instrument(inst: &InstrumentRef) -> CloseKind {
        match (inst.instrument_class.as_deref(), inst.asset_class.as_deref()) {
            (Some("FUTURE"), _) => CloseKind::Settlement,
            (Some("SPOT"), Some("CRYPTO")) => CloseKind::UtcClose,
            _ => CloseKind::OfficialClose,
        }
    }
}
