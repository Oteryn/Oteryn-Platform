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

fn payout(id: &str, amount: i64, automatic: bool, status: &str, transaction: &str) -> Value {
    json!({"id":id,"amount":amount,"currency":"pln","status":"paid","livemode":false,
           "automatic":automatic,"reconciliation_status":status,"balance_transaction":transaction})
}

impl StripeMock {
    fn match_dispute(&self) -> Value {
        json!({"id":"dp_match","charge":"ch_match","amount":499,"currency":"pln",
               "status":if self.prevented.load(Ordering::Relaxed) { "prevented" } else { "needs_response" },
               "livemode":false})
    }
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
                "/v1/charges/ch_mismatch" => charge(
                    "mismatch",
                    if self.transition_at.is_some() {
                        499
                    } else {
                        699
                    },
                    0,
                ),
                "/v1/charges/ch_orphan" => charge("orphan", 499, 0),
                "/v1/charges/ch_outage_capture" => charge("outage_capture", 499, 0),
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
                    self.match_dispute(),
                    json!({
                        "id":"dp_pending","charge":"ch_mismatch","amount":499,"currency":"pln","status":"lost","livemode":false,
                    }),
                ]),
                "/v1/disputes/dp_match" => self.match_dispute(),
                "/v1/disputes/dp_pending" => json!({
                    "id":"dp_pending","charge":"ch_mismatch","amount":499,"currency":"pln","status":"lost","livemode":false,
                }),
                "/v1/payouts" => {
                    assert_eq!(query["status"], "paid");
                    assert!(
                        query.contains_key("arrival_date[gte]")
                            && query.contains_key("arrival_date[lt]")
                    );
                    list(vec![
                        json!({"id":"po_match","amount":490,"currency":"pln","status":"paid","livemode":false,
                            "automatic":true,"reconciliation_status":"completed","balance_transaction":"txn_automatic"}),
                        payout("po_mismatch", 492, true, "completed", "txn_other"),
                        payout("po_manual", 100, false, "not_applicable", "txn_manual"),
                    ])
                }
                "/v1/payouts/po_mismatch" => {
                    payout("po_mismatch", 492, true, "completed", "txn_other")
                }
                "/v1/payouts/po_manual" => {
                    payout("po_manual", 100, false, "not_applicable", "txn_manual")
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

#[derive(Clone)]
enum ReplyBody {
    Json(Value),
    TooLarge,
    Missing,
    Wait,
    AdvanceRefund(PgPool, OffsetDateTime, Value),
}

#[derive(Default)]
struct RestartTransport {
    responses: BTreeMap<String, ReplyBody>,
    paths: std::sync::Mutex<Vec<String>>,
}

impl RestartTransport {
    fn paths(&self) -> Result<Vec<String>, Error> {
        self.paths
            .lock()
            .map(|paths| paths.clone())
            .map_err(|_| Error::Unavailable)
    }
}

impl Transport for RestartTransport {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            assert_eq!(request.method(), "GET");
            let path = request.uri().path();
            let selector = request.uri().query().and_then(|query| {
                let pairs: BTreeMap<_, _> = form_urlencoded::parse(query.as_bytes()).collect();
                let limit = pairs.get("limit")?;
                Some(format!(
                    "{path}:{limit}:{}",
                    pairs.get("starting_after").map_or("", |id| id.as_ref())
                ))
            });
            self.paths
                .lock()
                .map_err(|_| Error::Unavailable)?
                .push(selector.clone().unwrap_or_else(|| path.to_owned()));
            let body = selector
                .as_ref()
                .and_then(|key| self.responses.get(key))
                .or_else(|| self.responses.get(path));
            let json = match body {
                Some(ReplyBody::Json(value)) => value.clone(),
                Some(ReplyBody::TooLarge) => return Err(Error::ProviderResponseTooLarge),
                Some(ReplyBody::Missing) => return Err(Error::NotFound),
                Some(ReplyBody::AdvanceRefund(pool, date, value)) => {
                    refund_revision(pool, *date)
                        .await
                        .map_err(|_| Error::Unavailable)?;
                    value.clone()
                }
                Some(ReplyBody::Wait) => return std::future::pending().await,
                None if path == "/v1/account" => json!({"id": MERCHANT}),
                None if matches!(
                    path,
                    "/v1/charges" | "/v1/refunds" | "/v1/disputes" | "/v1/payouts"
                ) =>
                {
                    page(vec![], false)
                }
                None => return Err(Error::InvalidInput),
            };
            serde_json::to_vec(&json).map_err(|_| Error::Unavailable)
        })
    }
}

