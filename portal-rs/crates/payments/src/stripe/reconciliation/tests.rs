use super::*;
use crate::stripe::transport::{Reply, Transport};
use axum::http::Request;
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const ENVIRONMENT: &str = "stripe:testing";
const MERCHANT: &str = "acct_fixture";

#[derive(Default)]
struct StripeMock {
    calls: AtomicUsize,
    bad_merchant: AtomicBool,
    prevented: AtomicBool,
    unavailable: AtomicBool,
}

fn charge(id: &str, amount: i64, refunded: i64) -> Value {
    json!({
        "id": format!("ch_{id}"), "payment_intent": format!("pi_{id}"), "currency": "pln",
        "status": "succeeded", "captured": true, "livemode": false,
        "amount_captured": amount, "amount_refunded": refunded
    })
}

impl Transport for StripeMock {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(request.method(), "GET");
            assert!(request.body().is_empty());
            assert!(request.headers()["authorization"].is_sensitive());
            let query: BTreeMap<_, _> =
                form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes()).collect();
            let list = |data| json!({"data": data, "has_more": false});
            let reply = match request.uri().path() {
                "/v1/account" => {
                    json!({"id": if self.bad_merchant.load(Ordering::Relaxed) { "acct_other" } else { MERCHANT }})
                }
                "/v1/charges" => {
                    assert!(
                        query.contains_key("created[gte]") && query.contains_key("created[lt]")
                    );
                    if query.contains_key("starting_after") {
                        assert_eq!(query["starting_after"], "ch_mismatch");
                        list(vec![charge("orphan", 499, 0)])
                    } else {
                        json!({"data":[charge("match", 499, 0), charge("mismatch", 699, 0)], "has_more":true})
                    }
                }
                "/v1/refunds" if self.unavailable.load(Ordering::Relaxed) => {
                    return Err(Error::Unavailable);
                }
                "/v1/refunds" => list(vec![
                    json!({"id":"re_match","charge":"ch_older","status":"succeeded"}),
                ]),
                "/v1/charges/ch_missing" => return Err(Error::NotFound),
                "/v1/charges/ch_older" => charge("older", 499, 200),
                "/v1/disputes" => list(vec![
                    json!({
                        "id":"dp_match","charge":"ch_match","amount":499,"currency":"pln","status":if self.prevented.load(Ordering::Relaxed) { "prevented" } else { "needs_response" },"livemode":false,
                    }),
                    json!({
                        "id":"dp_pending","charge":"ch_mismatch","amount":499,"currency":"pln","status":"lost","livemode":false,
                    }),
                ]),
                "/v1/payouts" => {
                    assert!(!query.contains_key("status"));
                    assert!(
                        query.contains_key("arrival_date[gte]")
                            && query.contains_key("arrival_date[lt]")
                    );
                    list(vec![
                        json!({"id":"po_match","amount":490,"currency":"pln","status":"paid","livemode":false,
                            "automatic":true,"reconciliation_status":"completed","balance_transaction":"txn_automatic"}),
                        json!({"id":"po_mismatch","amount":492,"currency":"pln","status":"paid","livemode":false,
                            "automatic":true,"reconciliation_status":"completed","balance_transaction":"txn_other"}),
                        json!({"id":"po_manual","amount":100,"currency":"pln","status":"paid","livemode":false,
                            "automatic":false,"reconciliation_status":"not_applicable","balance_transaction":"txn_manual"}),
                    ])
                }
                "/v1/balance_transactions" => {
                    assert!(matches!(
                        query["payout"].as_ref(),
                        "po_match" | "po_mismatch"
                    ));
                    list(vec![
                        json!({"id":"txn_charge","amount":499,"fee":9,"net":490,"currency":"pln","source":"ch_match"}),
                        json!({"id":"txn_automatic","amount":-490,"fee":0,"net":-490,"currency":"pln","source":"po_match"}),
                    ].into_iter().filter(|row| query["payout"] == "po_match" || row["id"] == "txn_charge").collect())
                }
                _ => return Err(Error::InvalidInput),
            };
            serde_json::to_vec(&reply).map_err(|_| Error::Unavailable)
        })
    }
}

