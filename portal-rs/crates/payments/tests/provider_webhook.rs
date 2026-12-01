#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! OTERYN_PAYMENT_PROVIDER_WEBHOOK_V1 through the real route, the real coin
//! purchase service, Wallet ledger and PostgreSQL. The host injects storage failures.
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use oteryn_payments::{
    TestProvider,
    coin::{
        CoinOrder, CoinOrderRequest, CoinSettings, MAX_RECENT_ORDERS, OrderState, parse_packages,
    },
    coin_http,
    coin_store::{
        CoinError, CoinHost, CoinPurchases, Debit, HostFuture, MAX_OUTSTANDING_QUOTES, Ownership,
        WalletSnapshot,
    },
    provider_webhook::{
        MAX_BODY_BYTES, PATH, ProviderWebhook, SIGNATURE_HEADER, TIMESTAMP_HEADER, WebhookSettings,
        router, sign,
    },
};
use oteryn_wallet::{
    AccountState, AccountStateReader, AdjustmentAudit, AdjustmentKind, AuditHook, Ledger, Refusal,
    TransferBlockCheck, TransferPermission, WalletFlags, coin_maturity_enabled,
};
use serde_json::{Value, json};
use sqlx::{Acquire, PgConnection, PgPool, Postgres, Transaction, postgres::PgPoolOptions};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tower::ServiceExt;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const SECRET: &str = "provider-webhook-test-secret-0123456789abcdef";
const PREVIOUS: &str = "provider-webhook-previous-secret-0123456789ab";
const PACKAGE: &str = "01934f10-7c02-7001-805b-3b1122334402";

/// `fail` makes host calls fail as a storage timeout does: bit 1
/// `restriction_in`, bit 2 `credit_in`, bit 4 `reverse_in`.
#[derive(Debug, Clone)]
struct Host {
    pool: PgPool,
    fail: Arc<AtomicU8>,
    tokens: Vec<(&'static str, Uuid)>,
}
impl Host {
    fn ledger(&self) -> Ledger<Self, Self, Self> {
        Ledger::new(
            self.pool.clone(),
            WalletFlags { enabled: true },
            self.clone(),
            self.clone(),
            self.clone(),
        )
    }

    fn failing(&self, bit: u8) -> bool {
        self.fail.load(Ordering::SeqCst) & bit != 0
    }
}
impl AccountStateReader for Host {
    async fn state(&self, _: &mut PgConnection, _: Uuid) -> AccountState {
        AccountState::Active
    }
}
impl TransferBlockCheck for Host {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> TransferPermission {
        TransferPermission::Allowed
    }
}
impl AuditHook for Host {
    async fn adjustment(&self, _: &mut PgConnection, _: &AdjustmentAudit) -> bool {
        true
    }
}
impl CoinHost for Host {
    fn payer<'a>(&'a self, bearer: &'a str) -> HostFuture<'a, Result<Uuid, CoinError>> {
        Box::pin(async move {
            self.tokens
                .iter()
                .find_map(|(token, account)| (*token == bearer).then_some(*account))
                .ok_or(CoinError::Unauthorized)
        })
    }
    fn ownership(&self, _: Uuid, _: Uuid) -> HostFuture<'_, Ownership> {
        Box::pin(async { Ownership::Owned })
    }
    fn ownership_in<'a>(
        &'a self,
        _: &'a mut PgConnection,
        payer: Uuid,
        character: Uuid,
    ) -> HostFuture<'a, Ownership> {
        // The fixture's ownership is constant, including inside the issuance transaction.
        self.ownership(payer, character)
    }
    fn restriction_in<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: Uuid,
    ) -> HostFuture<'a, Result<Option<String>, CoinError>> {
        let failed = self.failing(1);
        Box::pin(async move {
            if failed {
                return Err(CoinError::Unavailable);
            }
            Ok(None)
        })
    }
    fn credit_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> HostFuture<'a, Result<(), CoinError>> {
        Box::pin(async move {
            if self.failing(2) {
                return Err(CoinError::Unavailable);
            }
            let mut attempt = tx.begin().await?;
            let result = self
                .ledger()
                .with_adjustment_kind(AdjustmentKind::TopUp)
                .adjust_in(
                    &mut attempt,
                    key,
                    payer,
                    coins,
                    payer,
                    &format!("wallet-top-up:{key}"),
                )
                .await;
            match result {
                Ok(_) => attempt.commit().await.map_err(Into::into),
                Err(oteryn_wallet::Error::Refused(Refusal::Overflow)) => {
                    attempt.rollback().await?;
                    Err(CoinError::Conflict)
                }
                Err(_) => Err(CoinError::Unavailable),
            }
        })
    }
    fn reverse_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> HostFuture<'a, Result<Debit, CoinError>> {
        Box::pin(async move {
            if self.failing(4) {
                return Err(CoinError::Unavailable);
            }
            self.ledger()
                .adjust_in(
                    tx,
                    key,
                    payer,
                    -coins,
                    payer,
                    &format!("coin-purchase-reversal:{key}"),
                )
                .await
                .map(|_| Debit::Debited)
                .map_err(|_| CoinError::Unavailable)
        })
    }
    fn wallet(&self, payer: Uuid) -> HostFuture<'_, Result<WalletSnapshot, CoinError>> {
        Box::pin(async move {
            let mut tx = self.pool.begin().await?;
            self.wallet_in(&mut tx, payer).await
        })
    }

    fn wallet_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        payer: Uuid,
    ) -> HostFuture<'a, Result<WalletSnapshot, CoinError>> {
        Box::pin(async move {
            let (balance, revision) = oteryn_wallet::read_snapshot_in(tx, payer)
                .await
                .map_err(|_| CoinError::Unavailable)?;
            Ok(WalletSnapshot {
                revision,
                total: balance.available + balance.reserved,
                available: balance.available,
            })
        })
    }
}

struct Harness {
    pool: PgPool,
    admin: PgPool,
    schema: String,
    provider: TestProvider,
}
impl Harness {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        Self::with_pool_size(8).await
    }
    async fn with_pool_size(size: u32) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!(
                "SKIPPED PostgreSQL provider webhook test: PORTAL_TEST_DATABASE_URL is unset"
            );
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        let schema = format!("provider_webhook_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let search_path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
            .max_connections(size)
            .after_connect(move |conn, _| {
                let statement = search_path.clone();
                Box::pin(async move {
                    sqlx::query(sqlx::AssertSqlSafe(statement))
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
            provider: TestProvider::new(&[9; 32])?,
        }))
    }
    fn settings(&self, enabled: bool) -> CoinSettings {
        let packages = format!(
            r#"[{{"id":"{PACKAGE}","title":"500 coins","coins":500,"price":{{"minor_units":499,"currency":"EUR","exponent":2}},"valid_for_seconds":120}}]"#
        );
        CoinSettings {
            enabled,
            packages: parse_packages(&packages).unwrap(),
            origin: "https://portal.example".to_owned(),
            environment: "testing".to_owned(),
        }
    }
    fn coins(&self, enabled: bool) -> Arc<CoinPurchases> {
        self.coins_failing(enabled, 0)
    }
    fn coins_failing(&self, enabled: bool, fail: u8) -> Arc<CoinPurchases> {
        Arc::new(CoinPurchases::new(
            self.pool.clone(),
            self.settings(enabled),
            self.provider.clone(),
            Arc::new(Host {
                fail: Arc::new(AtomicU8::new(fail)),
                ..self.host()
            }),
        ))
    }
    fn app_with(&self, coins: Arc<CoinPurchases>) -> Router {
        let settings = WebhookSettings::from_lookup(|key| match key {
            "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED" => Some("true".to_owned()),
            "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET" => Some(SECRET.to_owned()),
            "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET_PREVIOUS" => Some(PREVIOUS.to_owned()),
            _ => None,
        })
        .unwrap();
        router(Some(Arc::new(ProviderWebhook::new(
            self.pool.clone(),
            coins,
            self.provider.clone(),
            settings,
        ))))
    }
    fn app(&self) -> Router {
        self.app_with(self.coins(true))
    }
    async fn unpaid_order(&self) -> (Uuid, CoinOrder, String) {
        let coins = self.coins(true);
        let payer = Uuid::now_v7();
        let catalogue = coins.catalogue(payer, None).await.unwrap();
        let package = &catalogue.packages[0];
        let request = Uuid::now_v7();
        let order = coins
            .create_order(
                payer,
                &CoinOrderRequest {
                    request_id: request,
                    package_id: package.id,
                    quote_id: package.quote_id,
                    character_id: None,
                },
            )
            .await
            .unwrap();
        let reference: String = sqlx::query_scalar("SELECT i.provider_reference FROM payment_intents i JOIN coin_purchase_orders o ON o.payment_intent_id=i.id WHERE o.id=$1")
            .bind(order.order_id)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        (payer, order, reference)
    }
    fn host(&self) -> Host {
        Host {
            pool: self.pool.clone(),
            fail: Arc::default(),
            tokens: Vec::new(),
        }
    }
    async fn paid_order(&self) -> (Uuid, Uuid, String) {
        let (payer, order, reference) = self.unpaid_order().await;
        let paid = self
            .coins(true)
            .sandbox_complete(payer, order.order_id, true)
            .await
            .unwrap();
        assert_eq!(paid.state, OrderState::Paid);
        assert_eq!(self.balance(payer).await, 500);
        let lot: Option<(i16, i64, bool)> = sqlx::query_as(
            "SELECT hold_days,remaining,matures_at=purchased_at+interval '30 days'
             FROM wallet_purchase_lots WHERE purchase_id=$1",
        )
        .bind(order.order_id)
        .fetch_optional(&self.pool)
        .await
        .unwrap();
        assert_eq!(lot, coin_maturity_enabled().then_some((30, 500, true)));
        let split = self.host().ledger().maturity_balance(payer).await.unwrap();
        assert_eq!(
            (split.pending, split.transferable),
            if coin_maturity_enabled() {
                (500, 0)
            } else {
                (0, 500)
            }
        );
        (payer, order.request_id, reference)
    }
    async fn balance(&self, payer: Uuid) -> i64 {
        self.host().ledger().balance(payer).await.unwrap().available
    }
    async fn state(&self, payer: Uuid, request: Uuid) -> OrderState {
        self.coins(true).order(payer, request).await.unwrap().state
    }
    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    async fn outcome(&self, event_id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT outcome FROM payment_provider_webhook_events WHERE event_id=$1")
            .bind(event_id)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }
    async fn finish(self) -> TestResult {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        self.admin.close().await;
        Ok(())
    }
}