fn page(data: Vec<Value>, more: bool) -> Value {
    json!({"data": data, "has_more": more})
}

const RESTORED_START_DAY: i64 = 60;

async fn restored_window(pool: &PgPool) -> TestResult<Window> {
    let start = OffsetDateTime::UNIX_EPOCH + Duration::days(RESTORED_START_DAY);
    stage(pool, start, "window", Value::Null).await?;
    Ok(Window {
        start,
        end: start + Duration::days(3),
    })
}

async fn stage(pool: &PgPool, start: OffsetDateTime, key: &str, value: Value) -> TestResult {
    sqlx::query(
        "INSERT INTO stripe_reconciliation_pages(environment,merchant,window_start,resource,page)
         VALUES ($1,$2,$3,$4,$5)",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .bind(start)
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

async fn assert_finished(pool: &PgPool, window: Window, findings: i64) -> TestResult {
    let state: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM payment_reconciliation_runs WHERE window_start=$1),
                (SELECT count(*) FROM stripe_reconciliation_pages WHERE window_start=$1),
                (SELECT count(*) FROM payment_reconciliation_discrepancies),
                (SELECT count(*) FROM audit_log WHERE action='stripe.payment_reconciliation.completed')",
    )
    .bind(window.start)
    .fetch_one(pool)
    .await?;
    assert_eq!(state, (1, 0, findings, 1));
    Ok(())
}

