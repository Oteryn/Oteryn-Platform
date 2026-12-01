use super::*;
use crate::stripe::transport::{Reply, Transport};
use axum::http::Request;
use oteryn_db::outbox::Cleanup;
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
    fail_verification: AtomicBool,
    transition_at: Option<i64>,
    late_settled: AtomicBool,
    wrong_refund_binding: AtomicBool,
    oversized_continuation: bool,
    require_single: bool,
    prevented: AtomicBool,
    late_dispute: bool,
    unavailable: AtomicBool,
    fail_charge_continuation: AtomicBool,
    refuse_charge_restart: AtomicBool,
    charge_count: usize,
    gap_capture_at: Option<i64>,
    repeat_page: bool,
    late_created_at: Option<i64>,
    late_terminal: AtomicBool,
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
                "/v1/account" if self.fail_verification.load(Ordering::Relaxed) => {
                    return Err(Error::Unavailable);
                }
                "/v1/account" => {
                    json!({"id": if self.bad_merchant.load(Ordering::Relaxed) { "acct_other" } else { MERCHANT }})
                }
                "/v1/charges" => {
                    assert!(
                        query.contains_key("created[gte]") && query.contains_key("created[lt]")
                    );
                    let continued = query.contains_key("starting_after");
                    let limit = query["limit"]
                        .parse::<usize>()
                        .map_err(|_| Error::InvalidInput)?;
                    if (self.oversized_continuation && continued && limit > 12)
                        || self.require_single
                    {
                        return Err(Error::ProviderResponseTooLarge);
                    }
                    if (continued && self.fail_charge_continuation.load(Ordering::Relaxed))
                        || (!continued && self.refuse_charge_restart.load(Ordering::Relaxed))
                    {
                        return Err(Error::Unavailable);
                    }
                    if let Some(captured_at) = self.gap_capture_at {
                        let first: i64 = query["created[gte]"]
                            .parse()
                            .map_err(|_| Error::InvalidInput)?;
                        let end: i64 = query["created[lt]"]
                            .parse()
                            .map_err(|_| Error::InvalidInput)?;
                        list(if (first..end).contains(&captured_at) {
                            vec![charge("outage_capture", 499, 0)]
                        } else {
                            vec![]
                        })
                    } else if self.charge_count > 0 {
                        let offset = if let Some(cursor) = query.get("starting_after") {
                            cursor
                                .strip_prefix("ch_bulk_")
                                .and_then(|id| id.parse::<usize>().ok())
                                .ok_or(Error::InvalidInput)?
                                + 1
                        } else {
                            0
                        };
                        let start = if self.repeat_page { 0 } else { offset };
                        let end = (start + limit).min(self.charge_count);
                        let rows: Vec<_> = (start..end)
                            .map(|i| charge(&format!("bulk_{i}"), 499, 0))
                            .collect();
                        json!({"data":rows,"has_more":end < self.charge_count})
                    } else if query.contains_key("starting_after") {
                        assert_eq!(query["starting_after"], "ch_mismatch");
                        list(vec![charge("orphan", 499, 0)])
                    } else {
                        json!({"data":[charge("match", 499, 0), charge("mismatch", 699, 0)], "has_more":true})
                    }
                }
                "/v1/refunds" | "/v1/disputes" if self.transition_at.is_some() => {
                    assert!(query.contains_key("created[gte]"));
                    let start = query["created[gte]"]
                        .parse::<i64>()
                        .map_err(|_| Error::InvalidInput)?;
                    list(if Some(start) == self.transition_at {
                        if request.uri().path() == "/v1/refunds" {
                            vec![json!({"id":"re_late","charge":"ch_older","status":"pending"})]
                        } else {
                            vec![
                                json!({"id":"dp_match","charge":"ch_match","amount":499,
                                    "currency":"pln","status":"needs_response","livemode":false}),
                                json!({"id":"dp_pending","charge":"ch_mismatch","amount":499,
                                    "currency":"pln","status":"lost","livemode":false}),
                            ]
                        }
                    } else {
                        vec![]
                    })
                }
                "/v1/refunds/re_late" if self.transition_at.is_some() => json!({
                    "id":"re_late","status":"succeeded",
                    "charge":if self.wrong_refund_binding.load(Ordering::Relaxed) {
                        "ch_wrong"
                    } else {
                        "ch_older"
                    }
                }),
                "/v1/disputes/dp_match" if self.transition_at.is_some() => json!({
                    "id":"dp_match","charge":"ch_match","amount":499,
                    "currency":"pln","status":"lost","livemode":false
                }),
                "/v1/charges/ch_mismatch" => charge("mismatch", 499, 0),
                "/v1/payouts" if self.transition_at.is_some() => list(vec![]),
                "/v1/charges/ch_older" if self.transition_at.is_some() => charge(
                    "older",
                    499,
                    if self.late_settled.load(Ordering::Relaxed) {
                        250
                    } else {
                        200
                    },
                ),
                "/v1/refunds" if self.unavailable.load(Ordering::Relaxed) => {
                    return Err(Error::Unavailable);
                }
                "/v1/refunds" if self.late_created_at.is_some() => {
                    let start = query["created[gte]"]
                        .parse::<i64>()
                        .map_err(|_| Error::InvalidInput)?;
                    let end = query["created[lt]"]
                        .parse::<i64>()
                        .map_err(|_| Error::InvalidInput)?;
                    list(
                        if self
                            .late_created_at
                            .is_some_and(|created| (start..end).contains(&created))
                        {
                            vec![json!({"id":"re_late","charge":"ch_match","status":"pending"})]
                        } else {
                            vec![]
                        },
                    )
                }
                "/v1/refunds/re_late" if self.late_created_at.is_some() => json!({
                    "id":"re_late","charge":"ch_match","status":
                        if self.late_terminal.load(Ordering::Relaxed) { "succeeded" } else { "pending" }
                }),
                "/v1/charges/ch_match" if self.late_created_at.is_some() => {
                    charge("match", 499, 126)
                }
                "/v1/charges/ch_match" => charge("match", 499, 0),
                "/v1/disputes/dp_match" if self.late_created_at.is_some() => json!({
                    "id":"dp_match","charge":"ch_match","amount":499,"currency":"pln",
                    "status":if self.late_terminal.load(Ordering::Relaxed) { "lost" } else { "needs_response" },
                    "livemode":false
                }),
                "/v1/disputes/dp_pending" if self.late_created_at.is_some() => json!({
                    "id":"dp_pending","charge":"ch_mismatch","amount":499,"currency":"pln",
                    "status":"lost","livemode":false
                }),
                "/v1/disputes" if self.late_created_at.is_some() => list(vec![]),
                "/v1/refunds" => list(vec![
                    json!({"id":"re_match","charge":"ch_older","status":"succeeded"}),
                ]),
                "/v1/charges/ch_missing" => return Err(Error::NotFound),
                "/v1/charges/ch_older" => charge("older", 499, 200),
                "/v1/disputes" if self.late_dispute => list(vec![]),
                "/v1/disputes/dp_match" if self.late_dispute => json!({
                    "id":"dp_match","charge":"ch_match","amount":499,"currency":"pln",
                    "status":"lost","livemode":false,
                }),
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
            if name == "mismatch" {
                // The older state arrived in the same provider second and
                // has an event ID that sorts after the terminal revision.
                sqlx::query(
                    "INSERT INTO stripe_verified_events(environment,merchant,event_id,kind,body_sha256)
                     VALUES ($1,$2,'evt_z_open','charge.dispute.updated',decode(repeat('00',32),'hex'))",
                )
                .bind(ENVIRONMENT).bind(MERCHANT).execute(pool).await?;
                sqlx::query(
                    "INSERT INTO stripe_dispute_revisions (environment,merchant,event_id,dispute_id,
                        order_id,payer,capture_id,provider_time,status,reason,minor_units,currency)
                     VALUES ($1,$2,'evt_z_open',$3,$4,$5,'ch_mismatch',$6,'open','fixture',499,'PLN')",
                )
                .bind(ENVIRONMENT).bind(MERCHANT).bind(dispute).bind(order).bind(payer).bind(date)
                .execute(pool).await?;
            }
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

