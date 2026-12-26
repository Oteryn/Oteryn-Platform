//! The page and download share one owner, date range and ordering.
use super::{Locale, date, identity};
use askama::Template;
use axum::{
    Extension,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use oteryn_store::web::history_view;
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use sqlx::PgPool;
use std::collections::HashMap;
use time::{Date, Duration, OffsetDateTime, format_description::well_known::Iso8601};
use uuid::Uuid;

const PAGE: usize = 20;
const EXPORT: usize = 1000;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Filters {
    from: Option<String>,
    to: Option<String>,
    kind: Option<String>,
    before: Option<String>,
    csv: Option<bool>,
}

struct Range {
    from: Date,
    to: Date,
    kind: String,
    before: Option<(OffsetDateTime, Uuid, bool)>,
    csv: bool,
}

fn day(raw: &str) -> Option<Date> {
    let date = Date::parse(raw, &Iso8601::DATE).ok()?;
    (date.year() > 0 && date.to_string() == raw).then_some(date)
}

impl Filters {
    fn validate(self, today: Date) -> Option<Range> {
        let (from, to) = match (self.from, self.to) {
            (None, None) => (today - Duration::days(29), today),
            (Some(start), Some(end)) => (day(&start)?, day(&end)?),
            _ => return None,
        };
        let kind = self.kind.unwrap_or_else(|| "all".into());
        if !(0..366).contains(&(to - from).whole_days())
            || to.next_day().is_none()
            || !(matches!(kind.as_str(), "all" | "payment")
                || history_view::KINDS.contains(&kind.as_str()))
        {
            return None;
        }
        let csv = self.csv.unwrap_or(false);
        let before = if let Some(cursor) = self.before {
            let (micros, rest) = cursor.split_once('.')?;
            let (id, source) = rest.split_once('.')?;
            let at = OffsetDateTime::from_unix_timestamp_nanos(
                i128::from(micros.parse::<i64>().ok()?) * 1000,
            )
            .ok()?;
            let id = Uuid::parse_str(id)
                .ok()
                .filter(|v| !v.is_nil() && v.to_string() == id)?;
            let payment = source.parse::<bool>().ok()?;
            if csv
                || !(from..=to).contains(&at.date())
                || (kind != "all" && payment != (kind == "payment"))
            {
                return None;
            }
            Some((at, id, payment))
        } else {
            None
        };
        Some(Range {
            from,
            to,
            kind,
            before,
            csv,
        })
    }
}

#[derive(Template)]
#[template(path = "account/statement.html")]
struct Statement {
    locale: Locale,
    range: Range,
    kinds: Vec<(&'static str, String)>,
    rows: Vec<Line>,
    next: Option<String>,
    order_links: bool,
}

#[derive(sqlx::FromRow)]
struct Event {
    id: Uuid,
    created_at: OffsetDateTime,
    payment: bool,
    kind: String,
    reference: Uuid,
    available_delta: Option<i64>,
    reserved_delta: Option<i64>,
    amount: Option<i64>,
    currency: Option<String>,
    exponent: Option<i16>,
    state: Option<String>,
    credit: Option<String>,
    receipt: Option<Uuid>,
    order_id: Option<Uuid>,
}

impl Event {
    fn cursor(&self) -> String {
        format!(
            "{}.{}.{}",
            self.created_at.unix_timestamp_nanos() / 1000,
            self.id,
            self.payment
        )
    }

    fn line(self, locale: Locale, kind: String) -> Result<Line, StatusCode> {
        let mut line = Line {
            date: date(self.created_at)?,
            kind,
            reference: self.reference,
            receipt: self.receipt,
            order: self.order_id,
            available: self
                .available_delta
                .map(|n| n.to_string())
                .unwrap_or_default(),
            reserved: self
                .reserved_delta
                .map(|n| n.to_string())
                .unwrap_or_default(),
            amount: String::new(),
            status: String::new(),
            credit: String::new(),
        };
        if self.payment {
            let (Some(amount), Some(currency), Some(state)) =
                (self.amount, self.currency, self.state)
            else {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            };
            line.amount = super::sale_amount(locale, amount, currency, self.exponent);
            line.status = locale.text(&state);
            line.credit = self.credit.map(|key| locale.text(&key)).unwrap_or_default();
        }
        Ok(line)
    }
}

struct Line {
    date: String,
    kind: String,
    reference: Uuid,
    amount: String,
    status: String,
    credit: String,
    available: String,
    reserved: String,
    receipt: Option<Uuid>,
    order: Option<Uuid>,
}

fn cell(value: &str) -> String {
    let guard =
        if value.trim_start().starts_with(['=', '+', '-', '@']) && value.parse::<i64>().is_err() {
            "'"
        } else {
            ""
        };
    format!("\"{guard}{}\"", value.replace('"', "\"\""))
}

fn download(locale: Locale, rows: &[Line]) -> Response {
    let mut body = [
        "date",
        "statement-kind",
        "statement-reference",
        "statement-payment",
        "status",
        "sandbox-coins",
        "statement-change",
        "statement-reserved",
        "receipt",
        "order",
    ]
    .map(|key| cell(&locale.text(key)))
    .join(",");
    body.push_str("\r\n");
    for row in rows {
        body.push_str(
            &[
                &row.date,
                &row.kind,
                &row.reference.to_string(),
                &row.amount,
                &row.status,
                &row.credit,
                &row.available,
                &row.reserved,
                &row.receipt.map(|id| id.to_string()).unwrap_or_default(),
                &row.order.map(|id| id.to_string()).unwrap_or_default(),
            ]
            .map(|value| cell(value))
            .join(","),
        );
        body.push_str("\r\n");
    }
    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"statement.csv\"",
            ),
        ],
        body,
    )
        .into_response()
}

