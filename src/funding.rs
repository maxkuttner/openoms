//! Funding payments on perpetual positions.
//!
//! A venue pays or charges funding per venue account and instrument, not per portfolio.
//! The OMS books each payment once (`funding_payment`, unique per connection, account and
//! venue id) and splits it over the portfolios that held the instrument through that account
//! at the payment time, pro rata to their positions (`funding_share`).
//! A share changes the portfolio's realized P&L like a quote fee.
//! A payment no portfolio held goes to the connection's default portfolio, else it has no share.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use gateway::venue_event::VenueFunding;
use sqlx::{PgConnection, PgPool};
use tracing::{info, warn};
use uuid::Uuid;

use crate::event_bus::{EventBus, OrderLaneEvent};
use crate::positions;

const EPS: f64 = 1e-12;

#[derive(Debug, PartialEq)]
pub enum FundingBooked {
    /// Booked, with the number of portfolio shares.
    Booked { shares: usize },
    /// Already booked (same venue id).
    Duplicate,
    /// No instrument of the connection's broker has the venue's symbol.
    UnknownInstrument,
}

/// Splits `amount` over `holders` pro rata to the size of their positions.
/// The last share takes the rounding rest, so the shares add up to `amount`.
/// Holders on the other side of the venue's position (`venue_qty`) are left out.
pub fn split(amount: f64, holders: &[(Uuid, f64)], venue_qty: Option<f64>) -> Vec<(Uuid, f64)> {
    let same_side = |q: f64| venue_qty.is_none_or(|v| v.abs() < EPS || v.signum() == q.signum());
    let held: Vec<(Uuid, f64)> = holders.iter().copied().filter(|(_, q)| q.abs() > EPS && same_side(*q)).collect();
    let total: f64 = held.iter().map(|(_, q)| q.abs()).sum();
    if total <= EPS {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(held.len());
    let mut rest = amount;
    for (i, (portfolio, q)) in held.iter().enumerate() {
        let share = if i + 1 == held.len() { rest } else { amount * q.abs() / total };
        rest -= share;
        out.push((*portfolio, share));
    }
    out
}

/// The positions in `instrument_id` held through `account` just before `at`.
/// The candidates are the portfolios with an order on that account and instrument.
async fn holders(conn: &mut PgConnection, account: Uuid, instrument_id: &str, at: DateTime<Utc>) -> Result<Vec<(Uuid, f64)>, sqlx::Error> {
    let portfolios: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT portfolio_id FROM order_state WHERE account_id = $1 AND instrument_id = $2 ORDER BY portfolio_id",
    )
    .bind(account)
    .bind(instrument_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::new();
    for portfolio in portfolios {
        let held: HashMap<String, positions::Held> = positions::as_of(conn, portfolio, at).await?;
        if let Some(h) = held.get(instrument_id) {
            out.push((portfolio, h.net_qty));
        }
    }
    Ok(out)
}

/// Books one funding payment of `account` on `connection`, once.
pub async fn book(pool: &PgPool, bus: Option<&EventBus>, connection: &str, account: Uuid, f: &VenueFunding) -> Result<FundingBooked, sqlx::Error> {
    let instrument: Option<String> = sqlx::query_scalar(
        "SELECT bi.instrument_id::text FROM broker_instrument bi \
         JOIN broker_connection bc ON bc.broker_code = bi.broker_code \
         WHERE bc.code = $1 AND bi.broker_symbol = $2 ORDER BY bi.instrument_id LIMIT 1",
    )
    .bind(connection)
    .bind(&f.symbol)
    .fetch_optional(pool)
    .await?;
    let Some(instrument_id) = instrument else {
        warn!(connection, symbol = %f.symbol, funding_id = %f.funding_id, "funding: no instrument for the venue symbol; not booked");
        return Ok(FundingBooked::UnknownInstrument);
    };

    let mut tx = pool.begin().await?;
    let id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO funding_payment (broker_connection_code, account_id, funding_id, instrument_id, paid_at, amount, currency, rate, venue_position) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         ON CONFLICT (broker_connection_code, account_id, funding_id) DO NOTHING RETURNING id",
    )
    .bind(connection)
    .bind(account)
    .bind(&f.funding_id)
    .bind(&instrument_id)
    .bind(f.paid_at)
    .bind(f.amount)
    .bind(&f.currency)
    .bind(f.rate)
    .bind(f.position_qty)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(payment) = id else {
        tx.rollback().await?;
        return Ok(FundingBooked::Duplicate);
    };

    let mut shares = split(f.amount, &holders(&mut tx, account, &instrument_id, f.paid_at).await?, f.position_qty);
    if shares.is_empty() {
        let fallback: Option<Uuid> = sqlx::query_scalar("SELECT default_portfolio_id FROM broker_connection WHERE code = $1")
            .bind(connection)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
        match fallback {
            Some(portfolio) => shares.push((portfolio, f.amount)),
            None => warn!(connection, funding_id = %f.funding_id, "funding: no portfolio held the position and the connection has no default portfolio; booked without a share"),
        }
    }
    let portfolios: Vec<Uuid> = shares.iter().map(|(p, _)| *p).collect();
    positions::lock_positions(&mut tx, &portfolios, &instrument_id).await?;
    for (portfolio, amount) in &shares {
        sqlx::query("INSERT INTO funding_share (funding_payment_id, portfolio_id, instrument_id, amount) VALUES ($1, $2, $3, $4)")
            .bind(payment)
            .bind(portfolio)
            .bind(&instrument_id)
            .bind(amount)
            .execute(&mut *tx)
            .await?;
        positions::persist_funding(&mut tx, *portfolio, &instrument_id, *amount).await?;
    }
    tx.commit().await?;
    info!(connection, funding_id = %f.funding_id, amount = f.amount, currency = %f.currency, shares = shares.len(), "funding booked");
    if let Some(bus) = bus {
        for portfolio_id in portfolios {
            bus.publish_order(OrderLaneEvent::PositionChanged { portfolio_id, instrument_id: instrument_id.clone() });
        }
    }
    Ok(FundingBooked::Booked { shares: shares.len() })
}