async fn reconciliation_database() -> TestResult<(PgPool, PgPool, String)> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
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
    Ok((root, pool, schema))
}

#[tokio::test]
async fn pg_matches_and_reports_missing_mismatched_and_unverifiable_records_on_replay() -> TestResult
{
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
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

    let interrupted = Window {
        start: window.start + Duration::hours(3),
        end: window.end + Duration::hours(3),
    };
    mock.fail_charge_continuation.store(true, Ordering::Relaxed);
    assert!(matches!(
        job.scan(interrupted).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM payment_reconciliation_runs")
            .fetch_one(&pool)
            .await?,
        3
    );
    mock.fail_charge_continuation
        .store(false, Ordering::Relaxed);
    mock.refuse_charge_restart.store(true, Ordering::Relaxed);
    job.run().await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM payment_reconciliation_runs")
            .fetch_one(&pool)
            .await?,
        4
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stripe_reconciliation_pages")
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

#[tokio::test]
async fn reconciliation_reads_past_twenty_pages_and_refuses_a_repeated_cursor() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let mut provider = StripeProvider {
        pool,
        environment: ENVIRONMENT.into(),
        merchant: Some(MERCHANT.into()),
        live: false,
        origin: "https://example.test".into(),
        key: "sk_test_fixture".into(),
        webhook_secret: "whsec_fixture".into(),
        transport: Arc::new(StripeMock {
            charge_count: 1001,
            ..StripeMock::default()
        }),
    };
    let end = OffsetDateTime::UNIX_EPOCH + Duration::days(4);
    let window = Window {
        start: end - Duration::days(3),
        end,
    };
    let records = provider.list_facts(window, None).await?.facts;
    assert_eq!(records.keys().filter(|key| key.0 == "charge").count(), 1001);
    assert!(records.contains_key(&("charge", "ch_bulk_1000".into())));
    provider.transport = Arc::new(StripeMock {
        charge_count: 1001,
        repeat_page: true,
        ..StripeMock::default()
    });
    assert!(matches!(
        provider.list_facts(window, None).await,
        Err(Error::Unavailable)
    ));
    Ok(())
}

#[tokio::test]
async fn postgres_round_two_reconciliation_bridges_outage_from_completed_window() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let end: OffsetDateTime =
        sqlx::query_scalar("SELECT date_trunc('hour',clock_timestamp(),'UTC') - interval '5 days'")
            .fetch_one(&pool)
            .await?;
    sqlx::query(
        "INSERT INTO payment_reconciliation_runs(environment,merchant,window_start,window_end)
         VALUES ($1,$2,$3,$4),
                ($1,'acct_other',$3 + interval '4 days',$4 + interval '4 days')",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .bind(end - Duration::days(3))
    .bind(end)
    .execute(&pool)
    .await?;
    let job = Reconciliation(StripeProvider {
        pool: pool.clone(),
        environment: ENVIRONMENT.into(),
        merchant: Some(MERCHANT.into()),
        live: false,
        origin: "https://example.test".into(),
        key: "sk_test_fixture".into(),
        webhook_secret: "whsec_fixture".into(),
        transport: Arc::new(StripeMock {
            gap_capture_at: Some((end + Duration::days(1)).unix_timestamp()),
            ..StripeMock::default()
        }),
    });

    job.run().await?;
    let bridged: (OffsetDateTime, OffsetDateTime, String) = sqlx::query_as(
        "SELECT run.window_start,run.window_end,d.reason
         FROM payment_reconciliation_discrepancies d JOIN payment_reconciliation_runs run
             ON run.id=d.first_run_id WHERE d.reference='ch_outage_capture' AND d.merchant=$1",
    )
    .bind(MERCHANT)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        bridged,
        (end, end + Duration::days(3), "missing_local".into())
    );
    job.run().await?;
    let following: (OffsetDateTime, OffsetDateTime) = sqlx::query_as(
        "SELECT window_start,window_end FROM payment_reconciliation_runs
         WHERE environment=$1 AND merchant=$2 ORDER BY window_end DESC LIMIT 1",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .fetch_one(&pool)
    .await?;
    assert!(following.0 <= bridged.1 && following.1 > bridged.1);
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_round_three_reconciliation_rechecks_old_open_disputes_and_pending_refunds()
-> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let end: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    let old = Window {
        start: end - Duration::days(17),
        end: end - Duration::days(14),
    };
    fixture(&pool, old).await?;
    let mock = Arc::new(StripeMock {
        late_created_at: Some((old.end - Duration::hours(2)).unix_timestamp()),
        ..StripeMock::default()
    });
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
    job.scan(old).await?;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM stripe_reconciliation_pending_refunds")
            .fetch_one(&pool)
            .await?;
    assert_eq!(count, 1);
    let late_findings = || {
        sqlx::query_as::<_, (String, String)>(
            "SELECT reference,reason FROM payment_reconciliation_discrepancies
         WHERE (kind, reference) IN (('dispute','dp_match'),('refund','ch_match'))
         ORDER BY reference",
        )
        .fetch_all(&pool)
    };
    assert!(late_findings().await?.is_empty());
    mock.late_terminal.store(true, Ordering::Relaxed);
    job.scan(Window {
        start: end - Duration::days(3),
        end,
    })
    .await?;
    assert_eq!(
        late_findings().await?,
        [
            ("ch_match".into(), "missing_local".into()),
            ("dp_match".into(), "status_mismatch".into()),
        ]
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM stripe_reconciliation_pending_refunds")
            .fetch_one(&pool)
            .await?;
    assert_eq!(count, 0);
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

#[tokio::test]
async fn round_three_reconciliation_reduces_oversized_pages_without_skipping_the_cursor()
-> TestResult {
    let mut provider = mock_provider(
        PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?,
        Arc::new(StripeMock {
            charge_count: 83,
            oversized_continuation: true,
            ..StripeMock::default()
        }),
    );
    let window = Window {
        start: OffsetDateTime::UNIX_EPOCH,
        end: OffsetDateTime::UNIX_EPOCH + Duration::days(3),
    };
    let facts = provider.list_facts(window, None).await?.facts;
    for i in 0..83 {
        assert!(facts.contains_key(&("charge", format!("ch_bulk_{i}"))));
    }
    assert_eq!(facts.keys().filter(|key| key.0 == "charge").count(), 83);
    provider.transport = Arc::new(StripeMock {
        require_single: true,
        ..StripeMock::default()
    });
    assert!(matches!(
        provider.list_facts(window, None).await,
        Err(Error::Unavailable)
    ));
    Ok(())
}

#[tokio::test]
async fn postgres_round_three_reconciliation_resumes_before_first_provider_page() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let original: OffsetDateTime =
        sqlx::query_scalar("SELECT date_trunc('hour',clock_timestamp(),'UTC') - interval '7 days'")
            .fetch_one(&pool)
            .await?;
    let remote = Arc::new(StripeMock {
        fail_verification: AtomicBool::new(true),
        gap_capture_at: Some((original + Duration::hours(1)).unix_timestamp()),
        ..StripeMock::default()
    });
    let job = Reconciliation(mock_provider(pool.clone(), remote.clone()));
    assert!(matches!(
        job.scan(Window {
            start: original,
            end: original + Duration::days(3)
        })
        .await,
        Err(Error::Unavailable)
    ));
    assert_eq!(remote.calls.load(Ordering::Relaxed), 1);
    remote.fail_verification.store(false, Ordering::Relaxed);
    job.run().await?;
    let start: OffsetDateTime = sqlx::query_scalar(
        "SELECT r.window_start FROM payment_reconciliation_runs r
         JOIN payment_reconciliation_discrepancies d ON d.first_run_id=r.id
         WHERE d.reference='ch_outage_capture' AND d.reason='missing_local'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(start, original);
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_round_three_reconciliation_revisits_old_open_disputes_and_pending_refunds()
-> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let first = Window {
        start: OffsetDateTime::UNIX_EPOCH + Duration::days(60),
        end: OffsetDateTime::UNIX_EPOCH + Duration::days(63),
    };
    let later = Window {
        start: first.start + Duration::days(7),
        end: first.end + Duration::days(7),
    };
    fixture(&pool, first).await?;
    let remote = Arc::new(StripeMock {
        transition_at: Some(first.start.unix_timestamp()),
        ..StripeMock::default()
    });
    let job = Reconciliation(mock_provider(pool.clone(), remote.clone()));
    job.scan(first).await?;
    remote.late_settled.store(true, Ordering::Relaxed);
    remote.wrong_refund_binding.store(true, Ordering::Relaxed);
    assert!(matches!(job.scan(later).await, Err(Error::Unavailable)));
    remote.wrong_refund_binding.store(false, Ordering::Relaxed);
    job.scan(later).await?;
    let results: Vec<(String, String)> = sqlx::query_as(
        "SELECT d.reference,d.reason FROM payment_reconciliation_discrepancies d
         JOIN payment_reconciliation_runs r ON r.id=d.first_run_id WHERE r.window_start=$1
         ORDER BY d.reference",
    )
    .bind(later.start)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        results,
        [
            ("ch_older".into(), "amount_mismatch".into()),
            ("dp_match".into(), "status_mismatch".into()),
        ],
    );
    let pending: i64 =
        sqlx::query_scalar("SELECT count(*) FROM stripe_reconciliation_pending_refunds")
            .fetch_one(&pool)
            .await?;
    assert_eq!(pending, 0);
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

struct BacklogTransport {
    reads: AtomicUsize,
    bad_binding: bool,
}

impl Transport for BacklogTransport {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            assert_eq!(request.method(), "GET");
            assert!(request.body().is_empty());
            let path = request.uri().path();
            let reply = match path {
                "/v1/account" => json!({"id": MERCHANT}),
                "/v1/charges" | "/v1/refunds" | "/v1/disputes" | "/v1/payouts" => {
                    json!({"data": [], "has_more": false})
                }
                _ => {
                    // Each worker has time for two object reads. Simulate its
                    // deadline while the next request is still in flight.
                    if self.reads.fetch_add(1, Ordering::Relaxed) >= 2 {
                        return std::future::pending().await;
                    }
                    if let Some(id) = path.strip_prefix("/v1/refunds/re_") {
                        let capture = if self.bad_binding && id == "backlog_2" {
                            "wrong"
                        } else {
                            id
                        };
                        json!({"id": format!("re_{id}"), "charge": format!("ch_{capture}"),
                               "status": "succeeded"})
                    } else if let Some(id) = path.strip_prefix("/v1/charges/ch_") {
                        charge(id, 499, 250)
                    } else {
                        return Err(Error::InvalidInput);
                    }
                }
            };
            serde_json::to_vec(&reply).map_err(|_| Error::Unavailable)
        })
    }
}