fn now() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

fn event(event_id: &str, kind: &str, reference: &str, minor_units: i64) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "version": 1,
        "event_id": event_id,
        "type": kind,
        "order_reference": reference,
        "amount": {"minor_units": minor_units, "currency": "EUR"},
    }))
    .unwrap()
}

fn signed(body: &[u8], secret: &str, timestamp: i64) -> Request<Body> {
    Request::post(PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .header(TIMESTAMP_HEADER, timestamp.to_string())
        .header(
            SIGNATURE_HEADER,
            sign(secret.as_bytes(), timestamp, body).unwrap(),
        )
        .body(Body::from(body.to_vec()))
        .unwrap()
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, body.to_vec())
}

async fn deliver(app: &Router, body: &[u8]) -> (StatusCode, Value) {
    let (status, bytes) = send(app, signed(body, SECRET, now())).await;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

#[tokio::test]
async fn refund_reverses_the_credit_once() -> TestResult {
    let h = Harness::new().await?.ok_or("PostgreSQL is required")?;
    let (payer, request, reference) = h.paid_order().await;
    let app = h.app();
    let body = event("evt_refund_1", "refund", &reference, 499);
    let unsigned = Request::post(PATH).body(Body::from(body.clone()))?;
    assert_eq!(send(&app, unsigned).await.0, StatusCode::UNAUTHORIZED);
    let wrong_currency = serde_json::to_vec(&json!({
        "version": 1, "event_id": "evt_wrong_currency", "type": "refund",
        "order_reference": reference, "amount": {"minor_units": 499, "currency": "PLN"}
    }))?;
    for invalid in [
        wrong_currency,
        event("evt_wrong_amount", "refund", &reference, 498),
        event("evt_wrong_order", "refund", "unknown-order", 499),
    ] {
        assert_eq!(
            deliver(&app, &invalid).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(h.state(payer, request).await, OrderState::Paid);
    assert_eq!(h.balance(payer).await, 500);
    let (status, reply) = deliver(&app, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        reply,
        json!({"version": 1, "event_id": "evt_refund_1", "outcome": "applied", "replay": false})
    );
    assert_eq!(h.state(payer, request).await, OrderState::Refunded);
    let (status, replay) = deliver(&app, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["replay"], true);
    assert_eq!(
        deliver(&app, &event("evt_second_refund", "refund", &reference, 499))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(h.balance(payer).await, 0);
    assert_eq!(h.outcome("evt_refund_1").await.as_deref(), Some("applied"));
    assert_eq!(
        h.count(
            "SELECT count(*) FROM coin_purchase_reversals WHERE kind='refund' AND outcome='debited'"
        )
        .await,
        1
    );
    h.finish().await
}

#[tokio::test]
async fn insufficient_refund_advances_balance_revision_without_a_wallet_debit() -> TestResult {
    let h = Harness::new().await?.ok_or("PostgreSQL is required")?;
    let (payer, request, reference) = h.paid_order().await;
    h.host()
        .ledger()
        .adjust(Uuid::now_v7(), payer, -500, payer, "spent purchase")
        .await?;

    let coins = h.coins(true);
    let before = coins.balance(payer).await?;
    assert!(!before.review_required);
    assert_eq!(before.total_coins, 0);
    let entries = h.count("SELECT count(*) FROM wallet_entries").await;

    let app = h.app_with(coins.clone());
    let refund = event("evt_spent_refund", "refund", &reference, 499);
    let (status, reply) = deliver(&app, &refund).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["outcome"], "applied");
    assert_eq!(h.state(payer, request).await, OrderState::Refunded);
    assert_eq!(
        h.count("SELECT count(*) FROM wallet_entries").await,
        entries
    );

    let after = coins.balance(payer).await?;
    assert!(after.review_required);
    assert!(after.revision > before.revision);
    assert_eq!(after.total_coins, before.total_coins);
    assert_eq!(after.available_coins, before.available_coins);
    assert_eq!(after.transferable_coins, before.transferable_coins);

    let (_, reply) = deliver(&app, &refund).await;
    assert_eq!(reply["replay"], true);
    assert_eq!(coins.balance(payer).await?, after);
    h.finish().await
}

#[tokio::test]
async fn chargeback_reverses_the_credit_once() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (payer, request, reference) = h.paid_order().await;
    let app = h.app();
    let (status, reply) = deliver(&app, &event("evt_cb_1", "chargeback", &reference, 499)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["outcome"], "applied");
    assert_eq!(
        h.count("SELECT count(*) FROM payment_intents WHERE state='chargeback'")
            .await,
        1
    );
    assert_eq!(h.state(payer, request).await, OrderState::Chargeback);
    assert_eq!(h.balance(payer).await, 0);
    assert_eq!(
        h.count("SELECT count(*) FROM coin_purchase_reversals WHERE kind='chargeback'")
            .await,
        1
    );
    h.finish().await
}

#[tokio::test]
async fn previous_secret_is_accepted_during_rotation() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (payer, _, reference) = h.paid_order().await;
    let body = event("evt_rotated", "refund", &reference, 499);
    let (status, _) = send(&h.app(), signed(&body, PREVIOUS, now())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.balance(payer).await, 0);
    h.finish().await
}

#[tokio::test]
async fn replay_with_the_same_body_applies_nothing() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (payer, request, reference) = h.paid_order().await;
    let app = h.app();
    let body = event("evt_replay", "refund", &reference, 499);
    assert_eq!(deliver(&app, &body).await.0, StatusCode::OK);
    let (status, reply) = deliver(&app, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        reply,
        json!({"version": 1, "event_id": "evt_replay", "outcome": "applied", "replay": true})
    );
    assert_eq!(h.balance(payer).await, 0);
    assert_eq!(h.state(payer, request).await, OrderState::Refunded);
    assert_eq!(
        h.count("SELECT count(*) FROM coin_purchase_reversals")
            .await,
        1
    );
    assert_eq!(
        h.count("SELECT count(*) FROM payment_provider_webhook_events")
            .await,
        1
    );
    h.finish().await
}