async fn fixture(
    pool: &PgPool,
    window: Window,
    old_open_dispute: Option<OffsetDateTime>,
) -> TestResult {
    let payer: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts (id,email,password_hash,status,locale)
         VALUES (uuidv7(),'reconcile@example.test','fixture','active','en') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    for (name, date) in [
        ("match", window.end - Duration::hours(2)),
        ("missing", window.end - Duration::hours(2)),
        ("mismatch", window.end - Duration::hours(2)),
        ("older", window.start - Duration::hours(2)),
    ] {
        let order: Uuid = sqlx::query_scalar(
            "WITH quote AS (
                INSERT INTO coin_purchase_quotes
                    (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
                VALUES (uuidv7(),$1,uuidv7(),100,499,'PLN',2,$2,$3)
                RETURNING id,package_id
            ), order_row AS (
                INSERT INTO coin_purchase_orders
                    (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,
                     environment,payment_intent_id,state,code)
                SELECT uuidv7(),$1,uuidv7(),id,package_id,100,499,'PLN',2,$2,uuidv7(),'processing','fixture'
                FROM quote RETURNING id,payment_intent_id
            ) SELECT id FROM order_row",
        ).bind(payer).bind(ENVIRONMENT).bind(date)
         .fetch_one(pool).await?;
        sqlx::query("INSERT INTO stripe_checkouts(order_id) VALUES ($1)")
            .bind(order)
            .execute(pool)
            .await?;
        sqlx::query(
            "INSERT INTO stripe_checkout_requests
                (order_id,environment,merchant,request_key,minor_units,currency,request_body)
             VALUES ($1,$2,$3,uuidv7(),499,'PLN','fixture')",
        )
        .bind(order)
        .bind(ENVIRONMENT)
        .bind(MERCHANT)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO stripe_capture_evidence
             (order_id,environment,merchant,capture_id,payment_intent,captured_at,method,market,authentication,minor_units,currency)
             VALUES ($1,$2,$3,$4,$5,$6,'card','PL','fixture',499,'PLN')",
        ).bind(order).bind(ENVIRONMENT).bind(MERCHANT).bind(format!("ch_{name}")).bind(format!("pi_{name}")).bind(date)
         .execute(pool).await?;
        if matches!(name, "match" | "mismatch") {
            let (dispute, status) = if name == "match" {
                ("dp_match", "open")
            } else {
                ("dp_pending", "lost")
            };
            let dispute_date = if name == "match" {
                old_open_dispute.unwrap_or(date)
            } else {
                date
            };
            let event = format!("evt_dispute_{name}");
            sqlx::query(
                "INSERT INTO stripe_verified_events(environment,merchant,event_id,kind,body_sha256)
                 VALUES ($1,$2,$3,'charge.dispute.updated',decode(repeat('00',32),'hex'))",
            )
            .bind(ENVIRONMENT)
            .bind(MERCHANT)
            .bind(&event)
            .execute(pool)
            .await?;
            sqlx::query(
                "INSERT INTO stripe_dispute_revisions (environment,merchant,event_id,dispute_id,order_id,payer,
                    capture_id,provider_time,status,reason,minor_units,currency)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'fixture',499,'PLN')",
            ).bind(ENVIRONMENT).bind(MERCHANT).bind(&event).bind(dispute).bind(order).bind(payer)
             .bind(format!("ch_{name}")).bind(dispute_date).bind(status).execute(pool).await?;
        }
        if name == "older" {
            sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES ($1)")
                .bind(payer)
                .execute(pool)
                .await?;
            for (event, amount) in [("evt_partial", 75_i64), ("evt_more", 200)] {
                sqlx::query(
                    "INSERT INTO stripe_events(event_id,body_sha256,outcome)
                    VALUES ($1,decode(repeat('00',32),'hex'),'applied')",
                )
                .bind(event)
                .execute(pool)
                .await?;
                sqlx::query(
                    "INSERT INTO coin_capture_reversals
                        (id,order_id,event_id,payer,phase,dispute_debit_proven,minor_units,coins,allocated,debited,created_at)
                     VALUES (uuidv7(),$1,$2,$3,'refund',false,$4,0,0,0,$5)",
                ).bind(order).bind(event).bind(payer).bind(amount).bind(window.end - Duration::hours(2)).execute(pool).await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn pg_matches_and_reports_missing_mismatched_and_unverifiable_records_on_replay() -> TestResult
{
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = database(None).await?;
    let end: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    let window = Window {
        start: end - Duration::days(3),
        end,
    };
    fixture(&pool, window, None).await?;
    let mock = Arc::new(StripeMock::default());
    let job = worker(&pool, mock.clone());

    mock.bad_merchant.store(true, Ordering::Relaxed);
    assert!(matches!(job.scan(window).await, Err(Error::InvalidInput)));
    mock.bad_merchant.store(false, Ordering::Relaxed);
    mock.unavailable.store(true, Ordering::Relaxed);
    assert!(matches!(job.scan(window).await, Err(Error::Unavailable)));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM payment_reconciliation_runs")
            .fetch_one(&pool)
            .await?,
        0
    );

    mock.unavailable.store(false, Ordering::Relaxed);
    let (left, right) = tokio::join!(job.scan(window), job.scan(window));
    left?;
    right?;
    let calls = mock.calls.load(Ordering::Relaxed);
    job.scan(window).await?;
    assert_eq!(mock.calls.load(Ordering::Relaxed), calls);
    type ComparedAmounts = (String, String, String, Option<i64>, Option<i64>);
    let rows: Vec<ComparedAmounts> = sqlx::query_as(
        "SELECT kind,reference,reason,(local_evidence->'fact'->>'amount')::bigint,
                (provider_evidence->'fact'->>'amount')::bigint
         FROM payment_reconciliation_discrepancies ORDER BY kind,reference",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        rows.iter()
            .map(|(kind, id, reason, local, remote)| (
                kind.as_str(),
                id.as_str(),
                reason.as_str(),
                *local,
                *remote
            ))
            .collect::<Vec<_>>(),
        [
            (
                "charge",
                "ch_mismatch",
                "amount_mismatch",
                Some(499),
                Some(699)
            ),
            ("charge", "ch_missing", "missing_provider", Some(499), None),
            ("charge", "ch_orphan", "missing_local", None, Some(499)),
            (
                "dispute",
                "dp_pending",
                "missing_local_reversal",
                Some(499),
                Some(499)
            ),
            (
                "payout",
                "po_manual",
                "payout_unverifiable",
                None,
                Some(100)
            ),
            ("payout", "po_mismatch", "amount_mismatch", None, Some(492)),
        ]
    );
    let stats: Value = sqlx::query_scalar(
        "SELECT after FROM audit_log WHERE action='stripe.payment_reconciliation.completed'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(stats["discrepancies"], 6);
    assert_eq!(stats["new_discrepancies"], 6);
    assert_eq!(stats["local_records"], 6);
    assert_eq!(stats["provider_records"], 9);

    // An identical observation in the following window preserves a resolved row.
    sqlx::query("UPDATE payment_reconciliation_discrepancies SET resolved_by=uuidv7(),
                 resolved_at=now(), resolution_note='Checked against payout' WHERE reference='po_manual'")
        .execute(&pool).await?;
    job.scan(Window {
        start: window.start + Duration::hours(1),
        end: window.end + Duration::hours(1),
    })
    .await?;
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM payment_reconciliation_runs), count(*),
                count(*) FILTER (WHERE resolved_at IS NULL) FROM payment_reconciliation_discrepancies",
    ).fetch_one(&pool).await?;
    assert_eq!(counts, (2, 6, 5));
    let (orders, unchanged): (i64, bool) = sqlx::query_as(
        "SELECT count(*), bool_and(state='processing' AND revision=1) FROM coin_purchase_orders",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!((orders, unchanged), (4, true));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM coin_capture_reversals")
            .fetch_one(&pool)
            .await?,
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_operations")
            .fetch_one(&pool)
            .await?,
        0
    );
    mock.prevented.store(true, Ordering::Relaxed);
    job.scan(Window {
        start: window.start + Duration::hours(2),
        end: window.end + Duration::hours(2),
    })
    .await?;
    let prevented: String = sqlx::query_scalar(
        "SELECT provider_evidence->'fact'->>'status' FROM payment_reconciliation_discrepancies
         WHERE reference='dp_match' AND reason='status_mismatch'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(prevented, "prevented");
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

async fn database(through: Option<i64>) -> TestResult<(PgPool, PgPool, String)> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("stripe_reconciliation_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let pool = connect(&url, &schema).await?;
    if let Some(version) = through {
        oteryn_db::MIGRATOR.run_to(version, &pool).await?;
    } else {
        oteryn_db::migrate(&pool).await?;
    }
    Ok((root, pool, schema))
}

async fn connect(url: &str, schema: &str) -> TestResult<PgPool> {
    let search_path = format!("SET search_path TO {schema}");
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query(AssertSqlSafe(search_path))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(url)
        .await?;
    Ok(pool)
}

fn worker(pool: &PgPool, transport: Arc<dyn Transport>) -> Reconciliation {
    Reconciliation(StripeProvider {
        pool: pool.clone(),
        environment: ENVIRONMENT.into(),
        merchant: Some(MERCHANT.into()),
        live: false,
        origin: "https://example.test".into(),
        key: "sk_test_fixture".into(),
        webhook_secret: "whsec_fixture".into(),
        transport,
    })
}

async fn horizon(pool: &PgPool) -> Result<OffsetDateTime, sqlx::Error> {
    sqlx::query_scalar("SELECT date_trunc('hour', clock_timestamp(), 'UTC') - interval '1 hour'")
        .fetch_one(pool)
        .await
}

async fn clean(worker: &Reconciliation) -> TestResult {
    oteryn_db::outbox::Cleanup::clean(worker).await?;
    Ok(())
}

fn list(data: Vec<Value>, has_more: bool) -> Value {
    json!({"data": data, "has_more": has_more})
}

fn dispute(id: &str, status: &str) -> Value {
    json!({
        "id": id, "charge": "ch_match", "amount": 499, "currency": "pln",
        "status": status, "livemode": false,
    })
}

struct AgingMock {
    old: i64,
    gap: i64,
    terminal: AtomicBool,
}

impl Transport for AgingMock {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            let query: BTreeMap<_, _> =
                form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes()).collect();
            let includes = |date, field: &str| -> Result<bool, Error> {
                let start = query
                    .get(format!("{field}[gte]").as_str())
                    .and_then(|value| value.parse::<i64>().ok())
                    .ok_or(Error::InvalidInput)?;
                let end = query
                    .get(format!("{field}[lt]").as_str())
                    .and_then(|value| value.parse::<i64>().ok())
                    .ok_or(Error::InvalidInput)?;
                Ok((start..end).contains(&date))
            };
            let terminal = self.terminal.load(Ordering::Relaxed);
            let response = match request.uri().path() {
                "/v1/account" => json!({"id": MERCHANT}),
                "/v1/charges" if includes(self.gap, "created")? => {
                    list(vec![charge("outage", 499, 0)], false)
                }
                "/v1/charges" if includes(self.old, "created")? => {
                    let mut uncaptured = charge("aging", 0, 0);
                    uncaptured["captured"] = json!(false);
                    list(vec![uncaptured], false)
                }
                "/v1/refunds" if includes(self.old, "created")? => list(
                    vec![json!({"id":"re_aging","charge":"ch_older","status":"pending"})],
                    false,
                ),
                "/v1/disputes" if includes(self.old, "created")? => {
                    list(vec![dispute("dp_provider", "under_review")], false)
                }
                "/v1/payouts" if includes(self.old, "arrival_date")? => {
                    list(vec![payout("po_aging", "in_transit", "in_progress")], false)
                }
                "/v1/charges" | "/v1/refunds" | "/v1/disputes" | "/v1/payouts" => {
                    list(vec![], false)
                }
                "/v1/refunds/re_aging" if terminal => {
                    json!({"id":"re_aging","charge":"ch_older","status":"succeeded"})
                }
                "/v1/disputes/dp_match" => {
                    dispute("dp_match", if terminal { "lost" } else { "under_review" })
                }
                "/v1/disputes/dp_provider" if terminal => dispute("dp_provider", "lost"),
                "/v1/charges/ch_aging" if terminal => charge("aging", 499, 0),
                "/v1/payouts/po_aging" if terminal => payout("po_aging", "paid", "completed"),
                "/v1/balance_transactions" if query["payout"] == "po_aging" => {
                    list(vec![balance(0, 1)], false)
                }
                "/v1/charges/ch_match" => charge("match", 499, 0),
                "/v1/charges/ch_mismatch" => charge("mismatch", 499, 0),
                "/v1/charges/ch_older" => charge("older", 499, if terminal { 300 } else { 200 }),
                "/v1/charges/ch_missing" | "/v1/disputes/dp_pending" => {
                    return Err(Error::NotFound);
                }
                _ => return Err(Error::InvalidInput),
            };
            serde_json::to_vec(&response).map_err(|_| Error::Unavailable)
        })
    }
}