async fn close_db(root: PgPool, pool: PgPool, schema: String) -> TestResult {
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

async fn count_pool_reads(pool: &PgPool) -> TestResult<(PgPool, Arc<AtomicUsize>)> {
    let reads = Arc::new(AtomicUsize::new(0));
    let worker_reads = reads.clone();
    let worker_pool = pool
        .options()
        .clone()
        .before_acquire(move |_, _| {
            let reads = worker_reads.clone();
            Box::pin(async move {
                reads.fetch_add(1, Ordering::Relaxed);
                Ok(true)
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await?;
    Ok((worker_pool, reads))
}

#[tokio::test]
async fn postgres_pending_refund_checkpoint_reads_are_batched() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let window = restored_window(&pool).await?;
    sqlx::query(
        "INSERT INTO stripe_reconciliation_pending_refunds(environment,merchant,refund_id,capture_id)
         SELECT $1,$2,'re_backlog_' || n,'ch_backlog_' || n FROM generate_series(1,4000) AS n",
    )
    .bind(ENVIRONMENT).bind(MERCHANT).execute(&pool).await?;
    sqlx::query(
        "INSERT INTO stripe_reconciliation_pages(environment,merchant,window_start,resource,page)
         SELECT $1,$2,$3,'refresh:pending_refund:re_backlog_' || n || ':ch_backlog_' || n,
                jsonb_build_object('id','re_backlog_' || n,'charge','ch_backlog_' || n,
                                   'status', CASE WHEN n=4000 THEN 'succeeded' ELSE 'pending' END)
         FROM generate_series(1,4000) AS n",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .bind(window.start)
    .execute(&pool)
    .await?;

    let (worker_pool, reads) = count_pool_reads(&pool).await?;
    let remote = Arc::new(RestartTransport {
        responses: [(
            "/v1/charges/ch_backlog_4000".to_owned(),
            ReplyBody::Json(charge("backlog_4000", 499, 250)),
        )]
        .into(),
        ..Default::default()
    });
    Reconciliation(mock_provider(worker_pool.clone(), remote))
        .clean()
        .await
        .map_err(std::io::Error::other)?;
    assert!(reads.load(Ordering::Relaxed) < 100);
    assert_finished(&pool, window, 1).await?;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM stripe_reconciliation_pending_refunds")
            .fetch_one(&pool)
            .await?;
    assert_eq!(count, 3999);
    worker_pool.close().await;
    close_db(root, pool, schema).await
}

#[tokio::test]
async fn postgres_aged_refund_list_and_statement_checkpoints_resume() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let window = restored_window(&pool).await?;
    let charges = format!(
        "charges?created%5Bgte%5D={}&created%5Blt%5D={}&limit=50",
        window.start.unix_timestamp(),
        window.end.unix_timestamp()
    );
    stage(
        &pool,
        window.start,
        &charges,
        page(vec![charge("aged", 499, 250)], true),
    )
    .await?;
    let payouts = format!(
        "payouts?arrival_date%5Bgte%5D={}&arrival_date%5Blt%5D={}&status=paid&limit=50",
        window.start.unix_timestamp(),
        window.end.unix_timestamp()
    );
    stage(
        &pool,
        window.start,
        &payouts,
        page(
            vec![payout("po_aged", 490, true, "completed", "txn_transfer")],
            false,
        ),
    )
    .await?;
    stage(&pool, window.start, "balance_transactions?payout=po_aged&limit=50", page(vec![
        json!({"id":"txn_component","amount":499,"fee":9,"net":490,"currency":"pln","source":"ch_aged"}),
    ], true)).await?;
    sqlx::query(
        "INSERT INTO stripe_reconciliation_pending_refunds(environment,merchant,refund_id,capture_id)
         VALUES ($1,$2,'re_aged','ch_aged')",
    ).bind(ENVIRONMENT).bind(MERCHANT).execute(&pool).await?;
    stage(
        &pool,
        window.start,
        "refresh:pending_refund:re_aged:ch_aged",
        json!({"id":"re_aged","charge":"ch_aged","status":"succeeded"}),
    )
    .await?;
    sqlx::query("UPDATE stripe_reconciliation_pages SET observed_at=now()-interval '7 hours'")
        .execute(&pool)
        .await?;

    let remote = Arc::new(RestartTransport {
        responses: [
            ("/v1/charges:50:".into(), ReplyBody::Wait),
            ("/v1/charges:50:ch_aged".into(), ReplyBody::Json(page(vec![], false))),
            ("/v1/payouts".into(), ReplyBody::Wait),
            ("/v1/refunds/re_aged".into(), ReplyBody::Wait),
            ("/v1/charges/ch_aged".into(), ReplyBody::Json(charge("aged", 499, 250))),
            ("/v1/balance_transactions:50:".into(), ReplyBody::Wait),
            ("/v1/balance_transactions:50:txn_component".into(), ReplyBody::Json(page(vec![
                json!({"id":"txn_transfer","amount":-490,"fee":0,"net":-490,"currency":"pln","source":"po_aged"}),
            ], false))),
        ].into(),
        ..Default::default()
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        Reconciliation(mock_provider(pool.clone(), remote)).clean(),
    )
    .await?
    .map_err(std::io::Error::other)?;
    assert_finished(&pool, window, 2).await?;
    let kinds: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM payment_reconciliation_discrepancies ORDER BY kind")
            .fetch_all(&pool)
            .await?;
    assert_eq!(kinds, ["charge", "refund"]);
    close_db(root, pool, schema).await
}

#[tokio::test]
async fn postgres_page_reductions_resume_at_the_fitting_limit() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    for (endpoint, cursor) in [
        ("/v1/charges", ""),
        ("/v1/charges", "ch_match"),
        ("/v1/balance_transactions", "txn_component"),
    ] {
        let (root, pool, schema) = reconciliation_database().await?;
        let window = restored_window(&pool).await?;
        let statement = endpoint.ends_with("balance_transactions");
        let transport = |restarted| {
            Arc::new(RestartTransport {
            responses: [
                (format!("{endpoint}:50:{cursor}"), if restarted { ReplyBody::Wait } else { ReplyBody::TooLarge }),
                (format!("{endpoint}:25:{cursor}"), if restarted { ReplyBody::Wait } else { ReplyBody::TooLarge }),
                (format!("{endpoint}:12:{cursor}"), if restarted { ReplyBody::Json(page(vec![], false)) } else { ReplyBody::Wait }),
                ("/v1/charges".into(), ReplyBody::Json(if statement { page(vec![], false) } else { page(vec![charge("match", 499, 0)], true) })),
                ("/v1/charges/ch_match".into(), ReplyBody::Json(charge("match", 499, 0))),
                ("/v1/payouts".into(), ReplyBody::Json(if statement {
                    page(vec![payout("po_aged", 490, true, "completed", "txn_transfer")], false)
                } else { page(vec![], false) })),
                ("/v1/balance_transactions:50:".into(), ReplyBody::Json(page(vec![
                    json!({"id":"txn_component","amount":499,"fee":9,"net":490,"currency":"pln","source":"ch_match"}),
                ], true))),
            ].into(),
            ..Default::default()
        })
        };

        let deadline = std::time::Duration::from_secs(1);
        let first = transport(false);
        assert!(
            tokio::time::timeout(
                deadline,
                Reconciliation(mock_provider(pool.clone(), first.clone())).clean()
            )
            .await
            .is_err()
        );
        assert!(first.paths()?.contains(&format!("{endpoint}:12:{cursor}")));
        let restarted = transport(true);
        tokio::time::timeout(
            deadline,
            Reconciliation(mock_provider(pool.clone(), restarted.clone())).clean(),
        )
        .await?
        .map_err(std::io::Error::other)?;
        let paths = restarted.paths()?;
        assert!(paths.contains(&format!("{endpoint}:12:{cursor}")));
        assert!(!paths.contains(&format!("{endpoint}:50:{cursor}")));
        assert!(!paths.contains(&format!("{endpoint}:25:{cursor}")));
        assert_finished(&pool, window, i64::from(!statement && !cursor.is_empty())).await?;
        close_db(root, pool, schema).await?;
    }
    Ok(())
}

async fn refund_revision(pool: &PgPool, date: OffsetDateTime) -> TestResult {
    sqlx::query(
        "WITH event AS (
             INSERT INTO stripe_events(event_id,body_sha256,outcome)
             VALUES ('evt_later_refund',decode(repeat('00',32),'hex'),'applied') RETURNING event_id
         ) INSERT INTO coin_capture_reversals
           (id,order_id,event_id,payer,phase,dispute_debit_proven,minor_units,coins,allocated,debited,created_at)
         SELECT uuidv7(),c.order_id,e.event_id,o.payer_account_id,'refund',false,250,0,0,0,$1
         FROM stripe_capture_evidence c JOIN coin_purchase_orders o ON o.id=c.order_id
         CROSS JOIN event e WHERE c.capture_id='ch_older'",
    ).bind(date).execute(pool).await?;
    Ok(())
}

fn legacy_list_key(endpoint: &str, window: Window) -> String {
    format!(
        "{endpoint}?created%5Bgte%5D={}&created%5Blt%5D={}&limit=50",
        window.start.unix_timestamp(),
        window.end.unix_timestamp()
    )
}

#[derive(Clone, Copy)]
enum RefundReplay {
    Pending,
    Ordinary,
    ListedCharge,
    UnrefundedCharge,
    Fallback,
}

async fn run_refund_replay(path: RefundReplay) -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let window = restored_window(&pool).await?;
    fixture(
        &pool,
        Window {
            start: window.start - Duration::days(6),
            end: window.end - Duration::days(6),
        },
    )
    .await?;
    let stale = json!({"fact":{"amount":200,"currency":"PLN"},"statement":null});
    let refund = json!({"id":"re_old","charge":"ch_older","status":"succeeded"});
    match path {
        RefundReplay::Pending => {
            sqlx::query(
                "INSERT INTO stripe_reconciliation_pending_refunds (environment,merchant,refund_id,capture_id)
                 VALUES ($1,$2,'re_old','ch_older')",
            ).bind(ENVIRONMENT).bind(MERCHANT).execute(&pool).await?;
            stage(
                &pool,
                window.start,
                "refresh:pending_refund:re_old:ch_older",
                refund,
            )
            .await?;
            let digest = evidence_digest(&["re_old"])?;
            stage(
                &pool,
                window.start,
                &format!("refresh:refund_charge:ch_older:{digest}"),
                stale,
            )
            .await?;
        }
        RefundReplay::Ordinary | RefundReplay::ListedCharge | RefundReplay::UnrefundedCharge => {
            stage(
                &pool,
                window.start,
                &legacy_list_key("refunds", window),
                page(vec![refund], false),
            )
            .await?;
            if matches!(
                path,
                RefundReplay::ListedCharge | RefundReplay::UnrefundedCharge
            ) {
                let returned = if matches!(path, RefundReplay::UnrefundedCharge) {
                    0
                } else {
                    200
                };
                stage(
                    &pool,
                    window.start,
                    &legacy_list_key("charges", window),
                    page(vec![charge("older", 499, returned)], false),
                )
                .await?;
            } else {
                stage(&pool, window.start, "lookup:refund:ch_older", stale).await?;
            }
        }
        RefundReplay::Fallback => {
            stage(&pool, window.start, "lookup:refund:ch_older", stale).await?;
        }
    }
    let date = if matches!(path, RefundReplay::Fallback) {
        window.start + Duration::hours(1)
    } else {
        window.end + Duration::hours(1)
    };
    refund_revision(&pool, date).await?;
    let remote = Arc::new(RestartTransport {
        responses: [
            (
                "/v1/charges/ch_older".into(),
                ReplyBody::Json(charge("older", 499, 250)),
            ),
            (
                "/v1/disputes/dp_match".into(),
                ReplyBody::Json(disputed("needs_response")),
            ),
        ]
        .into(),
        ..Default::default()
    });
    Reconciliation(mock_provider(pool.clone(), remote.clone()))
        .clean()
        .await
        .map_err(std::io::Error::other)?;
    assert_eq!(
        remote
            .paths()?
            .iter()
            .filter(|path| path.as_str() == "/v1/charges/ch_older")
            .count(),
        1
    );
    assert_finished(&pool, window, 0).await?;
    close_db(root, pool, schema).await
}

#[tokio::test]
async fn postgres_pending_refund_replay_rechecks_the_cumulative_total() -> TestResult {
    run_refund_replay(RefundReplay::Pending).await
}

#[tokio::test]
async fn postgres_ordinary_refund_lookup_rechecks_the_cumulative_total() -> TestResult {
    run_refund_replay(RefundReplay::Ordinary).await
}

#[tokio::test]
async fn postgres_listed_charge_rechecks_the_cumulative_refund_total() -> TestResult {
    run_refund_replay(RefundReplay::ListedCharge).await
}

#[tokio::test]
async fn postgres_successful_refund_rechecks_a_charge_listed_before_the_refund() -> TestResult {
    run_refund_replay(RefundReplay::UnrefundedCharge).await
}

#[tokio::test]
async fn postgres_refund_fallback_rechecks_the_cumulative_total() -> TestResult {
    run_refund_replay(RefundReplay::Fallback).await
}

fn disputed(status: &str) -> Value {
    json!({"id":"dp_match","charge":"ch_match","amount":499,"currency":"pln",
           "status":status,"livemode":false})
}

async fn run_dispute_replay(listed: bool) -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let window = restored_window(&pool).await?;
    fixture(
        &pool,
        Window {
            start: window.start - Duration::days(6),
            end: window.end - Duration::days(6),
        },
    )
    .await?;
    if listed {
        stage(
            &pool,
            window.start,
            &legacy_list_key("disputes", window),
            page(vec![disputed("needs_response")], false),
        )
        .await?;
    } else {
        stage(
            &pool,
            window.start,
            "lookup:dispute:dp_match",
            json!({"fact":{"amount":499,"currency":"PLN","binding":"ch_match","status":"open"}}),
        )
        .await?;
    }
    sqlx::query(
        "WITH event AS (
             INSERT INTO stripe_verified_events(environment,merchant,event_id,kind,body_sha256)
             VALUES ($1,$2,'evt_dispute_won','charge.dispute.closed',decode(repeat('00',32),'hex'))
             RETURNING event_id
         )
         INSERT INTO stripe_dispute_revisions(environment,merchant,event_id,dispute_id,order_id,payer,
             capture_id,provider_time,status,reason,minor_units,currency)
         SELECT d.environment,d.merchant,e.event_id,d.dispute_id,d.order_id,d.payer,
                d.capture_id,$3,'won',d.reason,d.minor_units,d.currency
         FROM stripe_dispute_revisions d CROSS JOIN event e WHERE d.dispute_id='dp_match'",
    ).bind(ENVIRONMENT).bind(MERCHANT)
     .bind(if listed { window.end + Duration::hours(1) } else { window.start + Duration::hours(1) })
     .execute(&pool).await?;

    let mut foreign = disputed("won");
    foreign["livemode"] = json!(true);
    let worker = |reply| {
        Reconciliation(mock_provider(
            pool.clone(),
            Arc::new(RestartTransport {
                responses: [("/v1/disputes/dp_match".into(), ReplyBody::Json(reply))].into(),
                ..Default::default()
            }),
        ))
    };
    assert_eq!(
        worker(foreign).clean().await,
        Err(Error::Unavailable.to_string())
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM payment_reconciliation_runs")
            .fetch_one(&pool)
            .await?,
        0
    );
    worker(disputed("won"))
        .clean()
        .await
        .map_err(std::io::Error::other)?;
    assert_finished(&pool, window, 0).await?;
    close_db(root, pool, schema).await
}