#[tokio::test]
async fn same_id_with_another_body_conflicts_and_is_audited() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (payer, request, reference) = h.paid_order().await;
    let app = h.app();
    assert_eq!(
        deliver(&app, &event("evt_dup", "refund", &reference, 499))
            .await
            .0,
        StatusCode::OK
    );
    let (status, reply) = deliver(&app, &event("evt_dup", "chargeback", &reference, 499)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply, Value::Null);
    assert_eq!(h.state(payer, request).await, OrderState::Refunded);
    assert_eq!(
        h.count("SELECT count(*) FROM audit_log WHERE action='payment_provider_webhook.event_replay_refused' AND target='evt_dup'")
            .await,
        1
    );
    assert_eq!(h.outcome("evt_dup").await.as_deref(), Some("applied"));
    h.finish().await
}

#[tokio::test]
async fn signature_and_timestamp_are_required() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (payer, request, reference) = h.paid_order().await;
    let app = h.app();
    let body = event("evt_auth", "refund", &reference, 499);
    let stamp = now();
    let good = sign(SECRET.as_bytes(), stamp, &body).unwrap();
    let mut flipped = good.clone().into_bytes();
    let last = flipped.len() - 1;
    flipped[last] = if flipped[last] == b'0' { b'1' } else { b'0' };
    let flipped = String::from_utf8(flipped).unwrap();
    let request_with = |headers: &[(&str, String)]| {
        let mut builder = Request::post(PATH);
        for (name, value) in headers {
            builder = builder.header(*name, value);
        }
        builder.body(Body::from(body.clone())).unwrap()
    };
    let cases = [
        // wrong secret, flipped bit, uppercase hex, missing prefix
        vec![
            (TIMESTAMP_HEADER, stamp.to_string()),
            (
                SIGNATURE_HEADER,
                sign(b"another-secret-of-sufficient-length-000", stamp, &body).unwrap(),
            ),
        ],
        vec![
            (TIMESTAMP_HEADER, stamp.to_string()),
            (SIGNATURE_HEADER, flipped),
        ],
        vec![
            (TIMESTAMP_HEADER, stamp.to_string()),
            (SIGNATURE_HEADER, good.to_uppercase()),
        ],
        vec![
            (TIMESTAMP_HEADER, stamp.to_string()),
            (SIGNATURE_HEADER, good.trim_start_matches("v1=").to_owned()),
        ],
        // signed for another timestamp
        vec![
            (TIMESTAMP_HEADER, (stamp + 1).to_string()),
            (SIGNATURE_HEADER, good.clone()),
        ],
        // missing headers
        vec![(TIMESTAMP_HEADER, stamp.to_string())],
        vec![(SIGNATURE_HEADER, good.clone())],
        vec![],
        // duplicated header
        vec![
            (TIMESTAMP_HEADER, stamp.to_string()),
            (TIMESTAMP_HEADER, stamp.to_string()),
            (SIGNATURE_HEADER, good.clone()),
        ],
        // malformed timestamp
        vec![
            (TIMESTAMP_HEADER, format!("+{stamp}")),
            (SIGNATURE_HEADER, good.clone()),
        ],
    ];
    for headers in cases {
        let (status, reply) = send(&app, request_with(&headers)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{headers:?}");
        assert!(reply.is_empty());
    }
    // Stale or future timestamps outside 300 s, correctly signed.
    for offset in [-301, 301] {
        let (status, _) = send(&app, signed(&body, SECRET, stamp + offset)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{offset}");
    }
    // At the edge of the tolerance it is accepted.
    let (status, _) = send(&app, signed(&body, SECRET, now() - 299)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.state(payer, request).await, OrderState::Refunded);
    assert_eq!(
        h.count("SELECT count(*) FROM payment_provider_webhook_events")
            .await,
        1
    );
    h.finish().await
}

#[tokio::test]
async fn flag_off_or_bad_configuration_answers_503_before_reading_the_body() {
    let off = router(None);
    let huge = vec![b'x'; MAX_BODY_BYTES * 4];
    let (status, body) = send(&off, signed(&huge, SECRET, now())).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.is_empty());
    let lookup = |pairs: &'static [(&'static str, &'static str)]| {
        move |key: &str| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).to_owned())
        }
    };
    const ON: (&str, &str) = ("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED", "true");
    const KEY: (&str, &str) = ("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET", SECRET);
    assert!(WebhookSettings::from_lookup(lookup(&[KEY])).is_none());
    assert!(
        WebhookSettings::from_lookup(lookup(&[
            ("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED", "1"),
            KEY
        ]))
        .is_none()
    );
    assert!(WebhookSettings::from_lookup(lookup(&[ON])).is_none());
    assert!(
        WebhookSettings::from_lookup(lookup(&[
            ON,
            ("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET", "short")
        ]))
        .is_none()
    );
    assert!(
        WebhookSettings::from_lookup(lookup(&[
            ON,
            KEY,
            ("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET_PREVIOUS", "short")
        ]))
        .is_none()
    );
    assert!(WebhookSettings::from_lookup(lookup(&[ON, KEY])).is_some());
    // The composition without coin purchases is off as well.
    let (status, _) = send(
        &oteryn_payments::provider_webhook::configured_router(
            PgPoolOptions::new()
                .connect_lazy("postgres://localhost/none")
                .unwrap(),
            None,
        ),
        signed(b"{}", SECRET, now()),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn oversized_body_is_refused() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let app = h.app();
    let mut body = event("evt_big", "refund", "test:none", 499);
    body.pop();
    let padding = MAX_BODY_BYTES + 1 - body.len() - r#","pad":""}"#.len();
    body.extend_from_slice(format!(r#","pad":"{}"}}"#, "x".repeat(padding)).as_bytes());
    assert_eq!(body.len(), MAX_BODY_BYTES + 1);
    // Declared length over the limit.
    let mut declared = signed(&body, SECRET, now());
    declared
        .headers_mut()
        .insert(header::CONTENT_LENGTH, body.len().to_string().parse()?);
    assert_eq!(send(&app, declared).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    // No declared length: the read itself stops at the limit.
    assert_eq!(
        send(&app, signed(&body, SECRET, now())).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        h.count("SELECT count(*) FROM payment_provider_webhook_events")
            .await,
        0
    );
    h.finish().await
}

#[tokio::test]
async fn unknown_order_is_refused_and_stored() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let app = h.app();
    let body = event("evt_unknown", "refund", "test:not-an-order", 499);
    let (status, reply) = deliver(&app, &body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply,
        json!({"version": 1, "event_id": "evt_unknown", "code": "PROVIDER_WEBHOOK_UNKNOWN_ORDER"})
    );
    assert_eq!(
        h.outcome("evt_unknown").await.as_deref(),
        Some("unknown_order")
    );
    let (status, reply) = deliver(&app, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["outcome"], "unknown_order");
    assert_eq!(reply["replay"], true);
    h.finish().await
}

#[tokio::test]
async fn l4_03_space_order_references_are_persisted_and_replayed() -> TestResult {
    let started = std::time::Instant::now();
    let h = Harness::new().await?.ok_or("PostgreSQL is required")?;
    let app = h.app();
    for kind in ["refund", "chargeback"] {
        let id = format!("space_{kind}");
        let body = event(&id, kind, " missing order ", 499);
        assert_eq!(
            deliver(&app, &body).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(h.outcome(&id).await.as_deref(), Some("unknown_order"));
        let stored: String = sqlx::query_scalar(
            "SELECT order_reference FROM payment_provider_webhook_events WHERE event_id=$1",
        )
        .bind(&id)
        .fetch_one(&h.pool)
        .await?;
        assert_eq!(stored, " missing order ");
        let (status, reply) = deliver(&app, &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["replay"], true);
        assert_eq!(reply["outcome"], "unknown_order");
    }
    h.finish().await?;
    eprintln!(
        "PG l4_03_space_order_references_are_persisted_and_replayed: {:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn unknown_type_is_stored_and_ignored() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (payer, request, reference) = h.paid_order().await;
    let app = h.app();
    let body = serde_json::to_vec(&json!({
        "version": 1,
        "event_id": "evt_other",
        "type": "payout.created",
        "order_reference": reference,
        "anything": {"nested": true},
    }))?;
    let (status, reply) = deliver(&app, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["outcome"], "ignored");
    assert_eq!(h.outcome("evt_other").await.as_deref(), Some("ignored"));
    assert_eq!(h.state(payer, request).await, OrderState::Paid);
    assert_eq!(h.balance(payer).await, 500);
    h.finish().await
}

#[tokio::test]
async fn mismatch_and_illegal_reversals_are_refused_and_stored() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (payer, request, reference) = h.paid_order().await;
    let app = h.app();
    // A partial amount is not this order's payment.
    let (status, reply) = deliver(&app, &event("evt_partial", "refund", &reference, 100)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply["code"], "PROVIDER_WEBHOOK_EVENT_REJECTED");
    assert_eq!(h.outcome("evt_partial").await.as_deref(), Some("rejected"));
    assert_eq!(h.balance(payer).await, 500);
    assert_eq!(h.state(payer, request).await, OrderState::Paid);
    // Refund, then a second refund under another event ID.
    assert_eq!(
        deliver(&app, &event("evt_r1", "refund", &reference, 499))
            .await
            .0,
        StatusCode::OK
    );
    let (status, reply) = deliver(&app, &event("evt_r2", "refund", &reference, 499)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply["code"], "PROVIDER_WEBHOOK_ILLEGAL_TRANSITION");
    assert_eq!(
        h.outcome("evt_r2").await.as_deref(),
        Some("illegal_transition")
    );
    assert_eq!(h.balance(payer).await, 0);
    h.finish().await
}

#[tokio::test]
async fn malformed_verified_body_is_refused_unrecorded() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let app = h.app();
    let bodies = [
        b"not json".to_vec(),
        serde_json::to_vec(&json!({"version": 2, "event_id": "e", "type": "refund"}))?,
        serde_json::to_vec(&json!({"version": 1, "event_id": "has space", "type": "x"}))?,
        serde_json::to_vec(
            &json!({"version": 1, "event_id": "e", "type": "refund", "order_reference": "r"}),
        )?,
        serde_json::to_vec(
            &json!({"version": 1, "event_id": "e", "type": "refund", "order_reference": "r", "amount": {"minor_units": 0, "currency": "EUR"}}),
        )?,
        serde_json::to_vec(
            &json!({"version": 1, "event_id": "e", "type": "refund", "order_reference": "r", "amount": {"minor_units": 1, "currency": "EUR"}, "extra": 1}),
        )?,
    ];
    for body in bodies {
        assert_eq!(deliver(&app, &body).await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        h.count("SELECT count(*) FROM payment_provider_webhook_events")
            .await,
        0
    );
    h.finish().await
}

#[tokio::test]
async fn unknown_effect_records_nothing_and_a_retry_applies() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (payer, request, reference) = h.paid_order().await;
    let body = event("evt_retry", "refund", &reference, 499);
    // The coin service cannot decide (here: switched off): 503, nothing recorded.
    let (status, reply) = deliver(&h.app_with(h.coins(false)), &body).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply, Value::Null);
    assert_eq!(h.outcome("evt_retry").await, None);
    assert_eq!(h.balance(payer).await, 500);
    let (status, reply) = deliver(&h.app(), &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["replay"], false);
    assert_eq!(h.state(payer, request).await, OrderState::Refunded);
    assert_eq!(h.balance(payer).await, 0);
    h.finish().await
}

async fn assert_retry_applies_once(
    h: &Harness,
    app: &Router,
    body: &[u8],
    payer: Uuid,
    order: Uuid,
) {
    let decisions = "SELECT count(*) FROM payment_provider_webhook_events";
    let debits = "SELECT count(*) FROM wallet_entries WHERE available_delta < 0";
    assert_eq!(h.count(decisions).await, 0);
    assert_eq!(h.count(debits).await, 0);
    assert_eq!(h.state(payer, order).await, OrderState::Paid);
    assert_eq!(h.balance(payer).await, 500);

    for replay in [false, true] {
        let (status, reply) = deliver(app, body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["outcome"], "applied");
        assert_eq!(reply["replay"], replay);
    }
    assert_eq!(h.count(decisions).await, 1);
    assert_eq!(h.count(debits).await, 1);
    assert_eq!(h.state(payer, order).await, OrderState::Refunded);
    assert_eq!(h.balance(payer).await, 0);
}

#[tokio::test]
async fn stalled_upload_deadline_allows_exact_retry() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (payer, order, reference) = h.paid_order().await;
    let app = h.app();
    let body = event("evt_stalled_upload", "refund", &reference, 499);
    let timestamp = now();
    let signature = sign(SECRET.as_bytes(), timestamp, &body).ok_or("could not sign test event")?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(axum::serve(listener, app.clone()).into_future());
    let mut upload = BufReader::new(TcpStream::connect(addr).await?);
    let prefix = format!(
        "POST {PATH} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n\
         {TIMESTAMP_HEADER}: {timestamp}\r\n{SIGNATURE_HEADER}: {signature}\r\n\r\n",
        body.len()
    );
    upload.write_all(prefix.as_bytes()).await?;
    // Send one byte and leave the upload open while waiting for the response.
    upload.write_all(&body[..1]).await?;
    let mut status_line = String::new();
    let result = timeout(Duration::from_secs(6), upload.read_line(&mut status_line)).await;
    server.abort();
    result.expect("stalled upload exceeded the handler deadline")?;
    assert_eq!(status_line.split_whitespace().nth(1), Some("503"));

    assert_retry_applies_once(&h, &app, &body, payer, order).await;
    h.finish().await
}

