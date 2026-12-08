//! Loads the facts for the pre-trade compliance rules and calls the pure rules.
//! Only `risk_gate` calls `decide`. It takes no lock of its own.

use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::auth::AuthContext;
use crate::domain::orders::commands::SubmitOrder;
use crate::domain::orders::state::OrderSide;
use risk::compliance::{ComplianceInput, Decision, OrderFacts, Restriction, Rule};
pub(crate) use risk::compliance::Phase;

/// What the caller knows about the order.
pub(crate) struct Ctx {
    pub phase: Phase,
    pub instrument_class: String,
    pub asset_class: String,
    pub price: Option<f64>,
    pub contract_size: f64,
    pub quote_currency: String,
    pub flatten: bool,
    pub strategy: bool,
    pub grouped: bool,
    pub exclude_order: Option<Uuid>,
}

/// The reads are not one snapshot. The portfolio risk lock serialises submits, so this is safe.
pub(crate) async fn decide(
    tx: &mut PgConnection,
    auth: &AuthContext,
    portfolio_id: Uuid,
    cmd: &SubmitOrder,
    ctx: &Ctx,
) -> Result<Decision, sqlx::Error> {
    // A flatten is a close. Nothing here may stop or hold it.
    if ctx.flatten {
        return Ok(Decision::Pass { checked: vec![] });
    }
    let instrument_id: i64 = cmd.instrument_id.parse().unwrap_or(-1);

    let restriction = load_restriction(&mut *tx, instrument_id, auth.principal_id).await?;
    let rules = load_rules(&mut *tx, portfolio_id).await?;
    let threshold: Option<f64> =
        sqlx::query_scalar("SELECT threshold_notional::double precision FROM portfolio_approval WHERE portfolio_id = $1")
            .bind(portfolio_id)
            .fetch_optional(&mut *tx)
            .await?;
    // The group of the order: the parent it names, or the one it already has.
    let parent = match cmd.parent_order_id.as_deref().and_then(|p| p.parse::<Uuid>().ok()) {
        Some(p) => Some(p),
        None => match cmd.order_id.parse::<Uuid>() {
            Ok(id) => sqlx::query_scalar("SELECT parent_order_id FROM order_state WHERE order_id = $1")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .flatten(),
            Err(_) => None,
        },
    };
    let (net_position, working_sell) = load_position(&mut *tx, portfolio_id, instrument_id, ctx.exclude_order, parent).await?;

    let base: Option<String> = sqlx::query_scalar("SELECT base_currency FROM portfolio WHERE id = $1")
        .bind(portfolio_id)
        .fetch_one(&mut *tx)
        .await?;
    // No price, or a price in another currency than the base, cannot be valued.
    let notional = match (ctx.price, &base) {
        (Some(p), Some(b)) if *b == ctx.quote_currency => Some(cmd.quantity * p * ctx.contract_size),
        _ => None,
    };

    let input = ComplianceInput {
        phase: ctx.phase,
        facts: OrderFacts {
            buy: cmd.side == OrderSide::Buy,
            quantity: cmd.quantity,
            net_position,
            working_sell,
            instrument_class: ctx.instrument_class.clone(),
            asset_class: ctx.asset_class.clone(),
            notional,
            strategy: ctx.strategy,
            flatten: ctx.flatten,
            grouped: ctx.grouped,
        },
        restriction,
        rules,
        threshold,
    };
    Ok(risk::compliance::evaluate(&input))
}

async fn load_restriction(tx: &mut PgConnection, instrument_id: i64, principal_id: Uuid) -> Result<Option<Restriction>, sqlx::Error> {
    // An empty group list matches nobody. Admin has no bypass.
    let row = sqlx::query(
        "SELECT r.mode, EXISTS ( \
             SELECT 1 FROM restricted_instrument_group g \
             JOIN user_group ug ON ug.id = g.group_id \
             JOIN user_group_member m ON m.group_id = g.group_id \
             WHERE g.instrument_id = r.instrument_id AND m.principal_id = $2) AS caller_in_group \
         FROM restricted_instrument r WHERE r.instrument_id = $1",
    )
    .bind(instrument_id)
    .bind(principal_id)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(row.map(|row| {
        let mode: String = row.get("mode");
        if mode == "ALLOW_GROUPS" {
            Restriction::AllowGroups { caller_in_group: row.get("caller_in_group") }
        } else {
            Restriction::Block
        }
    }))
}

async fn load_rules(tx: &mut PgConnection, portfolio_id: Uuid) -> Result<Vec<Rule>, sqlx::Error> {
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT kind, value FROM portfolio_rule WHERE portfolio_id = $1 ORDER BY kind, value")
            .bind(portfolio_id)
            .fetch_all(&mut *tx)
            .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(kind, value)| match (kind.as_str(), value) {
            ("NO_INSTRUMENT_CLASS", Some(v)) => Some(Rule::NoInstrumentClass(v)),
            ("NO_ASSET_CLASS", Some(v)) => Some(Rule::NoAssetClass(v)),
            ("LONG_ONLY", _) => Some(Rule::LongOnly),
            _ => None,
        })
        .collect())
}

