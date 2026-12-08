//! Drop copy: read-only FIX sessions that receive execution reports.
pub mod api;
pub mod send;
pub mod store;
#[cfg(test)]
pub mod test_support;