#[tokio::test]
async fn held_event_lock_deadline_allows_exact_retry() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (payer, order, reference) = h.paid_order().await;
    let app = h.app();
    let event_id = format!("evt_held_lock_{}", Uuid::now_v7());
    let body = event(&event_id, "refund", &reference, 499);

    let mut lock = h.pool.begin().await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('payment_provider_webhook:' || $1, 0))",
    )
    .bind(event_id)
    .execute(&mut *lock)
    .await?;
    // PostgreSQL should stop the lock wait before the handler deadline.
    let result = timeout(Duration::from_secs(4), deliver(&app, &body)).await;
    lock.rollback().await?;
    let (status, reply) = result.expect("event lock exceeded the transaction budget");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply, Value::Null);

    assert_retry_applies_once(&h, &app, &body, payer, order).await;
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_deliveries_of_one_event_apply_once() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    for round in 0..5 {
        let (payer, request, reference) = h.paid_order().await;
        let app = h.app();
        let body = event(&format!("evt_parallel_{round}"), "refund", &reference, 499);
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let tasks: Vec<_> = (0..2)
            .map(|_| {
                let (app, body, barrier) = (app.clone(), body.clone(), barrier.clone());
                tokio::spawn(async move {
                    let request = signed(&body, SECRET, now());
                    barrier.wait().await;
                    let response = app.oneshot(request).await.unwrap();
                    let status = response.status();
                    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
                    (status, serde_json::from_slice::<Value>(&bytes).unwrap())
                })
            })
            .collect();
        let mut replays = Vec::new();
        for task in tasks {
            let (status, reply) = task.await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(reply["outcome"], "applied");
            replays.push(reply["replay"].as_bool().unwrap());
        }
        replays.sort_unstable();
        assert_eq!(replays, [false, true], "exactly one delivery applies");
        assert_eq!(h.balance(payer).await, 0);
        assert_eq!(h.state(payer, request).await, OrderState::Refunded);
    }
    assert_eq!(
        h.count("SELECT count(*) FROM coin_purchase_reversals")
            .await,
        5
    );
    h.finish().await
}