#[tokio::test]
async fn pg_cleanup_follows_aged_objects_and_recovers_legacy_outage_coverage() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = database(Some(20261207200220)).await?;
    let end = horizon(&pool).await?;
    let start = end - Duration::days(12);
    let legacy = Window {
        start,
        end: start + Duration::days(3),
    };
    fixture(&pool, legacy, Some(start - Duration::days(2))).await?;
    sqlx::query(
        "INSERT INTO payment_reconciliation_runs (environment,merchant,window_start,window_end)
         VALUES ($1,$2,$3,$4)",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .bind(legacy.start)
    .bind(legacy.end)
    .execute(&pool)
    .await?;
    oteryn_db::migrate(&pool).await?;
    let mock = Arc::new(AgingMock {
        old: (start + Duration::days(1)).unix_timestamp(),
        gap: (start + Duration::days(4)).unix_timestamp(),
        terminal: AtomicBool::new(false),
    });
    clean(&worker(&pool, mock.clone())).await?;
    assert_eq!(
        sqlx::query_scalar::<_, Option<OffsetDateTime>>(
            "SELECT covered_through FROM payment_reconciliation_coverage"
        )
        .fetch_one(&pool)
        .await?,
        Some(legacy.end)
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT reference FROM payment_reconciliation_followups ORDER BY reference",
        )
        .fetch_all(&pool)
        .await?,
        [
            "ch_aging",
            "dp_match",
            "dp_provider",
            "po_aging",
            "re_aging"
        ]
    );
    assert!(!sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT FROM payment_reconciliation_discrepancies
         WHERE reference IN ('ch_outage', 'po_aging') OR reason IN ('status_mismatch', 'amount_mismatch'))",
    ).fetch_one(&pool).await?);

    // A separate worker with a fresh pool resumes entirely from PostgreSQL.
    pool.close().await;
    let pool = connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?, &schema).await?;
    mock.terminal.store(true, Ordering::Relaxed);
    let worker = worker(&pool, mock);
    for _ in 0..8 {
        clean(&worker).await?;
    }
    let repairs: Vec<(String, String)> = sqlx::query_as(
        "SELECT reference, reason FROM payment_reconciliation_discrepancies
         WHERE reference IN ('ch_aging', 'ch_older', 'ch_outage', 'dp_match', 'dp_provider', 'po_aging')
           AND (reference <> 'dp_provider' OR provider_evidence->'fact'->>'status'='lost')
         ORDER BY reference",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        repairs,
        [
            ("ch_aging".into(), "missing_local".into()),
            ("ch_older".into(), "amount_mismatch".into()),
            ("ch_outage".into(), "missing_local".into()),
            ("dp_match".into(), "status_mismatch".into()),
            ("dp_provider".into(), "missing_local".into()),
            ("po_aging".into(), "amount_mismatch".into()),
        ]
    );
    assert_eq!(
        sqlx::query_as::<_, (Option<OffsetDateTime>, bool)>(
            "SELECT covered_through, progress IS NULL FROM payment_reconciliation_coverage",
        )
        .fetch_one(&pool)
        .await?,
        (Some(end), true)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM payment_reconciliation_followups",)
            .fetch_one(&pool)
            .await?,
        0
    );
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