#[tokio::test]
async fn postgres_listed_dispute_replay_rechecks_the_terminal_status() -> TestResult {
    run_dispute_replay(true).await
}

#[tokio::test]
async fn postgres_dispute_fallback_replay_rechecks_the_terminal_status() -> TestResult {
    run_dispute_replay(false).await
}

#[tokio::test]
async fn postgres_resumed_payout_rechecks_statement_availability() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let window = restored_window(&pool).await?;
    let key = format!(
        "payouts?arrival_date%5Bgte%5D={}&arrival_date%5Blt%5D={}&status=paid&limit=50",
        window.start.unix_timestamp(),
        window.end.unix_timestamp()
    );
    stage(
        &pool,
        window.start,
        &key,
        page(
            vec![payout("po_aged", 490, true, "in_progress", "txn_transfer")],
            false,
        ),
    )
    .await?;
    let worker = |complete| {
        let mut current = payout("po_aged", 490, true, "completed", "txn_transfer");
        current["id"] = json!(if complete { "po_aged" } else { "po_wrong" });
        Reconciliation(mock_provider(pool.clone(), Arc::new(RestartTransport {
            responses: [
                ("/v1/payouts/po_aged".into(), ReplyBody::Json(current)),
                ("/v1/balance_transactions".into(), ReplyBody::Json(page(vec![
                    json!({"id":"txn_component","amount":499,"fee":9,"net":490,"currency":"pln","source":"ch_match"}),
                ], false))),
            ].into(),
            ..Default::default()
        })))
    };
    assert_eq!(
        worker(false).clean().await,
        Err(Error::Unavailable.to_string())
    );
    worker(true).clean().await.map_err(std::io::Error::other)?;
    assert_finished(&pool, window, 0).await?;
    close_db(root, pool, schema).await
}

