//! Daily portfolio statement: positions, trades, fees and P&L for one finished UTC day.
//! It reads the position input list and the stored closes. It never writes to a book.

pub mod api;
pub mod build;
pub mod export;
