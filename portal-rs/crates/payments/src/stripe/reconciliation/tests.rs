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
            let list = |data: Vec<Value>| json!({"data": data, "has_more": false});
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
                    assert_eq!(query["status"], "paid");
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

async fn fixture(pool: &PgPool, window: Window) -> TestResult {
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
             .bind(format!("ch_{name}")).bind(date).bind(status).execute(pool).await?;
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

async fn database(url: &str) -> TestResult<(PgPool, PgPool, String)> {
    let root = PgPool::connect(url).await?;
    let schema = format!("stripe_reconciliation_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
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
    oteryn_db::migrate(&pool).await?;
    Ok((pool, root, schema))
}

async fn reconciliation_db() -> TestResult<(PgPool, PgPool, String)> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, root, schema) = database(&url).await?;
    Ok((root, pool, schema))
}

async fn close_reconciliation_db(root: PgPool, pool: PgPool, schema: String) -> TestResult {
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

fn reconciliation(pool: PgPool, transport: Arc<dyn Transport>) -> Reconciliation {
    Reconciliation(StripeProvider {
        pool,
        environment: ENVIRONMENT.into(),
        merchant: Some(MERCHANT.into()),
        live: false,
        checkout_ready: true,
        origin: "https://example.test".into(),
        key: "sk_test_fixture".into(),
        webhook_secret: "whsec_fixture".into(),
        transport,
    })
}

#[tokio::test]
async fn pg_matches_and_reports_missing_mismatched_and_unverifiable_records_on_replay() -> TestResult
{
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, root, schema) = database(&url).await?;
    let end: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    let window = Window {
        start: end - Duration::days(3),
        end,
    };
    fixture(&pool, window).await?;
    let mock = Arc::new(StripeMock::default());
    let job = reconciliation(pool.clone(), mock.clone());

    mock.bad_merchant.store(true, Ordering::Relaxed);
    assert!(matches!(
        job.scan(window).await,
        Err(ScanError::Payment(Error::InvalidInput))
    ));
    mock.bad_merchant.store(false, Ordering::Relaxed);
    mock.unavailable.store(true, Ordering::Relaxed);
    assert!(matches!(
        job.scan(window).await,
        Err(ScanError::Payment(Error::Unavailable))
    ));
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
    close_reconciliation_db(root, pool, schema).await
}

struct CoverageMock {
    refund_start: i64,
    paginated: AtomicBool,
    cursor_resumed: AtomicBool,
}

impl Transport for CoverageMock {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            assert_eq!(request.method(), "GET");
            let query: BTreeMap<_, _> =
                form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes()).collect();
            let list = |data: Vec<Value>| json!({"data": data, "has_more": false});
            let reply = match request.uri().path() {
                "/v1/account" => json!({"id": MERCHANT}),
                "/v1/charges" | "/v1/disputes" | "/v1/payouts" => list(Vec::new()),
                "/v1/refunds" => {
                    let start: i64 = query["created[gte]"]
                        .parse()
                        .map_err(|_| Error::InvalidInput)?;
                    let end: i64 = query["created[lt]"]
                        .parse()
                        .map_err(|_| Error::InvalidInput)?;
                    let limit: usize = query["limit"].parse().map_err(|_| Error::InvalidInput)?;
                    let mut entries = (0..1034)
                        .filter(|i| {
                            // 1001 refunds fall on one second. Another 33 target
                            // different older captures in the following second.
                            let created = self.refund_start + i64::from(*i >= 1001);
                            (start..end).contains(&created)
                        })
                        .rev()
                        .peekable();
                    if let Some(after) = query.get("starting_after") {
                        let after = after
                            .strip_prefix("re_")
                            .ok_or(Error::InvalidInput)?
                            .parse::<i32>()
                            .map_err(|_| Error::InvalidInput)?;
                        while entries.peek().is_some_and(|entry| *entry >= after) {
                            entries.next();
                        }
                        if limit < 50 {
                            self.cursor_resumed.store(true, Ordering::Relaxed);
                        }
                    }
                    let data = entries
                        .by_ref()
                        .take(limit)
                        .map(|i| {
                            let charge = if i < 1001 {
                                "ch_older_bulk".to_owned()
                            } else {
                                format!("ch_older{i}")
                            };
                            json!({"id":format!("re_{i}"), "charge":charge, "status":"succeeded"})
                        })
                        .collect::<Vec<_>>();
                    let has_more = entries.peek().is_some();
                    if has_more && limit == 50 {
                        self.paginated.store(true, Ordering::Relaxed);
                    }
                    json!({"data":data,"has_more":has_more})
                }
                path if path.starts_with("/v1/charges/ch_older") => {
                    charge(path.trim_start_matches("/v1/charges/ch_"), 499, 200)
                }
                _ => return Err(Error::InvalidInput),
            };
            serde_json::to_vec(&reply).map_err(|_| Error::Unavailable)
        })
    }
}

