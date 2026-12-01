use super::*;
use crate::stripe::transport::{Reply, Transport};
use axum::http::Request;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use time::Duration;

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

#[tokio::test]
async fn pg_matches_and_reports_missing_mismatched_and_unverifiable_records_on_replay() -> TestResult
{
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let root = PgPool::connect(&url).await?;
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
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let end: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    let window = Window {
        start: end - Duration::days(3),
        end,
    };
    fixture(&pool, window).await?;
    let mock = Arc::new(StripeMock::default());
    let job = Reconciliation(StripeProvider {
        pool: pool.clone(),
        environment: ENVIRONMENT.into(),
        merchant: Some(MERCHANT.into()),
        live: false,
        origin: "https://example.test".into(),
        key: "sk_test_fixture".into(),
        webhook_secret: "whsec_fixture".into(),
        transport: mock.clone(),
    });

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

#[derive(Default)]
struct LargeStripeMock {
    interrupt: AtomicBool,
    first_charge_page_calls: AtomicUsize,
    interrupt_statement: AtomicBool,
}

impl Transport for LargeStripeMock {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            assert_eq!(request.method(), "GET");
            let query: BTreeMap<_, _> =
                form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes()).collect();
            let page = |prefix, total, entry: &dyn Fn(usize) -> Value| -> Result<Value, Error> {
                let start = query
                    .get("starting_after")
                    .map(|cursor| {
                        cursor
                            .strip_prefix(prefix)
                            .ok_or(Error::InvalidInput)
                            .and_then(|number| {
                                number.parse::<usize>().map_err(|_| Error::InvalidInput)
                            })
                            .map(|number| number + 1)
                    })
                    .transpose()?
                    .unwrap_or(0);
                let limit = query["limit"]
                    .parse::<usize>()
                    .map_err(|_| Error::InvalidInput)?;
                let end = (start + limit).min(total);
                Ok(
                    json!({ "data": (start..end).map(entry).collect::<Vec<_>>(), "has_more": end < total }),
                )
            };
            let path = request.uri().path();
            let reply = match path {
                "/v1/account" => json!({"id": MERCHANT}),
                "/v1/charges" => {
                    if !query.contains_key("starting_after") {
                        self.first_charge_page_calls.fetch_add(1, Ordering::Relaxed);
                    }
                    if query
                        .get("starting_after")
                        .is_some_and(|cursor| cursor == "ch_bulk0999")
                        && self.interrupt.swap(false, Ordering::Relaxed)
                    {
                        return Err(Error::Unavailable);
                    }
                    page("ch_bulk", 1001, &|i| charge(&format!("bulk{i:04}"), 499, 0))?
                }
                "/v1/refunds" => page("re_bulk", 34, &|i| {
                    json!({
                        "id": format!("re_bulk{i:04}"), "charge": format!("ch_old{i:04}"), "status":"succeeded"
                    })
                })?,
                "/v1/disputes" => json!({"data": [], "has_more": false}),
                "/v1/payouts" => page("po_bulk", 34, &|i| {
                    json!({
                        "id": format!("po_bulk{i:04}"), "amount": 1000, "currency": "pln", "status": "paid",
                        "livemode": false, "automatic": i == 0, "reconciliation_status": "completed",
                        "balance_transaction": "txn_payout",
                    })
                })?,
                "/v1/balance_transactions" => {
                    assert_eq!(query["payout"], "po_bulk0000");
                    if query
                        .get("starting_after")
                        .is_some_and(|cursor| cursor == "txn_line0999")
                        && self.interrupt_statement.swap(false, Ordering::Relaxed)
                    {
                        return Err(Error::Unavailable);
                    }
                    page("txn_line", 1001, &|i| {
                        json!({
                            "id": format!("txn_line{i:04}"), "amount": 1, "fee": 0, "net": 1, "currency": "pln"
                        })
                    })?
                }
                path if path.starts_with("/v1/charges/ch_old") => {
                    charge(path.trim_start_matches("/v1/charges/ch_"), 499, 10)
                }
                path if path.starts_with("/v1/charges/ch_missing") => return Err(Error::NotFound),
                _ => return Err(Error::InvalidInput),
            };
            serde_json::to_vec(&reply).map_err(|_| Error::Unavailable)
        })
    }
}