/// Net position (0 when none) and working sell quantity of the portfolio in one instrument.
/// Members of the order's own bracket or OCO group are left out: only one of them can fill.
async fn load_position(
    tx: &mut PgConnection,
    portfolio_id: Uuid,
    instrument_id: i64,
    exclude_order: Option<Uuid>,
    group: Option<Uuid>,
) -> Result<(f64, f64), sqlx::Error> {
    let row = sqlx::query(
        "SELECT \
            COALESCE((SELECT net_qty::double precision FROM position \
                      WHERE portfolio_id = $1 AND instrument_id = $2), 0)::double precision AS net, \
            COALESCE(SUM(leaves_qty), 0)::double precision AS working_sell \
         FROM order_state \
         WHERE portfolio_id = $1 AND instrument_id = $2 AND side = 'sell' \
           AND status IN ('submitted', 'routed', 'partially_filled', 'suspended', 'armed', 'pending_approval') \
           AND NOT release_on_fill \
           AND (contingency IS DISTINCT FROM 'algo' OR NOT EXISTS (SELECT 1 FROM order_state p WHERE p.order_id = order_state.parent_order_id AND p.status IN ('submitted', 'routed', 'partially_filled', 'suspended', 'armed', 'pending_approval'))) \
           AND ($3::uuid IS NULL OR order_id <> $3) \
           AND ($4::uuid IS NULL OR contingency IS NULL OR (parent_order_id IS DISTINCT FROM $4 AND order_id <> $4))",
    )
    .bind(portfolio_id)
    .bind(instrument_id.to_string())
    .bind(exclude_order)
    .bind(group)
    .fetch_one(&mut *tx)
    .await?;
    Ok((row.get("net"), row.get("working_sell")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategies::test_support::dev_pool;

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
    async fn restriction_and_group_membership_load_from_the_database() {
        let pool = dev_pool().await;
        let inst = crate::order_entry::tests::g_instrument(&pool, "CR1").await;
        let (me, _) = crate::handlers::tests::seed_principal(&pool, "cr1").await;
        let (other, _) = crate::handlers::tests::seed_principal(&pool, "cr2").await;
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(load_restriction(&mut conn, inst, me).await.unwrap(), None);

        sqlx::query("INSERT INTO restricted_instrument (instrument_id, mode) VALUES ($1, 'BLOCK')").bind(inst).execute(&pool).await.unwrap();
        assert_eq!(load_restriction(&mut conn, inst, me).await.unwrap(), Some(Restriction::Block));

        // An allow list with no group matches nobody.
        sqlx::query("UPDATE restricted_instrument SET mode = 'ALLOW_GROUPS' WHERE instrument_id = $1").bind(inst).execute(&pool).await.unwrap();
        assert_eq!(load_restriction(&mut conn, inst, me).await.unwrap(), Some(Restriction::AllowGroups { caller_in_group: false }));

        let group = Uuid::new_v4();
        sqlx::query("INSERT INTO user_group (id, name) VALUES ($1, $2)").bind(group).bind(format!("g-{group}")).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO user_group_member (group_id, principal_id) VALUES ($1, $2)").bind(group).bind(me).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO restricted_instrument_group (instrument_id, group_id) VALUES ($1, $2)").bind(inst).bind(group).execute(&pool).await.unwrap();
        assert_eq!(load_restriction(&mut conn, inst, me).await.unwrap(), Some(Restriction::AllowGroups { caller_in_group: true }));
        assert_eq!(load_restriction(&mut conn, inst, other).await.unwrap(), Some(Restriction::AllowGroups { caller_in_group: false }));

        // A deleted group leaves nobody in the list.
        sqlx::query("DELETE FROM user_group WHERE id = $1").bind(group).execute(&pool).await.unwrap();
        assert_eq!(load_restriction(&mut conn, inst, me).await.unwrap(), Some(Restriction::AllowGroups { caller_in_group: false }));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_TEST_DATABASE_URL"]
    async fn net_position_and_working_sells_load_per_portfolio() {
        let pool = dev_pool().await;
        let inst = crate::order_entry::tests::g_instrument(&pool, "CR3").await;
        let (pf, other) = (crate::groups_api::tests::portfolio(&pool).await, crate::groups_api::tests::portfolio(&pool).await);
        let mut conn = pool.acquire().await.unwrap();
        // No position row is net 0.
        assert_eq!(load_position(&mut conn, pf, inst, None, None).await.unwrap(), (0.0, 0.0));

        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, 7, 1, 0)")
            .bind(pf).bind(inst.to_string()).execute(&pool).await.unwrap();
        let sell = Uuid::new_v4();
        let account = crate::strategies::test_support::seed_account(&pool, pf).await;
        let (conn_code, principal): (String, Uuid) = sqlx::query_as(
            "SELECT a.broker_connection_code, (SELECT id FROM principal LIMIT 1) FROM account a WHERE a.id = $1",
        )
        .bind(account)
        .fetch_one(&pool)
        .await
        .unwrap();
        for (id, portfolio, side, leaves) in [(sell, pf, "sell", 3.0), (Uuid::new_v4(), pf, "buy", 9.0), (Uuid::new_v4(), other, "sell", 5.0)] {
            sqlx::query(
                "INSERT INTO order_state \
                 (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
                  instrument_id, side, order_type, time_in_force, original_qty, leaves_qty, cum_qty, status, version) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'limit', 'day', $9, $9, 0, 'routed', 0)",
            )
            .bind(id).bind(format!("c-{id}")).bind(principal).bind(portfolio).bind(account).bind(&conn_code)
            .bind(inst.to_string()).bind(side).bind(leaves)
            .execute(&pool).await.unwrap();
        }
        assert_eq!(load_position(&mut conn, pf, inst, None, None).await.unwrap(), (7.0, 3.0));
        assert_eq!(load_position(&mut conn, pf, inst, Some(sell), None).await.unwrap(), (7.0, 0.0));
        assert_eq!(load_position(&mut conn, other, inst, None, None).await.unwrap(), (0.0, 5.0));
    }
}
