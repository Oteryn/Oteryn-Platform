use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use oteryn_wallet::HistoryEntry;
use sqlx::Row;

use super::{
    BrowserSession, Error, HISTORY_PAGE_SIZE, Locale, Paging, PgPool, Shop, Uuid, account, failure,
    uuid7,
};

pub(super) struct Entry {
    pub(super) wallet: HistoryEntry,
    pub(super) label: String,
    pub(super) is_purchase: bool,
    pub(super) is_settlement: bool,
    pub(super) units: Vec<Unit>,
}

pub(super) struct Unit {
    pub(super) operation: Option<Uuid>,
    pub(super) product: String,
    pub(super) quantity: i32,
    pub(super) state: String,
    pub(super) awaiting_evidence: bool,
}

fn delivery_label(unit: &str, operation: Option<&str>, has_receipt: bool) -> (&'static str, bool) {
    match (unit, operation) {
        // The coins are back, whatever became of an open refund request.
        ("REFUNDED", _) => ("delivery-refunded", false),
        (_, Some("REOPENED")) => ("delivery-reopened", true),
        (_, None) => ("unavailable", false),
        ("DELIVERY_PENDING", _) => ("delivery-pending", true),
        ("CLAIM_PENDING", _) | (_, Some("CLAIM_PENDING")) => ("delivery-claim-pending", true),
        _ if !has_receipt => ("unavailable", false),
        ("DELIVERED", _) => ("delivery-delivered", false),
        ("CLAIMED", _) => ("delivery-claimed", false),
        ("REVOKED", _) => ("delivery-revoked", false),
        ("RECLAIMED", _) => ("delivery-reclaimed", false),
        ("MANUAL_REVIEW", _) => ("delivery-review", false),
        ("REVERSAL_PARTIAL", _) => ("delivery-partial", false),
        _ => ("unavailable", false),
    }
}

pub(super) async fn entries(
    pool: &PgPool,
    locale: Locale,
    account: Uuid,
    wallet: Vec<HistoryEntry>,
) -> Result<Vec<Entry>, sqlx::Error> {
    let purchases: Vec<_> = wallet
        .iter()
        .filter(|entry| entry.kind == "store_purchase")
        .map(|entry| entry.operation_id)
        .collect();
    let mut by_purchase = HashMap::<Uuid, Vec<Unit>>::new();
    if !purchases.is_empty() {
        let units = sqlx::query(
            "SELECT o.wallet_operation_id, u.grant_key, u.quantity, u.state,
                    latest.operation_id, latest.operation_state,
                    COALESCE(latest.has_receipt, false) AS has_receipt
             FROM store_orders o
             JOIN store_order_lines l USING (order_id)
             JOIN store_fulfilment_units u USING (line_id)
             LEFT JOIN LATERAL (
                 SELECT s.operation_id, CASE WHEN s.state = 'PENDING' AND s.operation_kind = 'CLAIM'
                             AND u.state = 'DELIVERED' THEN 'CLAIM_PENDING'
                             ELSE s.state END AS operation_state,
                        bool_or(r.receipt_id IS NOT NULL) OVER () AS has_receipt
                 FROM store_operations s
                 LEFT JOIN store_receipts r ON r.operation_id = s.operation_id
                     AND r.issuer_authority = s.issuer_authority
                     AND r.superseded_by_restore_event_id IS NULL
                 WHERE s.entitlement_id = u.entitlement_id
                 ORDER BY (s.state = 'REOPENED') DESC, s.source_revision DESC LIMIT 1
             ) latest ON true
             WHERE o.account_id = $1 AND u.account_id = $1 AND o.wallet_operation_id = ANY($2)
             ORDER BY o.wallet_operation_id, u.unit_index",
        )
        .bind(account)
        .bind(&purchases)
        .fetch_all(pool)
        .await?;
        for row in units {
            let (key, awaiting_evidence) = delivery_label(
                row.try_get("state")?,
                row.try_get("operation_state")?,
                row.try_get("has_receipt")?,
            );
            by_purchase
                .entry(row.try_get("wallet_operation_id")?)
                .or_default()
                .push(Unit {
                    operation: row.try_get("operation_id")?,
                    product: row.try_get("grant_key")?,
                    quantity: row.try_get("quantity")?,
                    state: locale.text(key),
                    awaiting_evidence,
                });
        }
    }
    Ok(wallet
        .into_iter()
        .map(|wallet| {
            let key = match wallet.kind.as_str() {
                "store_purchase" => "history-store-purchase",
                "store_reversal" => "history-store-reversal",
                "transfer" => "history-transfer",
                "reserve" => "history-reserve",
                "settlement" => "history-settlement",
                "release" => "history-release",
                _ => "operation",
            };
            Entry {
                label: locale.text(key),
                is_purchase: wallet.kind == "store_purchase",
                is_settlement: wallet.kind == "settlement",
                units: by_purchase.remove(&wallet.operation_id).unwrap_or_default(),
                wallet,
            }
        })
        .collect())
}