#[tokio::test]
async fn postgres_completed_fallback_reads_resume_without_replaying_the_old_prefix() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let window = restored_window(&pool).await?;
    fixture(&pool, window).await?;
    let first = Arc::new(RestartTransport {
        responses: [
            ("/v1/charges/ch_missing".into(), ReplyBody::Missing),
            ("/v1/charges/ch_match".into(), ReplyBody::Json(charge("match", 499, 0))),
            ("/v1/charges/ch_mismatch".into(), ReplyBody::Json(charge("mismatch", 499, 0))),
            ("/v1/charges/ch_older".into(), ReplyBody::Json(charge("older", 499, 200))),
            ("/v1/disputes/dp_match".into(), ReplyBody::Wait),
            ("/v1/disputes/dp_pending".into(), ReplyBody::Json(json!({
                "id":"dp_pending","charge":"ch_mismatch","amount":499,"currency":"pln","status":"lost","livemode":false
            }))),
        ].into(),
        ..Default::default()
    });
    let deadline = std::time::Duration::from_secs(1);
    assert!(
        tokio::time::timeout(
            deadline,
            Reconciliation(mock_provider(pool.clone(), first)).clean()
        )
        .await
        .is_err()
    );
    sqlx::query("UPDATE stripe_reconciliation_pages SET observed_at=now()-interval '7 hours'")
        .execute(&pool)
        .await?;
    let second = Arc::new(RestartTransport {
        responses: [(
            "/v1/disputes/dp_match".into(),
            ReplyBody::Json(disputed("needs_response")),
        )]
        .into(),
        ..Default::default()
    });
    Reconciliation(mock_provider(pool.clone(), second.clone()))
        .clean()
        .await
        .map_err(std::io::Error::other)?;
    assert_eq!(second.paths()?, ["/v1/account", "/v1/disputes/dp_match"]);
    assert_finished(&pool, window, 2).await?;
    close_db(root, pool, schema).await
}

