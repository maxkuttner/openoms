//! Shared CSV helpers for the downloads.

use axum::{
    http::{header, HeaderValue},
    response::{IntoResponse, Response},
};

use chrono::NaiveDate;
use sqlx::PgPool;
use uuid::Uuid;

use crate::allocations::split::{from_units, to_units};
use crate::handlers::{internal, ApiError};

/// A number with at most 8 decimals and no float noise.
pub fn num(x: f64) -> String {
    if !x.is_finite() {
        return String::new();
    }
    let r = (x * 1e8).round() / 1e8;
    if r == 0.0 { "0".into() } else { r.to_string() }
}

/// One text cell. A leading `= + - @` is neutralized, then the cell is quoted if it needs it.
pub fn text(s: &str) -> String {
    let guarded = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_string() };
    if guarded.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

/// Cells joined with `,` and ended with a line feed.
pub fn line(cells: &[String]) -> String {
    let mut out = cells.join(",");
    out.push('\n');
    out
}

/// The sum in integer 1e-8 units, so the total has no float noise.
pub fn units_total(values: impl IntoIterator<Item = f64>) -> f64 {
    from_units(values.into_iter().map(to_units).sum())
}

/// A CSV download. The file name keeps only `A-Za-z0-9._-`.
pub fn response(filename: &str, body: String) -> Response {
    let safe: String =
        filename.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect();
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{safe}\"")).expect("safe header value");
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static("text/csv; charset=utf-8")),
        (header::CONTENT_DISPOSITION, disposition),
    ];
    (headers, body).into_response()
}

/// What one export says about itself in the audit row. It never holds the data.
pub struct Export<'a> {
    pub kind: &'a str,
    pub portfolio_id: Option<Uuid>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub rows: usize,
}

/// Writes the audit row of an export, then returns the CSV download.
/// If the audit write fails, the download fails too.
pub async fn download(pool: &PgPool, actor: &str, e: Export<'_>, filename: &str, body: String) -> Result<Response, ApiError> {
    let detail = serde_json::json!({
        "portfolio_id": e.portfolio_id, "kind": e.kind, "from": e.from, "to": e.to, "rows": e.rows,
    });
    sqlx::query("INSERT INTO audit_event (actor, action, target_principal_id, detail) VALUES ($1, 'export.download', NULL, $2)")
        .bind(actor)
        .bind(detail)
        .execute(pool)
        .await
        .map_err(|err| internal("failed to write the audit row", err))?;
    Ok(response(filename, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_guards_formula_cells() {
        assert_eq!(text("=SUM(A1)"), "'=SUM(A1)");
        assert_eq!(text("+1"), "'+1");
        assert_eq!(text("-1"), "'-1");
        assert_eq!(text("@x"), "'@x");
        assert_eq!(text("\tx"), "'\tx");
        assert_eq!(text("\rx"), "\"'\rx\"");
        assert_eq!(text("plain"), "plain");
    }

    #[test]
    fn csv_quotes_commas_quotes_and_line_breaks() {
        assert_eq!(text("a,\"b\""), "\"a,\"\"b\"\"\"");
        assert_eq!(text("two\nlines"), "\"two\nlines\"");
        assert_eq!(text("a\rb"), "\"a\rb\"");
    }

    #[test]
    fn num_has_no_float_noise_and_blanks_non_finite() {
        assert_eq!(num(0.1 + 0.2), "0.3");
        assert_eq!(num(f64::NAN), "");
        assert_eq!(num(f64::INFINITY), "");
        assert_eq!(num(f64::NEG_INFINITY), "");
        assert_eq!(num(-0.0), "0");
        assert_eq!(num(0.0), "0");
    }

    #[test]
    fn line_joins_cells_and_ends_with_a_line_feed() {
        assert_eq!(line(&["a".into(), "".into(), "c".into()]), "a,,c\n");
    }

    #[test]
    fn units_total_adds_in_integer_units() {
        assert_eq!(units_total(std::iter::repeat(0.1).take(1000)), 100.0);
    }

    #[test]
    fn response_has_csv_headers_and_a_safe_filename() {
        let r = response("a\"b/c.csv", "x\n".into());
        assert_eq!(r.status(), axum::http::StatusCode::OK);
        assert_eq!(r.headers()[header::CONTENT_TYPE], "text/csv; charset=utf-8");
        assert_eq!(r.headers()[header::CONTENT_DISPOSITION], "attachment; filename=\"a_b_c.csv\"");
    }
}