fn payout(id: &str, status: &str, reconciliation_status: &str) -> Value {
    json!({
        "id": id, "amount": 2_000, "currency": "pln", "status": status, "livemode": false,
        "automatic": true, "reconciliation_status": reconciliation_status, "balance_transaction": "txn_transfer",
    })
}

fn balance(id: usize, net: i64) -> Value {
    json!({"id":format!("txn_{id}"),"amount":net,"fee":0,"net":net,"currency":"pln","source":null})
}

#[derive(Default)]
struct BacklogMock {
    malformed: AtomicBool,
    repeats_earlier_page: AtomicBool,
}

impl Transport for BacklogMock {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            let query: BTreeMap<_, _> =
                form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes()).collect();
            let page = |n: usize, item: &dyn Fn(usize) -> Value| -> Result<Value, Error> {
                let start = match query.get("starting_after") {
                    Some(id) => id
                        .split('_')
                        .next_back()
                        .and_then(|part| part.parse::<usize>().ok())
                        .and_then(|position| position.checked_add(1))
                        .ok_or(Error::InvalidInput)?,
                    None => 0,
                };
                let limit = query
                    .get("limit")
                    .and_then(|value| value.parse::<usize>().ok())
                    .ok_or(Error::InvalidInput)?;
                let end = n.min(start.saturating_add(limit));
                Ok(list((start..end).map(item).collect(), end < n))
            };
            let response = match request.uri().path() {
                "/v1/account" => json!({"id": MERCHANT}),
                "/v1/charges" if self.malformed.load(Ordering::Relaxed) => {
                    list(vec![charge("0", 499, 0), charge("0", 499, 0)], true)
                }
                "/v1/charges"
                    if query.get("starting_after").is_some_and(|id| id == "ch_49")
                        && self.repeats_earlier_page.load(Ordering::Relaxed) =>
                {
                    list(vec![charge("0", 499, 0)], false)
                }
                "/v1/charges" => page(1_001, &|id| charge(&id.to_string(), 499, 0))?,
                "/v1/refunds" => page(
                    33,
                    &|id| json!({"id":format!("re_{id}"),"charge":format!("ch_older{id}"),"status":"succeeded"}),
                )?,
                "/v1/disputes" => list(vec![], false),
                path if path.starts_with("/v1/disputes/dp_local") => return Err(Error::NotFound),
                "/v1/payouts" => page(33, &|id| payout(&format!("po_{id}"), "paid", "completed"))?,
                "/v1/balance_transactions" if query["payout"] == "po_0" => {
                    page(1_001, &|id| balance(id, 1))?
                }
                "/v1/balance_transactions" if query["payout"] == "po_32" => {
                    list(vec![balance(0, 1_999)], false)
                }
                "/v1/balance_transactions" => list(vec![balance(0, 2_000)], false),
                path if path.starts_with("/v1/charges/ch_older") => {
                    charge(path.trim_start_matches("/v1/charges/ch_"), 499, 100)
                }
                "/v1/charges/ch_missing" => return Err(Error::NotFound),
                "/v1/charges/ch_match" => charge("match", 499, 0),
                "/v1/charges/ch_mismatch" => charge("mismatch", 499, 0),
                "/v1/disputes/dp_match" => dispute("dp_match", "under_review"),
                "/v1/disputes/dp_pending" => return Err(Error::NotFound),
                _ => return Err(Error::InvalidInput),
            };
            serde_json::to_vec(&response).map_err(|_| Error::Unavailable)
        })
    }
}