#[tokio::test]
async fn postgres_refund_confirmation_retries_when_the_ledger_advances_in_flight() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let window = restored_window(&pool).await?;
    fixture(
        &pool,
        Window {
            start: window.start - Duration::days(6),
            end: window.end - Duration::days(6),
        },
    )
    .await?;
    stage(
        &pool,
        window.start,
        &legacy_list_key("refunds", window),
        page(
            vec![json!({"id":"re_old","charge":"ch_older","status":"succeeded"})],
            false,
        ),
    )
    .await?;
    let worker = |refund_reply| {
        Reconciliation(mock_provider(
            pool.clone(),
            Arc::new(RestartTransport {
                responses: [
                    ("/v1/charges/ch_older".into(), refund_reply),
                    (
                        "/v1/disputes/dp_match".into(),
                        ReplyBody::Json(disputed("needs_response")),
                    ),
                ]
                .into(),
                ..Default::default()
            }),
        ))
    };
    assert_eq!(
        worker(ReplyBody::AdvanceRefund(
            pool.clone(),
            window.end + Duration::hours(1),
            charge("older", 499, 200)
        ))
        .clean()
        .await,
        Err(Error::Unavailable.to_string())
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM payment_reconciliation_runs")
            .fetch_one(&pool)
            .await?,
        0
    );
    worker(ReplyBody::Json(charge("older", 499, 250)))
        .clean()
        .await
        .map_err(std::io::Error::other)?;
    assert_finished(&pool, window, 0).await?;
    close_db(root, pool, schema).await
}