#[tokio::test]
async fn postgres_pending_refund_backlog_resumes_worker_after_deadline() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    // A completed old window left pending refunds whose creation dates are no
    // longer in the list window. Use the existing rows and schema as-is.
    let start = OffsetDateTime::UNIX_EPOCH + Duration::days(60);
    sqlx::query(
        "INSERT INTO payment_reconciliation_runs(environment,merchant,window_start,window_end)
         VALUES ($1,$2,$3,$4)",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .bind(start - Duration::days(3))
    .bind(start)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO stripe_reconciliation_pending_refunds(environment,merchant,refund_id,capture_id)
         SELECT $1,$2,'re_backlog_' || n,'ch_backlog_' || n FROM generate_series(0,3) AS n",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .execute(&pool)
    .await?;
    // An ordinary charge lookup can predate the pending refund refresh.
    sqlx::query(
        "INSERT INTO stripe_reconciliation_pages(environment,merchant,window_start,resource,page)
         VALUES ($1,$2,$3,'lookup:refund:ch_backlog_0',$4)",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .bind(start)
    .bind(json!({"fact": {"amount": 125, "currency": "PLN"}, "statement": null}))
    .execute(&pool)
    .await?;

    let worker = |pool: &PgPool, bad_binding| {
        Reconciliation(mock_provider(
            pool.clone(),
            Arc::new(BacklogTransport {
                reads: AtomicUsize::new(0),
                bad_binding,
            }),
        ))
    };
    let deadline = std::time::Duration::from_secs(1);
    assert!(
        tokio::time::timeout(deadline, worker(&pool, false).clean())
            .await
            .is_err()
    );
    let restarted_pool = pool
        .options()
        .clone()
        .connect_with((*pool.connect_options()).clone())
        .await?;
    pool.close().await;
    let pool = restarted_pool;
    assert_eq!(
        tokio::time::timeout(deadline, worker(&pool, true).clean()).await?,
        Err(Error::Unavailable.to_string())
    );
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(deadline, worker(&pool, false).clean())
                .await
                .is_err()
        );
    }
    let pending = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stripe_reconciliation_pending_refunds")
            .fetch_one(&pool)
    };
    assert_eq!(pending().await?, 4);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM payment_reconciliation_discrepancies")
            .fetch_one(&pool)
            .await?,
        0
    );

    tokio::time::timeout(deadline, worker(&pool, false).clean())
        .await?
        .map_err(std::io::Error::other)?;
    let window = Window {
        start,
        end: start + Duration::days(3),
    };
    let replay = Arc::new(StripeMock {
        bad_merchant: AtomicBool::new(true),
        ..StripeMock::default()
    });
    Reconciliation(mock_provider(pool.clone(), replay.clone()))
        .scan(window)
        .await?;
    assert_eq!(replay.calls.load(Ordering::Relaxed), 0);
    assert_eq!(pending().await?, 0);
    let findings: Vec<(String, i64)> = sqlx::query_as(
        "SELECT d.reference,(d.provider_evidence->'fact'->>'amount')::bigint
         FROM payment_reconciliation_discrepancies d
         JOIN payment_reconciliation_runs r ON r.id=d.first_run_id
         WHERE r.window_start=$1 AND d.kind='refund' AND d.reason='missing_local'
         ORDER BY d.reference",
    )
    .bind(start)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        findings,
        (0..4)
            .map(|n| (format!("ch_backlog_{n}"), 250))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stripe_reconciliation_pages")
            .fetch_one(&pool)
            .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE action='stripe.payment_reconciliation.completed'",
        )
        .fetch_one(&pool)
        .await?,
        1
    );
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_reconciliation_revisits_old_open_dispute_by_id() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let now = OffsetDateTime::now_utc();
    fixture(
        &pool,
        Window {
            start: now - Duration::days(33),
            end: now - Duration::days(30),
        },
    )
    .await?;
    let mock = Arc::new(StripeMock {
        late_dispute: true,
        ..StripeMock::default()
    });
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
    let window = Window {
        start: now - Duration::days(3),
        end: now,
    };
    let discrepancy = || {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT reason,local_evidence->'fact'->>'status',provider_evidence->'fact'->>'status'
         FROM payment_reconciliation_discrepancies WHERE reference='dp_match'",
        )
        .fetch_optional(&pool)
    };
    mock.bad_merchant.store(true, Ordering::Relaxed);
    assert!(matches!(job.scan(window).await, Err(Error::InvalidInput)));
    assert!(discrepancy().await?.is_none());
    mock.bad_merchant.store(false, Ordering::Relaxed);
    job.scan(window).await?;
    assert_eq!(
        discrepancy().await?,
        Some(("status_mismatch".into(), "open".into(), "lost".into()))
    );
    job.scan(window).await?;
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