async fn current_cutoff(pool: &PgPool) -> TestResult<OffsetDateTime> {
    Ok(sqlx::query_scalar(
        "SELECT date_trunc('hour', clock_timestamp(), 'UTC') - interval '1 hour'",
    )
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
async fn pg_reconciliation_resumes_dense_and_missed_coverage() -> TestResult {
    use oteryn_db::outbox::Cleanup;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_db().await?;
    let end = current_cutoff(&pool).await?;
    let last_end = end - Duration::days(8);
    sqlx::query(
        "INSERT INTO payment_reconciliation_runs(environment,merchant,window_start,window_end)
         VALUES($1,$2,$3-interval '3 days',$3)",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .bind(last_end)
    .execute(&pool)
    .await?;
    let mock = Arc::new(CoverageMock {
        refund_start: (last_end + Duration::hours(1)).unix_timestamp(),
        paginated: AtomicBool::new(false),
        cursor_resumed: AtomicBool::new(false),
    });
    let progress = || {
        sqlx::query_as::<_, (OffsetDateTime, OffsetDateTime, OffsetDateTime)>(
            "SELECT window_start,covered_until,window_end FROM payment_reconciliation_runs
         WHERE covered_until IS NOT NULL ORDER BY window_end DESC LIMIT 1",
        )
        .fetch_one(&pool)
    };
    reconciliation(pool.clone(), mock.clone()).clean().await?;
    assert!(mock.paginated.load(Ordering::Relaxed));
    assert_eq!(progress().await?, (last_end, last_end, end));
    // Recreate the worker after every attempt to exercise only durable progress.
    for _ in 0..180 {
        reconciliation(pool.clone(), mock.clone()).clean().await?;
        if progress().await?.1 == end {
            break;
        }
    }
    assert_eq!(progress().await?, (last_end, end, end));
    assert!(mock.cursor_resumed.load(Ordering::Relaxed));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM payment_reconciliation_discrepancies
         WHERE kind='refund' AND reason='missing_local'",
        )
        .fetch_one(&pool)
        .await?,
        34
    );
    close_reconciliation_db(root, pool, schema).await
}

struct LateWinMock;

impl Transport for LateWinMock {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            assert_eq!(request.method(), "GET");
            let reply = match request.uri().path() {
                "/v1/account" => json!({"id":MERCHANT}),
                "/v1/charges" | "/v1/refunds" | "/v1/disputes" | "/v1/payouts" => {
                    json!({"data":[],"has_more":false})
                }
                "/v1/disputes/dp_match" => {
                    json!({"id":"dp_match","charge":"ch_match","amount":499,"currency":"pln","status":"needs_response","livemode":false})
                }
                "/v1/disputes/dp_pending" => {
                    json!({"id":"dp_pending","charge":"ch_mismatch","amount":499,"currency":"pln","status":"won","livemode":false})
                }
                _ => return Err(Error::InvalidInput),
            };
            serde_json::to_vec(&reply).map_err(|_| Error::Unavailable)
        })
    }
}