#[tokio::test]
async fn postgres_invalid_restored_page_is_refused_then_replaced() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let window = restored_window(&pool).await?;
    let mut foreign = charge("wrong", 499, 0);
    foreign["livemode"] = json!(true);
    let key = legacy_list_key("charges", window);
    stage(&pool, window.start, &key, page(vec![foreign], false)).await?;
    let worker = Reconciliation(mock_provider(
        pool.clone(),
        Arc::new(RestartTransport::default()),
    ));
    assert_eq!(worker.clean().await, Err(Error::Unavailable.to_string()));
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM stripe_reconciliation_pages WHERE resource=$1)",
        )
        .bind(&key)
        .fetch_one(&pool)
        .await?
    );
    worker.clean().await.map_err(std::io::Error::other)?;
    assert_finished(&pool, window, 0).await?;
    close_db(root, pool, schema).await
}

#[tokio::test]
async fn postgres_two_cleanup_workers_share_one_window_through_cancellation() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let window = restored_window(&pool).await?;
    let stalled = Arc::new(RestartTransport {
        responses: [("/v1/account".into(), ReplyBody::Wait)].into(),
        ..Default::default()
    });
    let first = Reconciliation(mock_provider(pool.clone(), stalled.clone()));
    let holder = tokio::spawn(async move { first.clean().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while stalled.paths()?.is_empty() {
            tokio::task::yield_now().await;
        }
        Ok::<_, Error>(())
    })
    .await??;
    let ready = Arc::new(RestartTransport::default());
    let second = Reconciliation(mock_provider(pool.clone(), ready.clone()));
    second.clean().await.map_err(std::io::Error::other)?;
    assert!(ready.paths()?.is_empty());
    holder.abort();
    assert!(matches!(holder.await, Err(error) if error.is_cancelled()));
    // The cancelled session's socket close and PostgreSQL's lock release are
    // asynchronous. Allow the same call a reclaimed outbox lease would make.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while ready.paths()?.is_empty() {
            second.clean().await.map_err(std::io::Error::other)?;
            tokio::task::yield_now().await;
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await??;
    assert_finished(&pool, window, 0).await?;
    close_db(root, pool, schema).await
}