fn pending_payout() -> Value {
    json!({
        "id": "po_resumed", "livemode": false, "amount": 490, "currency": "pln",
        "status": "paid", "automatic": true, "reconciliation_status": "in_progress",
        "balance_transaction": "txn_payout"
    })
}

#[derive(Default)]
struct PayoutTransport {
    stop_at_continuation: Option<Arc<tokio::sync::Notify>>,
    detail_barrier: Option<tokio::sync::Barrier>,
    resume: bool,
    detail: Option<Value>,
    list_reads: AtomicUsize,
    statement_reads: AtomicUsize,
}

impl Transport for PayoutTransport {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            assert_eq!(request.method(), "GET");
            assert!(request.body().is_empty());
            assert!(request.headers()["authorization"].is_sensitive());
            let query: BTreeMap<_, _> =
                form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes()).collect();
            let empty = json!({"data": [], "has_more": false});
            let reply = match request.uri().path() {
                "/v1/account" => json!({"id": MERCHANT}),
                "/v1/charges" | "/v1/refunds" | "/v1/disputes" => empty,
                "/v1/payouts" if query.contains_key("starting_after") => {
                    assert_eq!(query["starting_after"], "po_resumed");
                    if let Some(stopped) = &self.stop_at_continuation {
                        stopped.notify_one();
                        return std::future::pending().await;
                    }
                    empty
                }
                "/v1/payouts" => {
                    assert!(!self.resume, "worker must reuse the saved payout page");
                    assert_eq!(query["status"], "paid");
                    self.list_reads.fetch_add(1, Ordering::Relaxed);
                    json!({"data": [pending_payout()], "has_more": self.stop_at_continuation.is_some()})
                }
                "/v1/payouts/po_resumed" => {
                    if let Some(barrier) = &self.detail_barrier {
                        barrier.wait().await;
                    }
                    self.detail.clone().ok_or(Error::NotFound)?
                }
                "/v1/balance_transactions" => {
                    assert_eq!(query["payout"], "po_resumed");
                    self.statement_reads.fetch_add(1, Ordering::Relaxed);
                    json!({"data": [
                        {"id": "txn_capture", "amount": 499, "fee": 9, "net": 490, "currency": "pln"},
                        {"id": "txn_payout", "amount": -490, "fee": 0, "net": -490, "currency": "pln"}
                    ], "has_more": false})
                }
                _ => return Err(Error::InvalidInput),
            };
            serde_json::to_vec(&reply).map_err(|_| Error::Unavailable)
        })
    }
}

