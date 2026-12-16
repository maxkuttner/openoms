//! The admin instrument browser (`GET /admin/instruments/browse`): one page of
//! the whole catalog, every status, filtered and sorted per column on the
//! server, with the total match count and each list column's distinct values.
//!
//! `/admin/instruments` stays the ranked, ACTIVE-only lookup that instrument
//! pickers use; this is the table behind Admin › Trading › Instruments.

use axum::extract::{Query, State};
use axum::Json;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::admin::{map_db_error, AdminError, InstrumentSummary};
use crate::app_state::AppState;

/// Columns the table can sort by, each mapped to a fixed SQL expression.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSort {
    #[default]
    Symbol,
    Name,
    Venue,
    AssetClass,
    Status,
    DividendYield,
}

impl CatalogSort {
    fn column(self) -> &'static str {
        match self {
            Self::Symbol => "i.symbol",
            Self::Name => "i.name",
            Self::Venue => "i.venue",
            Self::AssetClass => "i.asset_class",
            Self::Status => "i.status",
            Self::DividendYield => "i.dividend_yield",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SortDir {
    #[default]
    Asc,
    Desc,
}

/// Every filter is optional and they combine with AND. List filters take
/// comma-separated values (`venue=XNYS,XNAS`) and match any of them.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct CatalogQuery {
    /// Symbol or name contains this (case-insensitive).
    pub search: Option<String>,
    /// Symbol contains this.
    pub symbol: Option<String>,
    /// Name contains this.
    pub name: Option<String>,
    pub venue: Option<String>,
    pub asset_class: Option<String>,
    pub status: Option<String>,
    /// Dividend yield at least this (0.013 = 1.3 %).
    pub min_dividend_yield: Option<f64>,
    /// Dividend yield at most this.
    pub max_dividend_yield: Option<f64>,
    pub sort: Option<CatalogSort>,
    pub dir: Option<SortDir>,
    /// Rows per page, 1–200, default 50.
    pub limit: Option<i64>,
    /// Rows to skip, default 0.
    pub offset: Option<i64>,
}

/// Distinct values of the list columns over the whole catalog, for the
/// column filters' checklists.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CatalogFacets {
    pub venue: Vec<String>,
    pub asset_class: Vec<String>,
    pub status: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CatalogPage {
    pub rows: Vec<InstrumentSummary>,
    /// Rows matching the filters, across all pages.
    pub total: i64,
    pub facets: CatalogFacets,
}

fn list(v: &Option<String>) -> Option<Vec<String>> {
    let items: Vec<String> = v.as_deref()?.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
    (!items.is_empty()).then_some(items)
}

fn text(v: &Option<String>) -> Option<String> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(escape_like)
}

/// The text as a literal inside an ILIKE pattern.
fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// Shared WHERE clause; binds $1–$8 in this order: search, symbol, name,
/// venue[], asset_class[], status[], min_dividend_yield, max_dividend_yield.
const FILTER: &str = "FROM public.instrument i \
     WHERE NOT EXISTS (SELECT 1 FROM public.future_spread s WHERE s.instrument_id = i.id) \
       AND ($1::text IS NULL OR i.symbol ILIKE '%' || $1 || '%' OR i.name ILIKE '%' || $1 || '%') \
       AND ($2::text IS NULL OR i.symbol ILIKE '%' || $2 || '%') \
       AND ($3::text IS NULL OR i.name ILIKE '%' || $3 || '%') \
       AND ($4::text[] IS NULL OR i.venue = ANY($4)) \
       AND ($5::text[] IS NULL OR i.asset_class = ANY($5)) \
       AND ($6::text[] IS NULL OR i.status = ANY($6)) \
       AND ($7::float8 IS NULL OR i.dividend_yield >= $7) \
       AND ($8::float8 IS NULL OR i.dividend_yield <= $8)";