pub(super) async fn show(
    State(pool): State<PgPool>,
    Extension(session): Extension<BrowserSession>,
    Path(lang): Path<String>,
    query: Result<Query<Filters>, QueryRejection>,
) -> Result<Response, StatusCode> {
    let locale = Locale::parse(&lang)?;
    let owner = match identity(&session, locale).await {
        Ok(id) => id,
        Err(redirect) => return Ok(redirect.into_response()),
    };
    let Some(range) = query
        .ok()
        .and_then(|Query(f)| f.validate(OffsetDateTime::now_utc().date()))
    else {
        return Ok((StatusCode::BAD_REQUEST, locale.text("statement-invalid")).into_response());
    };
    let mut tx = pool.begin().await.map_err(unavailable)?;
    sqlx::query(
        "SELECT set_config('lock_timeout','1s',true),set_config('statement_timeout','2500ms',true)",
    )
    .execute(&mut *tx)
    .await
    .map_err(unavailable)?;
    if !oteryn_wallet::value_eligible_in(&mut tx, owner)
        .await
        .map_err(unavailable)?
        || !session.live_in(&mut tx).await.map_err(unavailable)?
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let limit = if range.csv { EXPORT } else { PAGE };
    let (at, id, source) = range
        .before
        .map(|(a, b, c)| (Some(a), Some(b), Some(c)))
        .unwrap_or_default();
    // The source breaks a tie even if a payment and a wallet entry share a UUID.
    let mut data = sqlx::query_as::<_, Event>(concat!(
        "WITH events AS (
           SELECT created_at,id,true AS payment,'payment' AS kind,id AS reference,
                  NULL::bigint AS available_delta,NULL::bigint AS reserved_delta
           FROM payment_intents WHERE account_id=$1
           UNION ALL
           SELECT e.created_at,e.id,false,w.kind,w.id,e.available_delta,e.reserved_delta
           FROM wallet_entries e JOIN wallet_operations w ON w.id=e.operation_id WHERE e.account_id=$1
         ), page AS (
           SELECT * FROM events WHERE created_at >= $2 AND created_at < $3
             AND ($4='all' OR kind=$4)
             AND ($5::timestamptz IS NULL OR (created_at,id,payment)<($5,$6,$7))
           ORDER BY created_at DESC,id DESC,payment DESC LIMIT $8
         )
         SELECT x.*,p.amount,p.currency, ",payment_state!(),",",credit_state!(),",
                i.id AS receipt,s.order_id,
                CASE WHEN i.line_version=1 THEN i.line_exponent
                     WHEN p.provider='test' AND o.minor_units=p.amount AND o.currency=p.currency THEN o.exponent
                END AS exponent
         FROM page x
         LEFT JOIN payment_intents p ON p.id=x.reference AND p.account_id=$1 AND (x.payment OR x.kind='top_up')
         LEFT JOIN coin_purchase_orders o ON o.payment_intent_id=p.id AND o.payer_account_id=p.account_id
         LEFT JOIN invoices i ON i.intent_id=p.id AND i.account_id=p.account_id AND i.amount=p.amount
             AND i.currency=p.currency AND p.state IN ('succeeded','refunded','chargeback')
         LEFT JOIN store_orders s ON x.kind='store_purchase' AND s.account_id=$1 AND s.wallet_operation_id=x.reference
         ORDER BY x.created_at DESC,x.id DESC,x.payment DESC"
    ))
    .bind(owner)
    .bind(range.from.midnight().assume_utc())
    .bind(range.to.next_day().ok_or(StatusCode::BAD_REQUEST)?.midnight().assume_utc())
    .bind(&range.kind)
    .bind(at)
    .bind(id)
    .bind(source)
    .bind(limit as i64 + 1)
    .fetch_all(&mut *tx)
    .await
    .map_err(unavailable)?;
    tx.commit().await.map_err(unavailable)?;
    let mut next = None;
    if data.len() > limit {
        if range.csv {
            return Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                locale.text("statement-limit"),
            )
                .into_response());
        }
        data.truncate(limit);
        next = data.last().map(Event::cursor);
    }
    let ids: Vec<_> = data
        .iter()
        .filter(|row| row.kind == "adjustment")
        .map(|row| row.reference)
        .collect();
    let adjustments = history_view::adjustments(&pool, owner, &ids)
        .await
        .map_err(unavailable)?;
    let mut labels = HashMap::new();
    let mut rows = Vec::new();
    for row in data {
        let key = if row.kind == "adjustment" {
            adjustments.get(&row.reference).unwrap_or(&row.kind)
        } else {
            &row.kind
        };
        let kind = labels
            .entry(key.to_owned())
            .or_insert_with(|| {
                if key == "payment" {
                    locale.text("payment-entry")
                } else {
                    history_view::label(locale.0, key)
                }
            })
            .clone();
        rows.push(row.line(locale, kind)?);
    }
    if range.csv {
        return Ok(download(locale, &rows));
    }
    let mut kinds = vec![
        ("all", locale.text("statement-all")),
        ("payment", locale.text("payment-entry")),
    ];
    kinds.extend(history_view::KINDS.iter().map(|&key| {
        (
            key,
            if key == "adjustment" {
                locale.text("statement-adjustments")
            } else {
                history_view::label(locale.0, key)
            },
        )
    }));
    Ok(oteryn_web::render(&Statement {
        locale,
        range,
        kinds,
        rows,
        next,
        order_links: std::env::var("OTERYN_PANEL_STORE_ORDERS_ENABLED").as_deref() == Ok("true"),
    }))
}