#[tokio::test]
async fn postgres_reconciliation_resumes_payout_with_completed_statement() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let stopped = Arc::new(tokio::sync::Notify::new());
    let first = Reconciliation(mock_provider(
        pool.clone(),
        Arc::new(PayoutTransport {
            stop_at_continuation: Some(stopped.clone()),
            ..PayoutTransport::default()
        }),
    ));
    tokio::select! {
        result = first.clean() => panic!("worker finished before payout checkpoint: {result:?}"),
        result = tokio::time::timeout(std::time::Duration::from_secs(5), stopped.notified()) => result?,
    }
    let start: OffsetDateTime = sqlx::query_scalar(
        "SELECT window_start FROM stripe_reconciliation_pages
         WHERE resource LIKE 'payouts?%' AND page->'data'->0->>'reconciliation_status'='in_progress'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM payment_reconciliation_runs")
            .fetch_one(&pool)
            .await?,
        0
    );

    let restarted_pool = pool
        .options()
        .clone()
        .connect_with((*pool.connect_options()).clone())
        .await?;
    pool.close().await;
    let pool = restarted_pool;
    let mut completed = pending_payout();
    completed["reconciliation_status"] = json!("completed");
    let transport = Arc::new(PayoutTransport {
        resume: true,
        detail: Some(completed),
        detail_barrier: Some(tokio::sync::Barrier::new(2)),
        ..PayoutTransport::default()
    });
    let worker = Reconciliation(mock_provider(pool.clone(), transport.clone()));
    let replica = Reconciliation(mock_provider(pool.clone(), transport.clone()));
    let (left, right) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(worker.clean(), replica.clean())
    })
    .await?;
    left.map_err(std::io::Error::other)?;
    right.map_err(std::io::Error::other)?;
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM payment_reconciliation_runs WHERE window_start=$1),
                (SELECT count(*) FROM payment_reconciliation_discrepancies),
                (SELECT count(*) FROM audit_log
                 WHERE action='stripe.payment_reconciliation.completed'
                   AND after @> '{\"provider_records\":1,\"discrepancies\":0}')",
    )
    .bind(start)
    .fetch_one(&pool)
    .await?;
    assert_eq!(counts, (1, 0, 1));
    let statement_reads = transport.statement_reads.load(Ordering::Relaxed);
    assert!(statement_reads > 0);

    worker
        .scan(Window {
            start,
            end: start + Duration::days(3),
        })
        .await?;
    assert_eq!(
        transport.statement_reads.load(Ordering::Relaxed),
        statement_reads
    );
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_reconciliation_refuses_invalid_payout_refresh_and_reports_still_pending()
-> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let worker = |detail| {
        Reconciliation(mock_provider(
            pool.clone(),
            Arc::new(PayoutTransport {
                detail,
                ..PayoutTransport::default()
            }),
        ))
    };
    for (field, value) in [
        ("id", json!("po_other")),
        ("livemode", json!(true)),
        ("status", json!("failed")),
        ("automatic", json!(false)),
        ("reconciliation_status", json!("unknown")),
    ] {
        let mut wrong = pending_payout();
        wrong[field] = value;
        assert_eq!(
            worker(Some(wrong)).clean().await,
            Err(Error::Unavailable.to_string())
        );
    }
    assert_eq!(
        worker(None).clean().await,
        Err(Error::Unavailable.to_string())
    );
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM payment_reconciliation_runs),
                (SELECT count(*) FROM payment_reconciliation_discrepancies)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(counts, (0, 0));

    sqlx::query(
        "UPDATE stripe_reconciliation_pages SET observed_at=clock_timestamp()-interval '7 hours'
         WHERE resource LIKE 'payouts?%'",
    )
    .execute(&pool)
    .await?;
    let transport = Arc::new(PayoutTransport {
        detail: Some(pending_payout()),
        ..PayoutTransport::default()
    });
    Reconciliation(mock_provider(pool.clone(), transport.clone()))
        .clean()
        .await
        .map_err(std::io::Error::other)?;
    assert_eq!(transport.list_reads.load(Ordering::Relaxed), 1);
    assert_eq!(transport.statement_reads.load(Ordering::Relaxed), 0);
    let findings: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT reference,reason,provider_evidence->'fact'->>'status'
         FROM payment_reconciliation_discrepancies",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        findings,
        [(
            "po_resumed".into(),
            "payout_unverifiable".into(),
            "in_progress".into()
        )]
    );
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

fn mock_provider(pool: PgPool, transport: Arc<impl Transport + 'static>) -> StripeProvider {
    StripeProvider {
        pool,
        environment: ENVIRONMENT.into(),
        merchant: Some(MERCHANT.into()),
        live: false,
        origin: "https://example.test".into(),
        key: "sk_test_fixture".into(),
        webhook_secret: "whsec_fixture".into(),
        transport,
    }
}