pub async fn browse(pool: &PgPool, q: &CatalogQuery) -> Result<CatalogPage, sqlx::Error> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let offset = q.offset.unwrap_or(0).max(0);
    let sort = q.sort.unwrap_or_default();
    let dir = match q.dir.unwrap_or_default() {
        SortDir::Asc => "ASC",
        SortDir::Desc => "DESC",
    };
    let (search, symbol, name) = (text(&q.search), text(&q.symbol), text(&q.name));
    let (venue, asset_class, status) = (list(&q.venue), list(&q.asset_class), list(&q.status));

    // The sort column comes from a fixed whitelist, never from the request text.
    let rows_sql = format!(
        "SELECT i.id, i.symbol, i.name, i.venue, i.asset_class, i.instrument_class, i.status, \
                EXISTS (SELECT 1 FROM public.instrument_derivative d \
                        WHERE d.underlying_id = i.id OR d.underlying_symbol = i.symbol) AS has_options, \
                i.dividend_yield::float8 AS dividend_yield \
         {FILTER} \
         ORDER BY {col} {dir} NULLS LAST, i.symbol, i.id \
         LIMIT $9 OFFSET $10",
        col = sort.column(),
    );
    let rows = sqlx::query_as::<_, InstrumentSummary>(&rows_sql)
        .bind(&search)
        .bind(&symbol)
        .bind(&name)
        .bind(&venue)
        .bind(&asset_class)
        .bind(&status)
        .bind(q.min_dividend_yield)
        .bind(q.max_dividend_yield)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) {FILTER}"))
        .bind(&search)
        .bind(&symbol)
        .bind(&name)
        .bind(&venue)
        .bind(&asset_class)
        .bind(&status)
        .bind(q.min_dividend_yield)
        .bind(q.max_dividend_yield)
        .fetch_one(pool)
        .await?;
    let distinct = |col: &'static str| async move {
        sqlx::query_scalar::<_, String>(&format!("SELECT DISTINCT {col} FROM public.instrument ORDER BY 1")).fetch_all(pool).await
    };
    let facets = CatalogFacets { venue: distinct("venue").await?, asset_class: distinct("asset_class").await?, status: distinct("status").await? };
    Ok(CatalogPage { rows, total, facets })
}

/// Browse the instrument catalog: one page, every status, filtered and sorted per column
#[utoipa::path(
    get, path = "/admin/instruments/browse", tag = "admin",
    params(CatalogQuery),
    responses((status = 200, description = "OK", body = CatalogPage)),
    security(("bearer_token" = []))
)]
pub async fn browse_instruments(State(state): State<AppState>, Query(q): Query<CatalogQuery>) -> Result<Json<CatalogPage>, AdminError> {
    browse(state.pool(), &q).await.map(Json).map_err(map_db_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_filters_split_on_commas_and_drop_blanks() {
        assert_eq!(list(&Some("XNYS, XNAS,,".into())), Some(vec!["XNYS".into(), "XNAS".into()]));
        assert_eq!(list(&Some(" , ".into())), None);
        assert_eq!(list(&None), None);
    }

    #[test]
    fn text_filters_are_literal() {
        assert_eq!(text(&Some(" 50%_a ".into())), Some("50\\%\\_a".into()));
        assert_eq!(text(&Some("  ".into())), None);
    }

    async fn seed(pool: &PgPool, symbol: &str, venue: &str, status: &str, yield_: f64) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment, dividend_yield) \
             VALUES ($1, $2, $1 || ' Corp', 'EQUITY', 'SPOT', 'USD', $3, 2, 0.01, $4) RETURNING id",
        )
        .bind(symbol)
        .bind(venue)
        .bind(status)
        .bind(yield_)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Filters, sort, paging and the total all apply on the server, across
    /// every status (the picker lookup shows only ACTIVE).
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn browse_filters_sorts_and_pages_the_whole_catalog() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let venue: String = sqlx::query_scalar("SELECT code FROM venue ORDER BY code LIMIT 1").fetch_one(&pool).await.unwrap();
        let a = seed(&pool, "ZZCATA", &venue, "ACTIVE", 0.01).await;
        let b = seed(&pool, "ZZCATB", &venue, "EXPIRED", 0.03).await;
        let c = seed(&pool, "ZZCATC", &venue, "ACTIVE", 0.02).await;

        let q = |f: fn(&mut CatalogQuery)| {
            let mut q = CatalogQuery { symbol: Some("ZZCAT".into()), ..Default::default() };
            f(&mut q);
            q
        };
        let ids = |p: &CatalogPage| p.rows.iter().map(|r| r.id).collect::<Vec<_>>();

        let all = browse(&pool, &q(|_| {})).await.unwrap();
        assert_eq!(ids(&all), vec![a, b, c], "every status, symbol order by default");
        assert_eq!(all.total, 3);
        assert!(all.facets.status.contains(&"EXPIRED".to_string()));

        let active = browse(&pool, &q(|q| q.status = Some("ACTIVE".into()))).await.unwrap();
        assert_eq!(ids(&active), vec![a, c]);

        let by_yield = browse(&pool, &q(|q| { q.sort = Some(CatalogSort::DividendYield); q.dir = Some(SortDir::Desc); })).await.unwrap();
        assert_eq!(ids(&by_yield), vec![b, c, a]);

        let ranged = browse(&pool, &q(|q| { q.min_dividend_yield = Some(0.015); q.max_dividend_yield = Some(0.025); })).await.unwrap();
        assert_eq!(ids(&ranged), vec![c]);

        let page2 = browse(&pool, &q(|q| { q.limit = Some(2); q.offset = Some(2); })).await.unwrap();
        assert_eq!((ids(&page2), page2.total), (vec![c], 3), "a later page keeps the full total");
    }
}