#[cfg(test)]
#[test]
fn delivery_evidence_states() {
    for (unit, operation, has_receipt, expected) in [
        (
            "DELIVERY_PENDING",
            Some("PENDING"),
            false,
            ("delivery-pending", true),
        ),
        (
            "CLAIM_PENDING",
            Some("PENDING"),
            false,
            ("delivery-claim-pending", true),
        ),
        (
            "CLAIMED",
            Some("COMMITTED"),
            true,
            ("delivery-claimed", false),
        ),
        (
            "MANUAL_REVIEW",
            Some("REJECTED"),
            true,
            ("delivery-review", false),
        ),
        (
            "REVERSAL_PARTIAL",
            Some("COMMITTED"),
            true,
            ("delivery-partial", false),
        ),
        (
            "DELIVERED",
            Some("REOPENED"),
            false,
            ("delivery-reopened", true),
        ),
        (
            "REFUNDED",
            Some("REOPENED"),
            false,
            ("delivery-refunded", false),
        ),
        ("DELIVERED", None, false, ("unavailable", false)),
        (
            "DELIVERED",
            Some("COMMITTED"),
            false,
            ("unavailable", false),
        ),
    ] {
        assert_eq!(delivery_label(unit, operation, has_receipt), expected);
        for language in ["pl", "en"] {
            assert!(!Locale(language).text(expected.0).is_empty());
        }
    }
}

#[derive(Template)]
#[template(path = "store/redemptions.html", config = "src/web_askama.toml")]
struct RedemptionsPage {
    lang: &'static str,
    title: String,
    history: String,
    skip: String,
    date: String,
    empty: String,
    next: String,
    entries: Vec<Redemption>,
    before: Option<Uuid>,
}

struct Redemption {
    code: String,
    redeemed_at: time::OffsetDateTime,
    reward: String,
    amount: i64,
    state: String,
}

pub(super) fn redemptions_title(lang: &str) -> String {
    Locale::parse(lang)
        .map(|locale| locale.text("redemption-history"))
        .unwrap_or_default()
}

pub(super) async fn codes(
    State(shop): State<Shop>,
    Extension(session): Extension<BrowserSession>,
    Path(lang): Path<String>,
    query: Result<Query<Paging>, QueryRejection>,
) -> Response {
    let locale = match Locale::parse(&lang) {
        Ok(locale) => locale,
        Err(status) => return status.into_response(),
    };
    let owner = match account(&shop, &session, locale).await {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    let invalid_cursor = || {
        let mut response = failure(locale, Error::Invalid);
        *response.status_mut() = StatusCode::BAD_REQUEST;
        response
    };
    let Ok(Query(query)) = query else {
        return invalid_cursor();
    };
    if query.before.is_some_and(|id| !uuid7(id)) {
        return invalid_cursor();
    }

    let (entries, before) = match redemption_page(&shop.pool, locale, owner, query.before).await {
        Ok(page) => page,
        Err(_) => return failure(locale, Error::Unavailable),
    };
    oteryn_web::render(&RedemptionsPage {
        lang: locale.0,
        title: locale.text("redemption-history"),
        history: locale.text("history"),
        skip: locale.text("skip"),
        date: locale.text("date"),
        empty: locale.text("redemption-history-empty"),
        next: locale.text("next"),
        entries,
        before,
    })
}

async fn redemption_page(
    pool: &PgPool,
    locale: Locale,
    owner: Uuid,
    before: Option<Uuid>,
) -> Result<(Vec<Redemption>, Option<Uuid>), sqlx::Error> {
    let mut rows = sqlx::query(
        "SELECT r.id, r.created_at, c.support_prefix, b.kind, b.amount, g.status
         FROM code_redemptions r
         JOIN gift_codes c ON c.id = r.code_id
         JOIN code_batches b ON b.id = c.batch_id
         LEFT JOIN code_game_commands g ON g.redemption_id = r.id
         WHERE r.account_id = $1 AND ($2::uuid IS NULL OR r.id < $2)
         ORDER BY r.id DESC
         LIMIT $3",
    )
    .bind(owner)
    .bind(before)
    .bind(HISTORY_PAGE_SIZE as i64 + 1)
    .fetch_all(pool)
    .await?;
    let mut next = None;
    if rows.len() > HISTORY_PAGE_SIZE {
        rows.truncate(HISTORY_PAGE_SIZE);
        next = rows.last().map(|row| row.try_get("id")).transpose()?;
    }

    let entries = rows
        .into_iter()
        .map(|row| {
            let prefix: &str = row.try_get("support_prefix")?;
            let (reward, state) = match row.try_get::<&str, _>("kind")? {
                // The redemption and its account grant commit in the same transaction.
                "coins" => ("redemption-coins", "redemption-granted"),
                "premium_days" => ("redemption-premium-days", "redemption-granted"),
                "item_grant" => {
                    let status: Option<&str> = row.try_get("status")?;
                    let state = match status {
                        Some("pending") => "delivery-pending",
                        _ => "unavailable",
                    };
                    ("redemption-items", state)
                }
                _ => ("unavailable", "unavailable"),
            };
            Ok(Redemption {
                code: format!("{prefix}-****-****-****"),
                redeemed_at: row.try_get("created_at")?,
                reward: locale.text(reward),
                amount: row.try_get("amount")?,
                state: locale.text(state),
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok((entries, next))
}

#[cfg(test)]
#[path = "web_redemptions_tests.rs"]
mod redemption_tests;