#[tokio::test]
async fn pg_reconciliation_revisits_older_locally_lost_disputes() -> TestResult {
    use oteryn_db::outbox::Cleanup;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_db().await?;
    let old_end = current_cutoff(&pool).await? - Duration::days(90);
    fixture(
        &pool,
        Window {
            start: old_end - Duration::days(3),
            end: old_end,
        },
    )
    .await?;
    sqlx::query(
        "INSERT INTO stripe_events(event_id,body_sha256,outcome)
         VALUES ('evt_old_loss',decode(repeat('00',32),'hex'),'applied')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO coin_capture_reversals
            (id,order_id,event_id,payer,phase,dispute_id,dispute_debit_proven,minor_units,coins,allocated,debited)
         SELECT uuidv7(),order_id,'evt_old_loss',payer,'lost',dispute_id,false,minor_units,0,0,0
         FROM stripe_dispute_revisions WHERE dispute_id='dp_pending'",
    )
    .execute(&pool)
    .await?;
    reconciliation(pool.clone(), Arc::new(LateWinMock))
        .clean()
        .await?;
    let evidence: (String, String, i64) = sqlx::query_as(
        "SELECT local_evidence->'fact'->>'status',provider_evidence->'fact'->>'status',
                (local_evidence->>'reversal_amount')::bigint
         FROM payment_reconciliation_discrepancies
         WHERE reference='dp_pending' AND reason='status_mismatch'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(evidence, ("lost".into(), "won".into(), 499));
    close_reconciliation_db(root, pool, schema).await
}

#[derive(Default)]
struct BusyStripe {
    first_charge_pages: AtomicUsize,
    readbacks: AtomicUsize,
    stop_once: AtomicBool,
}

impl Transport for BusyStripe {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            let query: BTreeMap<_, _> =
                form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes()).collect();
            let path = request.uri().path();
            let data = match path {
                "/v1/account" => {
                    return serde_json::to_vec(&json!({"id":MERCHANT}))
                        .map_err(|_| Error::Unavailable);
                }
                "/v1/charges" => {
                    let start = match query.get("starting_after") {
                        Some(cursor) => cursor
                            .strip_prefix("ch_busy_")
                            .and_then(|value| value.parse::<usize>().ok())
                            .and_then(|value| value.checked_add(1))
                            .ok_or(Error::InvalidInput)?,
                        None => {
                            self.first_charge_pages.fetch_add(1, Ordering::Relaxed);
                            0
                        }
                    };
                    let end = (start + 50).min(1001);
                    let rows: Vec<_> = (start..end)
                        .map(|index| charge(&format!("busy_{index}"), 499, 0))
                        .collect();
                    json!({"data":rows,"has_more":end<1001})
                }
                "/v1/refunds" => {
                    let rows: Vec<_> = (0..33).map(|index| json!({
                        "id":format!("re_{index}"),"charge":format!("ch_old_{index}"),"status":"succeeded"
                    })).collect();
                    json!({"data":rows,"has_more":false})
                }
                "/v1/payouts" => {
                    let rows: Vec<_> = (0..33).map(|index| json!({
                        "id":format!("po_{index}"),"livemode":false,"amount":100,"currency":"pln",
                        "status":"paid","automatic":false,"reconciliation_status":"not_applicable"
                    })).collect();
                    json!({"data":rows,"has_more":false})
                }
                "/v1/disputes" => json!({"data":[],"has_more":false}),
                path if path.starts_with("/v1/charges/ch_old_") => {
                    self.readbacks.fetch_add(1, Ordering::Relaxed);
                    if path.ends_with("_2") && self.stop_once.swap(false, Ordering::Relaxed) {
                        return Err(Error::Unavailable);
                    }
                    charge(path.trim_start_matches("/v1/charges/ch_"), 499, 100)
                }
                _ => return Err(Error::InvalidInput),
            };
            serde_json::to_vec(&data).map_err(|_| Error::Unavailable)
        })
    }
}

#[tokio::test]
async fn postgres_reconciliation_resumes_a_window_over_page_and_lookup_limits() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, root, schema) = database(&url).await?;
    let mock = Arc::new(BusyStripe {
        stop_once: AtomicBool::new(true),
        ..Default::default()
    });
    let job = Reconciliation(StripeProvider {
        pool: pool.clone(),
        environment: ENVIRONMENT.into(),
        merchant: Some(MERCHANT.into()),
        live: false,
        checkout_ready: true,
        origin: "https://example.test".into(),
        key: "sk_test_fixture".into(),
        webhook_secret: "whsec_fixture".into(),
        transport: mock.clone(),
    });

    assert!(job.clean().await.is_err());
    let first_readbacks = mock.readbacks.load(Ordering::Relaxed);
    assert!(first_readbacks > 1);
    assert_eq!(mock.first_charge_pages.load(Ordering::Relaxed), 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM payment_reconciliation_runs")
            .fetch_one(&pool)
            .await?,
        0
    );

    job.clean().await?;
    assert_eq!(mock.first_charge_pages.load(Ordering::Relaxed), 1);
    assert_eq!(mock.readbacks.load(Ordering::Relaxed), 34);
    let result: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE kind='charge'),count(*) FILTER (WHERE kind='refund'),
          count(*) FILTER (WHERE kind='payout'),(SELECT count(*) FROM stripe_reconciliation_readbacks)
         FROM payment_reconciliation_discrepancies",
    ).fetch_one(&pool).await?;
    assert_eq!(result, (1001, 33, 33, 0));
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}
