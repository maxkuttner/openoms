//! Post-trade cost analysis.
pub mod arrival;
// Not called until the TCA sweep exists; remove the allows then.
#[allow(dead_code)]
pub mod measure;
#[allow(dead_code)]
pub mod vwap;