#[tokio::test]
async fn failure_after_the_event_insert_rolls_back_the_reversal_and_a_retry_applies_once()
-> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (payer, request, reference) = h.paid_order().await;
    // Fails the delivery's commit, after the event row and the reversal were written.
    sqlx::query("CREATE FUNCTION test_fail_event() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RAISE EXCEPTION 'forced failure after the event insert'; END$$")
        .execute(&h.pool)
        .await?;
    sqlx::query("CREATE CONSTRAINT TRIGGER test_fail_event AFTER INSERT ON payment_provider_webhook_events DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION test_fail_event()")
        .execute(&h.pool)
        .await?;
    let app = h.app();
    let body = event("evt_atomic", "refund", &reference, 499);
    let (status, reply) = deliver(&app, &body).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply, Value::Null);
    assert_eq!(h.outcome("evt_atomic").await, None);
    assert_eq!(h.balance(payer).await, 500);
    assert_eq!(h.state(payer, request).await, OrderState::Paid);
    assert_eq!(
        h.count("SELECT count(*) FROM coin_purchase_reversals")
            .await,
        0
    );
    assert_eq!(
        h.count(
            "SELECT count(*) FROM payment_events WHERE provider_event_id LIKE 'provider-webhook:%'"
        )
        .await,
        0
    );
    sqlx::query("DROP TRIGGER test_fail_event ON payment_provider_webhook_events")
        .execute(&h.pool)
        .await?;
    let (status, reply) = deliver(&app, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        reply,
        json!({"version": 1, "event_id": "evt_atomic", "outcome": "applied", "replay": false})
    );
    assert_eq!(h.outcome("evt_atomic").await.as_deref(), Some("applied"));
    assert_eq!(h.balance(payer).await, 0);
    assert_eq!(h.state(payer, request).await, OrderState::Refunded);
    assert_eq!(
        h.count(
            "SELECT count(*) FROM coin_purchase_reversals WHERE kind='refund' AND outcome='debited'"
        )
        .await,
        1
    );
    // A later delivery of the same event is a replay and applies nothing.
    let (status, reply) = deliver(&app, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["replay"], true);
    assert_eq!(h.balance(payer).await, 0);
    assert_eq!(
        h.count("SELECT count(*) FROM coin_purchase_reversals")
            .await,
        1
    );
    h.finish().await
}