#[tokio::test]
async fn pg_cleanup_checkpoints_provider_payout_and_local_backlogs_with_atomic_retry() -> TestResult
{
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = database(None).await?;
    let end = horizon(&pool).await?;
    fixture(
        &pool,
        Window {
            start: end - Duration::days(3),
            end,
        },
        None,
    )
    .await?;
    // More than the old direct-lookup cap, independently of any provider list.
    sqlx::query(
        "WITH events AS (
             INSERT INTO stripe_verified_events(environment,merchant,event_id,kind,body_sha256)
             SELECT $1,$2,'evt_local'||n,'charge.dispute.updated',decode(repeat('00',32),'hex')
             FROM generate_series(1,33) AS n RETURNING event_id
         )
         INSERT INTO stripe_dispute_revisions (environment,merchant,event_id,dispute_id,order_id,payer,
             capture_id,provider_time,status,reason,minor_units,currency)
         SELECT $1,$2,events.event_id,'dp_local'||substring(events.event_id from 10), c.order_id,
                o.payer_account_id,c.capture_id,$3,'lost','fixture',499,'PLN'
         FROM events CROSS JOIN stripe_capture_evidence c JOIN coin_purchase_orders o ON o.id=c.order_id
         WHERE c.capture_id='ch_match'",
    ).bind(ENVIRONMENT).bind(MERCHANT).bind(end - Duration::hours(2)).execute(&pool).await?;

    let mock = Arc::new(BacklogMock::default());
    let first = worker(&pool, mock.clone());
    mock.malformed.store(true, Ordering::Relaxed);
    assert!(matches!(first.run().await, Err(Error::Unavailable)));
    mock.malformed.store(false, Ordering::Relaxed);
    sqlx::raw_sql(
        "CREATE FUNCTION reject_progress_fixture() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'fixture audit failure'; END; $$;
         CREATE TRIGGER reject_progress_fixture BEFORE INSERT ON audit_log
         FOR EACH ROW EXECUTE FUNCTION reject_progress_fixture();",
    )
    .execute(&pool)
    .await?;
    assert!(clean(&first).await.is_err());
    assert_eq!(
        sqlx::query_as::<_, (i64, bool, i64, i64)>(
            "SELECT revision, progress IS NOT NULL,
            (SELECT count(*) FROM payment_reconciliation_runs),
            (SELECT count(*) FROM payment_reconciliation_discrepancies)
         FROM payment_reconciliation_coverage",
        )
        .fetch_one(&pool)
        .await?,
        (0, true, 0, 0)
    );
    sqlx::query("DROP TRIGGER reject_progress_fixture ON audit_log")
        .execute(&pool)
        .await?;
    clean(&first).await?;
    let (partial, rows): (bool, i64) = sqlx::query_as(
        "SELECT progress IS NOT NULL, (SELECT count(*) FROM payment_reconciliation_discrepancies)
         FROM payment_reconciliation_coverage",
    )
    .fetch_one(&pool)
    .await?;
    assert!(partial && rows > 0 && rows < 1_001);
    assert!(!sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT FROM payment_reconciliation_discrepancies WHERE reference='po_0')",
    ).fetch_one(&pool).await?);

    mock.repeats_earlier_page.store(true, Ordering::Relaxed);
    assert!(matches!(first.run().await, Err(Error::Unavailable)));
    mock.repeats_earlier_page.store(false, Ordering::Relaxed);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT revision FROM payment_reconciliation_coverage")
            .fetch_one(&pool)
            .await?,
        1
    );

    // Restore the tracker rows through PostgreSQL's logical row representation
    // before starting the next worker, including any in-flight statement.
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(
        "CREATE TEMP TABLE saved_coverage ON COMMIT DROP AS
            SELECT to_jsonb(c) AS row FROM payment_reconciliation_coverage c;
         CREATE TEMP TABLE saved_followups ON COMMIT DROP AS
            SELECT to_jsonb(f) AS row FROM payment_reconciliation_followups f;
         CREATE TEMP TABLE saved_seen ON COMMIT DROP AS
            SELECT to_jsonb(s) AS row FROM payment_reconciliation_seen s;
         TRUNCATE payment_reconciliation_coverage, payment_reconciliation_followups, payment_reconciliation_seen;
         INSERT INTO payment_reconciliation_coverage
            SELECT (jsonb_populate_record(NULL::payment_reconciliation_coverage, row)).* FROM saved_coverage;
         INSERT INTO payment_reconciliation_followups
            SELECT (jsonb_populate_record(NULL::payment_reconciliation_followups, row)).* FROM saved_followups;
         INSERT INTO payment_reconciliation_seen
            SELECT (jsonb_populate_record(NULL::payment_reconciliation_seen, row)).* FROM saved_seen;",
    ).execute(&mut *tx).await?;
    tx.commit().await?;

    use oteryn_db::outbox;
    outbox::schedule(&pool, Reconciliation::JOB, Reconciliation::POLL_SECONDS).await?;
    let expired = outbox::claim(&pool, 1, 60)
        .await?
        .pop()
        .ok_or("original claim")?;
    sqlx::query("UPDATE outbox SET leased_until=now() - interval '1 second' WHERE id=$1")
        .bind(expired.id)
        .execute(&pool)
        .await?;
    let restarted = connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?, &schema).await?;
    let retry = outbox::claim(&restarted, 1, 60)
        .await?
        .pop()
        .ok_or("reclaimed job")?;
    assert_eq!(retry.id, expired.id);
    let second = worker(&restarted, mock);
    let (left, right) = tokio::join!(clean(&first), clean(&second));
    left?;
    right?;
    assert!(!outbox::finish(&pool, &expired, None, false).await?);
    assert!(outbox::finish(&restarted, &retry, None, false).await?);
    for _ in 0..40 {
        clean(&second).await?;
    }
    type EvidenceCounts = (i64, i64, i64, i64, i64, Option<i64>);
    let counts: EvidenceCounts = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE kind='charge' AND reason='missing_local'),
            count(*) FILTER (WHERE kind='refund' AND reason='missing_local'),
            count(*) FILTER (WHERE kind='dispute' AND reference LIKE 'dp_local%' AND reason='missing_provider'),
            count(*) FILTER (WHERE reference IN ('po_0','po_32') AND reason='amount_mismatch'),
            max((provider_evidence->'statement'->>'count')::bigint) FILTER (WHERE reference='po_0'),
            max((provider_evidence->'statement'->>'net')::bigint) FILTER (WHERE reference='po_0')
         FROM payment_reconciliation_discrepancies",
    ).fetch_one(&restarted).await?;
    assert_eq!(counts, (1_001, 33, 33, 2, 1_001, Some(1_001)));
    assert_eq!(sqlx::query_as::<_, (Option<OffsetDateTime>, bool, i64)>(
        "SELECT covered_through, progress IS NULL, (SELECT count(*) FROM payment_reconciliation_runs)
         FROM payment_reconciliation_coverage",
    ).fetch_one(&restarted).await?, (Some(end), true, 1));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE action='stripe.payment_reconciliation.completed'",
        )
        .fetch_one(&restarted)
        .await?,
        1
    );
    restarted.close().await;
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}