#[tokio::test]
async fn pg_reconciliation_resumes_large_provider_and_local_batches_after_restart() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("stripe_volume_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    // Start at the predecessor schema with a completed older window.
    let previous = oteryn_db::MIGRATOR
        .iter()
        .rfind(|m| m.version < 20261215001230)
        .ok_or("missing predecessor migration")?
        .version;
    oteryn_db::MIGRATOR.run_to(previous, &pool).await?;
    let historical: Uuid = sqlx::query_scalar(
        "INSERT INTO payment_reconciliation_runs(environment,merchant,window_start,window_end)
         VALUES($1,$2,now()-interval '4 days',now()-interval '1 day') RETURNING id",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .fetch_one(&pool)
    .await?;
    for i in 0..34 {
        sqlx::query(
            "WITH payer AS (
                  INSERT INTO accounts(id,email,password_hash,status,locale)
                  VALUES(uuidv7(),$1,'fixture','active','en') RETURNING id
             ), quote AS (
                  INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
                  SELECT uuidv7(),id,uuidv7(),100,499,'PLN',2,$2,now() FROM payer
                  RETURNING id,payer_account_id,package_id
             ), purchase AS (
                  INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,
                       currency,exponent,environment,payment_intent_id,state,code)
                  SELECT uuidv7(),payer_account_id,uuidv7(),id,package_id,100,499,'PLN',2,$2,uuidv7(),'processing','fixture' FROM quote
                  RETURNING id
             ), checkout AS (
                  INSERT INTO stripe_checkouts(order_id) SELECT id FROM purchase
             ), request AS (
                  INSERT INTO stripe_checkout_requests(order_id,environment,merchant,request_key,minor_units,currency,request_body)
                  SELECT id,$2,$3,uuidv7(),499,'PLN','fixture' FROM purchase
             )
             INSERT INTO stripe_capture_evidence
                  (order_id,environment,merchant,capture_id,payment_intent,captured_at,method,market,authentication,minor_units,currency)
             SELECT id,$2,$3,$4,$5,now()-interval '3 hours','card','PL','fixture',499,'PLN' FROM purchase",
        )
        .bind(format!("volume-{i}@example.test")).bind(ENVIRONMENT).bind(MERCHANT)
        .bind(format!("ch_missing{i:04}")).bind(format!("pi_missing{i:04}"))
        .execute(&pool).await?;
    }
    oteryn_db::migrate(&pool).await?;
    let remote = Arc::new(LargeStripeMock::default());
    remote.interrupt.store(true, Ordering::Relaxed);
    remote.interrupt_statement.store(true, Ordering::Relaxed);
    let worker = || {
        Reconciliation(StripeProvider {
            pool: pool.clone(),
            environment: ENVIRONMENT.into(),
            merchant: Some(MERCHANT.into()),
            live: false,
            origin: "https://example.test".into(),
            key: "sk_test_fixture".into(),
            webhook_secret: "whsec_fixture".into(),
            transport: remote.clone(),
        })
    };
    assert!(Reconciliation::configured(pool.clone(), |_| None).is_none());
    assert_eq!(worker().clean().await, Err(Error::Unavailable.to_string()));
    let counts: (i64, i64, Option<String>) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM payment_reconciliation_runs),
                (SELECT count(*) FROM stripe_reconciliation_observations),
                (SELECT cursor->>'after' FROM stripe_reconciliation_progress)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(counts, (1, 1000, Some("ch_bulk0999".into())));
    assert_eq!(worker().clean().await, Err(Error::Unavailable.to_string()));
    let statement: (i64, Option<String>) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM stripe_reconciliation_statement_entries),
                (SELECT cursor->>'statement_after' FROM stripe_reconciliation_progress)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(statement, (1000, Some("txn_line0999".into())));
    worker().clean().await?;
    assert_eq!(remote.first_charge_page_calls.load(Ordering::Relaxed), 1);
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT reason,count(*) FROM payment_reconciliation_discrepancies GROUP BY reason ORDER BY reason",
    ).fetch_all(&pool).await?;
    assert_eq!(
        rows,
        [
            ("amount_mismatch".into(), 1),
            ("missing_local".into(), 1035),
            ("missing_provider".into(), 34),
            ("payout_unverifiable".into(), 33)
        ]
    );
    let state: (i64, i64, i64, String) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM payment_reconciliation_runs),
                (SELECT count(*) FROM stripe_reconciliation_progress),
                (SELECT count(*) FROM wallet_operations),
                (SELECT provider_evidence->'statement'->>'net' FROM payment_reconciliation_discrepancies WHERE reference='po_bulk0000')",
    ).fetch_one(&pool).await?;
    assert_eq!(state, (2, 0, 0, "1001".into()));
    let historical_preserved: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM payment_reconciliation_runs WHERE id=$1)")
            .bind(historical)
            .fetch_one(&pool)
            .await?;
    assert!(historical_preserved);
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}
