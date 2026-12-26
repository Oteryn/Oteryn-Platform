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

/// Both player histories use the same names, including transfers where the
/// account owns the receiving entry rather than the operation.
pub const KINDS: &[&str] = &[
    "store_purchase",
    "store_reversal",
    "transfer",
    "reserve",
    "settlement",
    "release",
    "top_up",
    "reward",
    "staff_grant",
    "capture",
    "debt_settlement",
    "pass_purchase",
    "card_set_purchase",
    "transfer_reversal",
    "market_reversal",
    "adjustment",
];

pub fn payment_amount(lang: &str, amount: i64, currency: &str) -> String {
    Locale::parse(lang)
        .map(|l| l.currency(amount, currency))
        .unwrap_or_default()
}

pub fn label(lang: &str, kind: &str) -> String {
    let Ok(locale) = Locale::parse(lang) else {
        return String::new();
    };
    let key = format!("history-{}", kind.replace('_', "-"));
    let name = locale.text(&key);
    if name.is_empty() {
        locale.text("history-adjustment")
    } else {
        name
    }
}

/// Resolve only the adjustments on this page. A partial recovery has a
/// debit too, even when the remainder became debt.
pub async fn adjustments(
    pool: &PgPool,
    owner: Uuid,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, String>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_,(Uuid,String)>(
        "SELECT w.id, CASE
          WHEN w.amount < 0 AND EXISTS (
            SELECT FROM coin_purchase_reversals WHERE id=w.id AND payer_account_id=w.account_id AND debited=-w.amount
            UNION ALL SELECT FROM browser_topup_reversals WHERE id=w.id AND payer=w.account_id AND debited=-w.amount
            UNION ALL SELECT FROM coin_capture_reversals WHERE id=w.id AND payer=w.account_id AND debited=-w.amount
          ) THEN 'payment_reversal'
          WHEN w.amount < 0 AND EXISTS (
            SELECT FROM bazaar_chargeback_allocations WHERE debit_operation_id=w.id AND seller=w.account_id AND debited=-w.amount
            UNION ALL SELECT FROM bazaar_capture_reversal_allocations WHERE debit_operation_id=w.id AND seller=w.account_id AND debited=-w.amount
          ) THEN 'seller_reversal'
          WHEN w.reason='coin-purchase-refund' AND EXISTS (
            SELECT FROM wallet_lot_allocations a
            JOIN coin_purchase_orders o ON o.id=a.purchase_id AND o.payer_account_id=w.account_id
            JOIN audit_log l ON l.request_id=w.id AND l.target=o.id::text AND l.action='coin_purchase.refund_dispatched'
            WHERE a.operation_id=w.id AND a.purchase_id=w.reference_id AND a.coins=-w.amount
          ) THEN 'refund'
          WHEN EXISTS (SELECT FROM wallet_adjustments WHERE id=w.id) THEN 'adjustment'
          WHEN w.reason='allocation-refund' THEN 'purchase_return'
          WHEN w.reason='coin-purchase-refund-return' THEN 'refund_return'
          WHEN w.reason IN ('stripe-dispute-reinstatement','stripe-dispute-reinstatement-withheld') THEN 'restored'
          WHEN w.reason='bazaar-promotion' THEN 'promotion'
          WHEN w.reason='bazaar-listing-deposit' THEN 'deposit'
          WHEN w.reason='bazaar-listing-deposit-refund' THEN 'deposit_return'
          ELSE 'adjustment' END
         FROM wallet_operations w WHERE w.id=ANY($1) AND w.account_id=$2 AND w.kind='adjustment'"
    ).bind(ids).bind(owner).fetch_all(pool).await?;
    Ok(rows.into_iter().collect())
}

pub(super) fn statement_title(lang: &str) -> Option<String> {
    let locale = Locale::parse(lang).ok()?;
    (std::env::var("PANEL_PREMIUM_PAYMENTS").as_deref() == Ok("true"))
        .then(|| locale.text("history-statement"))
}

pub(super) async fn entries(
    pool: &PgPool,
    locale: Locale,
    account: Uuid,
    wallet: Vec<HistoryEntry>,
) -> Result<Vec<Entry>, sqlx::Error> {
    let ids: Vec<_> = wallet
        .iter()
        .filter(|entry| entry.kind == "adjustment")
        .map(|entry| entry.operation_id)
        .collect();
    let names = adjustments(pool, account, &ids).await?;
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
            let kind = names.get(&wallet.operation_id).unwrap_or(&wallet.kind);
            Entry {
                label: label(locale.0, kind),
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

#[cfg(test)]
#[test]
fn wallet_history_names() {
    for lang in ["pl", "en"] {
        let locale = Locale(lang);
        for kind in KINDS.iter().copied().chain([
            "seller_reversal",
            "payment_reversal",
            "refund",
            "refund_return",
            "purchase_return",
            "deposit",
            "deposit_return",
            "promotion",
            "restored",
        ]) {
            let expected = locale.text(&format!("history-{}", kind.replace('_', "-")));
            assert!(!expected.is_empty(), "{lang} {kind}");
            assert_ne!(expected, locale.text("operation"));
            assert_eq!(label(lang, kind), expected);
        }
    }
}