fn unavailable(_: sqlx::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

#[cfg(test)]
#[test]
fn statement_filters_and_cells() -> Result<(), &'static str> {
    let today = day("2026-12-26").ok_or("date")?;
    let parse = |query: &str| {
        Query::<Filters>::try_from_uri(&format!("/?{query}").parse().ok()?)
            .ok()?
            .0
            .validate(today)
    };
    for invalid in [
        "kind=other",
        "kind=payment&kind=reward",
        "owner=1",
        "from=2026-01-01",
        "from=2025-02-29&to=2025-03-01",
        "from=2026-01-02&to=2026-01-01",
        "from=2025-01-01&to=2026-01-02",
        "before=bad",
        "csv=1",
    ] {
        assert!(parse(invalid).is_none(), "{invalid}");
    }
    let query = "from=2024-01-01&to=2024-12-31&kind=debt_settlement";
    let cursor = format!(
        "{}.{}.false",
        day("2024-06-01")
            .ok_or("day")?
            .midnight()
            .assume_utc()
            .unix_timestamp()
            * 1_000_000,
        Uuid::now_v7()
    );
    assert!(parse(&format!("{query}&before={cursor}")).is_some());
    assert!(parse(&format!("{query}&before={cursor}&csv=true")).is_none());
    assert!(parse(&format!("before={cursor}")).is_none());
    assert_eq!(cell("-23"), "\"-23\"");
    assert_eq!(cell("a,\"b\"\n"), "\"a,\"\"b\"\"\n\"");
    for value in ["+2+2", "-2+2", "\t=1", " @test"] {
        assert!(cell(value).starts_with("\"'"));
    }
    for locale in [Locale("pl"), Locale("en")] {
        let range = parse(query).ok_or("range")?;
        let page = Statement {
            locale,
            range,
            kinds: vec![(
                "debt_settlement",
                history_view::label(locale.0, "debt_settlement"),
            )],
            rows: vec![],
            next: Some(cursor.clone()),
            order_links: false,
        };
        let html = page.render().map_err(|_| "render")?;
        assert!(html.contains("value=\"debt_settlement\" selected"));
        assert!(html.contains("kind=debt_settlement&amp;before="));
        for key in [
            "statement",
            "statement-limit",
            "statement-invalid",
            "statement-download",
            "coins-held",
            "coins-pending",
            "coins-added",
        ] {
            assert!(!locale.text(key).is_empty());
        }
    }
    Ok(())
}