#[tokio::test]
async fn postgres_provider_page_prefix_reads_are_batched() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let window = restored_window(&pool).await?;
    sqlx::query(
        "INSERT INTO stripe_reconciliation_pages(environment,merchant,window_start,resource,page)
         SELECT $1,$2,$3,$4 || CASE WHEN n=1 THEN '' ELSE '&starting_after=ch_stage_' || (n-1) END,
                jsonb_build_object('has_more',true,'data',jsonb_build_array(
                    jsonb_build_object('id','ch_stage_' || n,'livemode',false,'captured',false,
                    'status','pending','amount_captured',0,'amount_refunded',0,'currency','pln')))
         FROM generate_series(1,300) n",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .bind(window.start)
    .bind(legacy_list_key("charges", window))
    .execute(&pool)
    .await?;
    let remote = Arc::new(RestartTransport {
        responses: [
            ("/v1/charges:50:".into(), ReplyBody::Wait),
            (
                "/v1/charges:50:ch_stage_300".into(),
                ReplyBody::Json(page(vec![], false)),
            ),
        ]
        .into(),
        ..Default::default()
    });
    let (worker_pool, reads) = count_pool_reads(&pool).await?;
    Reconciliation(mock_provider(worker_pool.clone(), remote))
        .clean()
        .await
        .map_err(std::io::Error::other)?;
    assert!(reads.load(Ordering::Relaxed) < 100);
    assert_finished(&pool, window, 0).await?;
    worker_pool.close().await;
    close_db(root, pool, schema).await
}

#[tokio::test]
async fn postgres_listed_charge_rechecks_captured_principal() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let window = restored_window(&pool).await?;
    fixture(
        &pool,
        Window {
            start: window.start - Duration::days(6),
            end: window.end - Duration::days(6),
        },
    )
    .await?;
    stage(
        &pool,
        window.start,
        &legacy_list_key("charges", window),
        page(vec![charge("older", 375, 0)], false),
    )
    .await?;
    let remote = Arc::new(RestartTransport {
        responses: [
            (
                "/v1/charges/ch_older".into(),
                ReplyBody::Json(charge("older", 499, 0)),
            ),
            (
                "/v1/disputes/dp_match".into(),
                ReplyBody::Json(disputed("needs_response")),
            ),
        ]
        .into(),
        ..Default::default()
    });
    Reconciliation(mock_provider(pool.clone(), remote))
        .clean()
        .await
        .map_err(std::io::Error::other)?;
    assert_finished(&pool, window, 0).await?;
    close_db(root, pool, schema).await
}