/// Where a funding pull of `account` resumes: an hour before its newest booked payment,
/// so a payment indexed late is still read. `None` when nothing is booked yet.
pub async fn resume_from(pool: &PgPool, connection: &str, account: Uuid) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    let newest: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT max(paid_at) FROM funding_payment WHERE broker_connection_code = $1 AND account_id = $2",
    )
    .bind(connection)
    .bind(account)
    .fetch_one(pool)
    .await?;
    Ok(newest.map(|t| t - chrono::Duration::hours(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn a_payment_splits_pro_rata_and_adds_up() {
        let shares = split(-3.0, &[(p(1), 1.0), (p(2), 2.0)], Some(3.0));
        assert_eq!(shares.len(), 2);
        assert!((shares[0].1 - -1.0).abs() < 1e-12);
        assert!((shares[1].1 - -2.0).abs() < 1e-12);
        assert!((shares.iter().map(|s| s.1).sum::<f64>() - -3.0).abs() < 1e-12);
    }

    #[test]
    fn shorts_share_by_size_and_the_other_side_is_left_out() {
        let shares = split(5.0, &[(p(1), -1.0), (p(2), -4.0), (p(3), 2.0)], Some(-5.0));
        assert_eq!(shares.iter().map(|s| s.0).collect::<Vec<_>>(), vec![p(1), p(2)]);
        assert!((shares[0].1 - 1.0).abs() < 1e-12);
        assert!((shares[1].1 - 4.0).abs() < 1e-12);
    }

    #[test]
    fn no_holder_means_no_share() {
        assert!(split(1.0, &[(p(1), 0.0)], None).is_empty());
        assert!(split(1.0, &[], Some(2.0)).is_empty());
    }
}