#[tokio::test]
async fn audit_09_01_ceiling_settlement_is_held_and_balance_readable() -> TestResult {
    let started = std::time::Instant::now();
    let h = Harness::new().await?.ok_or("PostgreSQL is required")?;
    let payer = Uuid::now_v7();
    let mut settings = h.settings(true);
    settings.packages[0].coins = 1;
    let coins = CoinPurchases::new(
        h.pool.clone(),
        settings,
        h.provider.clone(),
        Arc::new(h.host()),
    );
    h.host()
        .ledger()
        .adjust(
            Uuid::now_v7(),
            payer,
            oteryn_payments::coin::MAX_COINS,
            payer,
            "ceiling fixture",
        )
        .await?;
    let catalogue = coins.catalogue(payer, None).await?;
    let package = &catalogue.packages[0];
    let order = coins
        .create_order(
            payer,
            &CoinOrderRequest {
                request_id: Uuid::now_v7(),
                package_id: package.id,
                quote_id: package.quote_id,
                character_id: None,
            },
        )
        .await?;
    let held = coins.sandbox_complete(payer, order.order_id, true).await?;
    assert_eq!(held.state, OrderState::Processing);
    assert!(held.review_required);
    assert!(held.receipt_id.is_none());
    let balance = coins.balance(payer).await?;
    assert_eq!(balance.total_coins, oteryn_payments::coin::MAX_COINS);
    assert!(balance.review_required);
    assert_eq!(h.count("SELECT count(*) FROM invoices").await, 0);
    assert_eq!(
        h.count("SELECT count(*) FROM payment_intents WHERE state='succeeded'")
            .await,
        1
    );
    let reference: String = sqlx::query_scalar("SELECT provider_reference FROM payment_intents")
        .fetch_one(&h.pool)
        .await?;
    let (status, reply) = deliver(&h.app(), &event("held_refund", "refund", &reference, 499)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["outcome"], "applied");
    let state: String = sqlx::query_scalar("SELECT state FROM payment_intents")
        .fetch_one(&h.pool)
        .await?;
    assert_eq!(state, "refunded", "held refund must update the intent");
    h.finish().await?;
    eprintln!(
        "PG audit_09_01_ceiling_settlement_is_held_and_balance_readable: {:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn audit_09_05_catalogue_reuses_caps_and_prunes_quotes() -> TestResult {
    const LIMIT: i64 = 100;
    const PRUNE_BATCH: i64 = 100;
    let started = std::time::Instant::now();
    let h = Harness::new().await?.ok_or("PostgreSQL is required")?;
    let coins = h.coins(true);
    let payer = Uuid::now_v7();
    let mut issued = std::collections::HashSet::new();
    for _ in 0..LIMIT {
        assert!(issued.insert(coins.catalogue(payer, None).await?.packages[0].quote_id));
    }
    for _ in 0..110 {
        assert!(issued.contains(&coins.catalogue(payer, None).await?.packages[0].quote_id));
    }
    assert_eq!(
        coins
            .catalogue(payer, Some(Uuid::now_v7()))
            .await
            .unwrap_err(),
        CoinError::Unavailable
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM coin_purchase_quotes WHERE payer_account_id=$1")
            .bind(payer)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(count, LIMIT);
    let concurrent_payer = Uuid::now_v7();
    for _ in 0..LIMIT - 1 {
        coins
            .catalogue(concurrent_payer, Some(Uuid::now_v7()))
            .await?;
    }
    let (a, b, c, d) = tokio::join!(
        coins.catalogue(concurrent_payer, Some(Uuid::now_v7())),
        coins.catalogue(concurrent_payer, Some(Uuid::now_v7())),
        coins.catalogue(concurrent_payer, Some(Uuid::now_v7())),
        coins.catalogue(concurrent_payer, Some(Uuid::now_v7())),
    );
    let outcomes = [a, b, c, d];
    assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        outcomes
            .iter()
            .filter(|r| matches!(r, Err(CoinError::Unavailable)))
            .count(),
        3
    );
    // A multi-package catalogue cannot leave a partial issuance at the cap.
    let partial_payer = Uuid::now_v7();
    for _ in 0..LIMIT - 1 {
        coins.catalogue(partial_payer, None).await?;
    }
    let mut settings = h.settings(true);
    let mut extra = settings.packages[0].clone();
    extra.id = Uuid::now_v7();
    settings.packages.push(extra);
    let two_packages = CoinPurchases::new(
        h.pool.clone(),
        settings,
        h.provider.clone(),
        Arc::new(h.host()),
    );
    assert_eq!(
        two_packages
            .catalogue(partial_payer, None)
            .await
            .unwrap_err(),
        CoinError::Unavailable
    );
    let partial_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM coin_purchase_quotes WHERE payer_account_id=$1")
            .bind(partial_payer)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(partial_count, LIMIT - 1);
    let (paid_payer, _, _) = h.paid_order().await;
    sqlx::query("UPDATE coin_purchase_quotes SET expires_at=clock_timestamp()-interval '1 second'")
        .execute(&h.pool)
        .await?;
    // Expiry alone cannot reset the rolling issuance allowance.
    assert_eq!(
        coins.catalogue(payer, None).await.unwrap_err(),
        CoinError::Unavailable
    );
    sqlx::query("UPDATE coin_purchase_quotes SET created_at=clock_timestamp()-interval '2 hours'")
        .execute(&h.pool)
        .await?;
    // Even an unconsumed flag cannot make an order-referenced quote deletable.
    sqlx::query("UPDATE coin_purchase_quotes SET consumed_at=NULL WHERE payer_account_id=$1")
        .bind(paid_payer)
        .execute(&h.pool)
        .await?;
    coins.catalogue(payer, None).await?;
    coins.catalogue(concurrent_payer, None).await?;
    coins.catalogue(paid_payer, None).await?;
    assert_eq!(h.count("SELECT count(*) FROM coin_purchase_quotes q JOIN coin_purchase_orders o ON o.quote_id=q.id").await, 1);
    sqlx::query("INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,created_at,maturity_policy) SELECT gen_random_uuid(),$1,$2,1,1,'EUR',2,'testing',clock_timestamp()-interval '1 second',clock_timestamp()-interval '2 hours', (SELECT maturity_policy FROM coin_purchase_quotes WHERE payer_account_id=$1 LIMIT 1) FROM generate_series(1,250)")
        .bind(payer).bind(Uuid::now_v7()).execute(&h.pool).await?;
    assert_eq!(
        coins
            .catalogue(payer, Some(Uuid::now_v7()))
            .await
            .unwrap_err(),
        CoinError::Unavailable
    );
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM coin_purchase_quotes WHERE payer_account_id=$1 AND expires_at<=clock_timestamp()")
        .bind(payer).fetch_one(&h.pool).await?;
    assert_eq!(remaining, 250 - PRUNE_BATCH);
    coins.catalogue(payer, Some(Uuid::now_v7())).await?;
    coins.catalogue(payer, None).await?;
    let expired: i64 = sqlx::query_scalar("SELECT count(*) FROM coin_purchase_quotes WHERE payer_account_id=$1 AND expires_at<=clock_timestamp()")
        .bind(payer).fetch_one(&h.pool).await?;
    assert_eq!(expired, 0);
    h.finish().await?;
    eprintln!(
        "PG audit_09_05_catalogue_reuses_caps_and_prunes_quotes: {:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn native_order_history_recovers_a_lost_response_at_the_quote_cap() -> TestResult {
    const CATALOGUE: &str = "/api/v1/native-account/coin-purchases/catalogue";
    const ORDERS: &str = "/api/v1/native-account/coin-purchases/orders";
    const REQUESTS: &str = "/api/v1/native-account/coin-purchases/requests";
    let h = Harness::new().await?.ok_or("PostgreSQL is required")?;
    let payer = Uuid::now_v7();
    let other = Uuid::now_v7();
    let app = || {
        let service = Arc::new(CoinPurchases::new(
            h.pool.clone(),
            h.settings(true),
            TestProvider::new(&[9; 32]).unwrap(),
            Arc::new(Host {
                tokens: vec![("payer-token", payer), ("other-token", other)],
                ..h.host()
            }),
        ));
        coin_http::router(h.pool.clone(), Some(service))
    };
    let get = |path: &str, bearer: &str| {
        Request::get(path)
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap()
    };
    let post = |body: &Value| {
        Request::post(ORDERS)
            .header(header::AUTHORIZATION, "Bearer payer-token")
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    let issuing_app = app();
    let mut first_request = Value::Null;
    let mut last_request = Value::Null;
    for index in 0..MAX_OUTSTANDING_QUOTES {
        let (status, catalogue) = send(&issuing_app, get(CATALOGUE, "payer-token")).await;
        assert_eq!(status, StatusCode::OK);
        let catalogue: Value = serde_json::from_slice(&catalogue)?;
        last_request = json!({
            "version": 1,
            "request_id": Uuid::now_v7(),
            "package_id": PACKAGE,
            "quote_id": catalogue["packages"][0]["quote_id"],
            "character_id": null,
        });
        if index == 0 {
            first_request = last_request.clone();
        }
        let response = issuing_app.clone().oneshot(post(&last_request)).await?;
        assert_eq!(response.status(), StatusCode::OK);
        // Simulate a caller that loses the response and then forgets its request ID.
        drop(response);
    }
    drop(issuing_app);

    // Older consumed quotes still count while their orders await payment.
    sqlx::query(
        "UPDATE coin_purchase_quotes SET created_at=now()-interval '2 hours',
            consumed_at=now()-interval '2 hours', expires_at=now()-interval '2 hours'
         WHERE payer_account_id=$1",
    )
    .bind(payer)
    .execute(&h.pool)
    .await?;
    let pending = "SELECT count(*) FROM coin_purchase_quotes q JOIN coin_purchase_orders o
                   ON o.quote_id=q.id WHERE q.consumed_at IS NOT NULL AND o.state='awaiting_payment'";
    assert_eq!(h.count(pending).await, MAX_OUTSTANDING_QUOTES);

    let recovery_app = app();
    assert_eq!(
        send(&recovery_app, get(CATALOGUE, "payer-token")).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (status, history) = send(&recovery_app, get(ORDERS, "payer-token")).await;
    assert_eq!(status, StatusCode::OK);
    let history: Vec<Value> = serde_json::from_slice(&history)?;
    assert_eq!(i64::try_from(history.len())?, MAX_RECENT_ORDERS);
    let recovered = &history[0];
    assert_eq!(recovered["request_id"], last_request["request_id"]);
    assert_eq!(recovered["state"], "awaiting_payment");
    let detail = format!("{REQUESTS}/{}", recovered["request_id"].as_str().unwrap());
    for request in [get(&detail, "payer-token"), post(&last_request)] {
        let (status, body) = send(&recovery_app, request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(serde_json::from_slice::<Value>(&body)?, *recovered);
    }

    assert_eq!(
        send(&recovery_app, get(ORDERS, "other-token")).await,
        (StatusCode::OK, b"[]".to_vec())
    );
    assert_eq!(
        send(&recovery_app, get(&detail, "other-token")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&recovery_app, get(ORDERS, "invalid-token")).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(
            &recovery_app,
            get(&format!("{ORDERS}?payer_account_id={payer}"), "other-token")
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(h.count(pending).await, MAX_OUTSTANDING_QUOTES);
    // Expiry advances the revision of an older order while leaving the history sort key intact.
    let old: Uuid = serde_json::from_value(first_request["request_id"].clone())?;
    sqlx::query(
        "UPDATE coin_purchase_orders SET created_at=now()-interval '25 hours' WHERE request_id=$1",
    )
    .bind(old)
    .execute(&h.pool)
    .await?;
    let expiry =
        oteryn_payments::order_expiry::OrderExpiry::configured(h.pool.clone(), |key| match key {
            "PORTAL_COIN_PURCHASES_ENABLED" => Some("true".into()),
            "OTERYN_ENV" => Some("testing".into()),
            "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.example".into()),
            _ => None,
        })
        .ok_or("expiry must be enabled")?;
    assert_eq!(expiry.run().await?, 1);
    let mut path = ORDERS.to_owned();
    let mut oldest = None;
    let mut seen = std::collections::BTreeSet::new();
    loop {
        let response = recovery_app
            .clone()
            .oneshot(get(&path, "payer-token"))
            .await?;
        let next = response.headers().get(header::LINK).cloned();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 65536).await?;
        let page: Vec<Value> = serde_json::from_slice(&bytes)?;
        for row in &page {
            assert!(seen.insert(row["request_id"].as_str().unwrap().to_owned()));
        }
        if let Some(link) = next {
            path = link
                .to_str()?
                .strip_prefix('<')
                .and_then(|link| link.strip_suffix(">; rel=\"next\""))
                .ok_or("invalid next link")?
                .to_owned();
            assert_eq!(
                send(&recovery_app, get(&path, "other-token")).await,
                (StatusCode::OK, b"[]".to_vec())
            );
        } else {
            oldest = page.last().cloned();
        }
        if oldest.is_some() || page.is_empty() {
            break;
        }
    }
    assert_eq!(seen.len(), MAX_OUTSTANDING_QUOTES as usize);
    let oldest = oldest.ok_or("oldest order missing")?;
    assert_eq!(oldest["request_id"], first_request["request_id"]);
    assert_eq!(oldest["state"], "failed");
    assert_eq!(oldest["checkout_url"], Value::Null);
    for request in [
        get(&format!("{REQUESTS}/{old}"), "payer-token"),
        post(&first_request),
    ] {
        let (status, body) = send(&recovery_app, request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(serde_json::from_slice::<Value>(&body)?, oldest);
    }
    assert_eq!(
        send(
            &recovery_app,
            get(&format!("{ORDERS}?after={old}&after={old}"), "payer-token")
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let off = coin_http::router(h.pool.clone(), None);
    assert_eq!(
        send(&off, get(ORDERS, "payer-token")).await,
        (StatusCode::SERVICE_UNAVAILABLE, vec![])
    );
    assert_eq!(h.count(pending).await, MAX_OUTSTANDING_QUOTES - 1);
    for query in [
        "SELECT count(*) FROM coin_purchase_quotes",
        "SELECT count(*) FROM coin_purchase_orders",
        "SELECT count(*) FROM payment_intents",
    ] {
        assert_eq!(h.count(query).await, MAX_OUTSTANDING_QUOTES);
    }
    h.finish().await
}

/// A coin event signed for `CoinPurchases::webhook` (the sandbox event shape).
fn coin_event(h: &Harness, intent: Uuid, reference: &str, state: &str) -> (Vec<u8>, Vec<u8>) {
    let body = serde_json::to_vec(&json!({
        "event_id": format!("coin-test:{intent}:{state}"),
        "intent_id": intent,
        "provider_reference": reference,
        "amount": {"minor_units": 499, "currency": "EUR"},
        "state": state,
    }))
    .unwrap();
    let signature = h.provider.sign(&body).unwrap();
    (body, signature)
}

#[tokio::test]
async fn host_storage_failure_in_a_coin_event_is_unavailable_and_a_retry_applies_once() -> TestResult
{
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    // An unpaid order with its intent: create it, open the checkout.
    let coins = h.coins(true);
    let payer = Uuid::now_v7();
    let catalogue = coins.catalogue(payer, None).await.unwrap();
    let package = &catalogue.packages[0];
    let request = Uuid::now_v7();
    let order = coins
        .create_order(
            payer,
            &CoinOrderRequest {
                request_id: request,
                package_id: package.id,
                quote_id: package.quote_id,
                character_id: None,
            },
        )
        .await
        .unwrap();
    coins.checkout(payer, order.order_id).await.unwrap();
    let (intent, reference): (Uuid, String) = sqlx::query_as("SELECT i.id, i.provider_reference FROM payment_intents i JOIN coin_purchase_orders o ON o.payment_intent_id=i.id WHERE o.id=$1")
        .bind(order.order_id)
        .fetch_one(&h.pool)
        .await?;
    // Supply the sandbox's verified capture evidence so this event reaches the
    // injected credit failure under either maturity setting.
    if coin_maturity_enabled() {
        sqlx::query(
            "UPDATE coin_purchase_orders SET sandbox_captured_at=clock_timestamp() WHERE id=$1",
        )
        .bind(order.order_id)
        .execute(&h.pool)
        .await?;
    }
    let (paid, paid_sig) = coin_event(&h, intent, &reference, "succeeded");
    // The payer's restriction read, then the credit, fail: retryable, nothing kept.
    for fail in [1, 2] {
        assert!(matches!(
            h.coins_failing(true, fail).webhook(&paid, &paid_sig).await,
            Err(oteryn_payments::Error::Unavailable)
        ));
        assert_eq!(h.state(payer, request).await, OrderState::AwaitingPayment);
        assert_eq!(h.balance(payer).await, 0);
    }
    assert_eq!(
        coins.webhook(&paid, &paid_sig).await?,
        oteryn_payments::WebhookOutcome::Applied
    );
    assert_eq!(
        coins.webhook(&paid, &paid_sig).await?,
        oteryn_payments::WebhookOutcome::Replay
    );
    assert_eq!(h.state(payer, request).await, OrderState::Paid);
    assert_eq!(h.balance(payer).await, 500);
    // The reversal debit fails: retryable, the credit stays, nothing recorded.
    let (refund, refund_sig) = coin_event(&h, intent, &reference, "refunded");
    assert!(matches!(
        h.coins_failing(true, 4).webhook(&refund, &refund_sig).await,
        Err(oteryn_payments::Error::Unavailable)
    ));
    assert_eq!(h.state(payer, request).await, OrderState::Paid);
    assert_eq!(h.balance(payer).await, 500);
    assert_eq!(
        h.count("SELECT count(*) FROM coin_purchase_reversals")
            .await,
        0
    );
    assert_eq!(
        coins.webhook(&refund, &refund_sig).await?,
        oteryn_payments::WebhookOutcome::Applied
    );
    assert_eq!(
        coins.webhook(&refund, &refund_sig).await?,
        oteryn_payments::WebhookOutcome::Replay
    );
    assert_eq!(h.state(payer, request).await, OrderState::Refunded);
    assert_eq!(h.balance(payer).await, 0);
    h.finish().await
}

#[tokio::test]
async fn second_full_refund_before_credit_is_refused() -> TestResult {
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let (_, _, reference) = h.unpaid_order().await;
    let app = h.app();
    let first = event("refund_first", "refund", &reference, 499);
    let (status, reply) = deliver(&app, &first).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["outcome"], "applied");
    let (status, reply) = deliver(&app, &event("refund_second", "refund", &reference, 499)).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "second full refund"
    );
    assert_eq!(reply["code"], "PROVIDER_WEBHOOK_ILLEGAL_TRANSITION");
    assert_eq!(
        h.outcome("refund_second").await.as_deref(),
        Some("illegal_transition")
    );
    assert_eq!(
        h.count("SELECT count(*) FROM coin_purchase_reversals")
            .await,
        1
    );
    h.finish().await
}

#[tokio::test]
async fn verified_precredit_reversal_releases_capacity_and_fences_late_settlement() -> TestResult {
    let h = Harness::new().await?.ok_or("PostgreSQL is required")?;
    let (payer, order, reference) = h.unpaid_order().await;
    let coins = h.coins(true);
    for _ in 1..MAX_OUTSTANDING_QUOTES {
        let catalogue = coins.catalogue(payer, None).await?;
        let package = catalogue.packages.first().ok_or("package fixture")?;
        coins
            .create_order(
                payer,
                &CoinOrderRequest {
                    request_id: Uuid::now_v7(),
                    package_id: package.id,
                    quote_id: package.quote_id,
                    character_id: None,
                },
            )
            .await?;
    }
    sqlx::query("UPDATE coin_purchase_quotes SET created_at=now()-interval '2 hours'")
        .execute(&h.pool)
        .await?;
    let unavailable = || coins.catalogue(payer, None);
    assert!(matches!(unavailable().await, Err(CoinError::Unavailable)));
    let app = h.app();
    let mismatch = event("refund_wrong_amount", "refund", &reference, 498);
    assert_eq!(
        deliver(&app, &mismatch).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert!(matches!(unavailable().await, Err(CoinError::Unavailable)));

    let refund = event("refund_verified", "refund", &reference, 499);
    let (status, reply) = deliver(&app, &refund).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["outcome"], "applied");
    assert_eq!(deliver(&app, &refund).await.1["replay"], true);
    let reviewed = coins.order(payer, order.request_id).await?;
    assert!(reviewed.review_required);
    assert_eq!(reviewed.state, OrderState::Processing);
    assert!(matches!(
        coins.reconcile(payer, order.request_id).await,
        Err(CoinError::Conflict)
    ));

    // A verified late success still hits the immutable fence.
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    let (paid, signature) = coin_event(&h, intent, &reference, "succeeded");
    assert_eq!(
        coins.webhook(&paid, &signature).await?,
        oteryn_payments::WebhookOutcome::Applied
    );
    assert_eq!(coins.order(payer, order.request_id).await?, reviewed);
    assert_eq!(h.balance(payer).await, 0);
    let stored: (String, String) = sqlx::query_as(
        "SELECT r.outcome,i.state FROM coin_purchase_reversals r JOIN payment_intents i ON i.id=$2 WHERE r.order_id=$1",
    ).bind(order.order_id).bind(intent).fetch_one(&h.pool).await?;
    assert_eq!(stored, ("fenced".into(), "refunded".into()));

    let catalogue = coins.catalogue(payer, None).await?;
    let package = catalogue.packages.first().ok_or("replacement quote")?;
    let request = CoinOrderRequest {
        request_id: Uuid::now_v7(),
        package_id: package.id,
        quote_id: package.quote_id,
        character_id: None,
    };
    let replacement = coins.create_order(payer, &request).await?;
    assert_eq!(replacement.state, OrderState::AwaitingPayment);
    assert_eq!(coins.create_order(payer, &request).await?, replacement);
    assert!(matches!(unavailable().await, Err(CoinError::Unavailable)));
    h.finish().await
}

struct Handoff {
    payer: Uuid,
    seller: Uuid,
    purchase: Uuid,
    reference: String,
    listing: Uuid,
}

impl Handoff {
    async fn new(h: &Harness, reserved: bool) -> Self {
        let (payer, order, reference) = h.unpaid_order().await;
        let intent = sqlx::query_scalar(
            "UPDATE coin_purchase_orders SET sandbox_captured_at=now()-interval '181 days'
             WHERE id=$1 RETURNING payment_intent_id",
        )
        .bind(order.order_id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
        let (body, signature) = coin_event(h, intent, &reference, "succeeded");
        h.coins(true).webhook(&body, &signature).await.unwrap();
        // With the flag off this represents a lot from a previous deployment.
        sqlx::query(
            "INSERT INTO wallet_purchase_lots
             (purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,
              sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
             VALUES($1,$2,$3,'fixture',$4,'fixture',true,now(),now(),0,'fixture',500,500)
             ON CONFLICT(purchase_id) DO NOTHING",
        )
        .bind(order.order_id)
        .bind(payer)
        .bind(intent)
        .bind(&reference)
        .execute(&h.pool)
        .await
        .unwrap();
        let seller = Uuid::now_v7();
        let listing = Uuid::now_v7();
        let mut tx = h.pool.begin().await.unwrap();
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
            .bind(seller)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO bazaar_listings
             (id,owner,kind,form,currency,price,accept_offers,state,ends_at,leader,leader_max,
              reservation,mature_coin_funding)
             VALUES($1,$2,'character','auction','coins',500,false,'awaiting_delivery',
                    now(),$3,500,$1,true)",
        )
        .bind(listing)
        .bind(seller)
        .bind(payer)
        .execute(&mut *tx)
        .await
        .unwrap();
        if reserved {
            Self::hold(&mut tx, listing, payer).await;
        }
        sqlx::query(
            r#"INSERT INTO bazaar_game_outbox
             (operation_id,issuance_key,listing_id,actor_id,command,source_revision,intent,
              binding_digest,projection_epoch,recovery_generation)
             VALUES($1,'fixture',$2,$3,'BindBazaarCharacterTransfer',1,
                    '{"purpose":"BAZAAR_SETTLEMENT"}',repeat('0',64),1,1)"#,
        )
        .bind(Uuid::now_v7())
        .bind(listing)
        .bind(seller)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        Self {
            payer,
            seller,
            purchase: order.order_id,
            reference,
            listing,
        }
    }

    async fn hold(db: &mut PgConnection, listing: Uuid, payer: Uuid) {
        sqlx::query("INSERT INTO bazaar_coin_holds(id,account_id,amount) VALUES($1,$2,500)")
            .bind(listing)
            .bind(payer)
            .execute(&mut *db)
            .await
            .unwrap();
        Self::reserve(db, listing, payer, 500).await.unwrap();
    }

    async fn reserve(
        db: &mut PgConnection,
        listing: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> Result<(), oteryn_wallet::Error> {
        let operation = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'reserve',$2,$3)",
        )
        .bind(operation)
        .bind(payer)
        .bind(coins)
        .execute(&mut *db)
        .await?;
        oteryn_wallet::bazaar_funding::reserve_in(db, operation, (listing, payer), coins).await
    }

    async fn capture(&self, db: &mut PgConnection, reserve_first: bool) {
        let capture = Uuid::now_v7();
        let sale = Uuid::now_v7();
        sqlx::query("SELECT pg_advisory_xact_lock_shared(64002)")
            .execute(&mut *db)
            .await
            .unwrap();
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id IN ($1,$2) ORDER BY account_id FOR UPDATE")
            .bind(self.payer).bind(self.seller).fetch_all(&mut *db).await.unwrap();
        if reserve_first {
            Self::hold(db, self.listing, self.payer).await;
        }
        sqlx::query(
            "INSERT INTO bazaar_settlements
             (id,listing_id,buyer,seller,currency,amount,commission,seller_net,reservation,
              idempotency_key,completed_at)
             VALUES($1,$2,$3,$4,'coins',500,50,450,$2,'fixture',now())",
        )
        .bind(sale)
        .bind(self.listing)
        .bind(self.payer)
        .bind(self.seller)
        .execute(&mut *db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,counterparty_id,amount,reference_id)
                     VALUES($1,'capture',$2,$3,500,$4)",
        )
        .bind(capture)
        .bind(self.payer)
        .bind(self.seller)
        .bind(sale)
        .execute(&mut *db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
             VALUES($1,$2,$3,0,-500)",
        )
        .bind(Uuid::now_v7())
        .bind(capture)
        .bind(self.payer)
        .execute(&mut *db)
        .await
        .unwrap();
        oteryn_wallet::bazaar_funding::dispose_in(
            db,
            capture,
            (self.listing, self.payer),
            500,
            false,
        )
        .await
        .unwrap();
        oteryn_wallet::bazaar_funding::credit_sale_in(db, capture, sale, self.seller, 500, 450)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE bazaar_coin_holds SET amount=0,completed=true,settlement_id=$2 WHERE id=$1",
        )
        .bind(self.listing)
        .bind(sale)
        .execute(db)
        .await
        .unwrap();
    }

    fn event(&self, id: &str, kind: &str) -> Vec<u8> {
        event(id, kind, &self.reference, 499)
    }
}

#[tokio::test]
async fn reversal_routes_after_concurrent_bazaar_capture() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new().await?.ok_or("PostgreSQL is required")?;
    // Start with no visible funding for the purchase. Stage both the hold and
    // capture under the shared gate, as one still-uncommitted transaction.
    let handoff = Handoff::new(&h, false).await;
    let mut capture = h.pool.begin().await?;
    handoff.capture(&mut capture, true).await;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *capture)
        .await?;
    let app = h.app();
    let body = handoff.event("evt_capture_race", "chargeback");
    let delivery = tokio::spawn(async move { deliver(&app, &body).await });
    timeout(Duration::from_secs(2), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(&h.admin)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    capture.commit().await?;
    assert_eq!(delivery.await?.0, StatusCode::OK);
    assert_eq!(h.balance(handoff.seller).await, 0);
    assert_eq!(
        h.count("SELECT count(*) FROM coin_outstanding_debts WHERE owed>0")
            .await,
        0
    );
    h.finish().await
}

#[tokio::test]
async fn ambiguous_reversal_commits_wait_with_one_pool_connection() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::with_pool_size(1)
        .await?
        .ok_or("PostgreSQL is required")?;
    let handoff = Handoff::new(&h, true).await;
    let app = h.app();
    let body = handoff.event("evt_ambiguous_one_connection", "refund");
    assert_eq!(
        send(&app, signed(&body, SECRET, now())).await,
        (StatusCode::SERVICE_UNAVAILABLE, Vec::new())
    );
    assert_eq!(
        h.count("SELECT count(*) FROM bazaar_reversal_waits").await,
        1
    );
    assert_eq!(
        h.outcome("evt_ambiguous_one_connection").await.as_deref(),
        Some("pending")
    );
    assert_eq!(
        deliver(&app, &body).await,
        (StatusCode::SERVICE_UNAVAILABLE, Value::Null)
    );
    assert_eq!(
        h.count("SELECT count(*) FROM coin_purchase_reversals")
            .await,
        0
    );
    h.finish().await
}

#[tokio::test]
async fn terminal_reversal_releases_fence_for_all_waiting_events() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new().await?.ok_or("PostgreSQL is required")?;
    let handoff = Handoff::new(&h, true).await;
    let app = h.app();
    let refund = handoff.event("evt_waiting_refund", "refund");
    let chargeback = handoff.event("evt_waiting_chargeback", "chargeback");
    assert_eq!(
        deliver(&app, &refund).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        deliver(&app, &chargeback).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        h.count("SELECT count(*) FROM bazaar_reversal_waits").await,
        2
    );
    let mut capture = h.pool.begin().await?;
    handoff.capture(&mut capture, false).await;
    capture.commit().await?;
    // Model a seller who spent part of the settled proceeds before the retry.
    let mut tx = h.pool.begin().await?;
    h.host()
        .ledger()
        .with_coin_maturity(true)
        .adjust_in(
            &mut tx,
            Uuid::now_v7(),
            handoff.seller,
            -1,
            handoff.seller,
            "seller-spend-fixture",
        )
        .await?;
    tx.commit().await?;
    assert_eq!(deliver(&app, &refund).await.0, StatusCode::OK);
    // The chargeback has not retried. Another mature reserve must already work.
    let mut tx = h.pool.begin().await?;
    h.host()
        .credit_in(&mut tx, Uuid::now_v7(), handoff.payer, 50)
        .await?;
    Handoff::reserve(&mut tx, Uuid::now_v7(), handoff.payer, 50).await?;
    tx.commit().await?;
    assert_eq!(
        h.count("SELECT count(*) FROM bazaar_reversal_waits").await,
        0
    );

    assert_eq!(
        h.count("SELECT count(*) FROM bazaar_closed_reversal_waits")
            .await,
        2
    );
    let changed_chargeback = event(
        "evt_waiting_chargeback",
        "chargeback",
        &handoff.reference,
        498,
    );
    assert_eq!(
        deliver(&app, &changed_chargeback).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        deliver(&app, &chargeback).await,
        (
            StatusCode::OK,
            json!({"version":1,"event_id":"evt_waiting_chargeback","outcome":"applied","replay":false})
        )
    );
    assert_eq!(
        deliver(&app, &chargeback).await,
        (
            StatusCode::OK,
            json!({"version":1,"event_id":"evt_waiting_chargeback","outcome":"applied","replay":true})
        )
    );
    assert_eq!(
        h.count("SELECT count(*) FROM coin_purchase_reversals")
            .await,
        1
    );
    assert_eq!(
        h.count("SELECT count(*) FROM bazaar_chargeback_allocations")
            .await,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM coin_purchase_orders WHERE id=$1")
            .bind(handoff.purchase)
            .fetch_one(&h.pool)
            .await?,
        "chargeback"
    );
    h.finish().await
}
