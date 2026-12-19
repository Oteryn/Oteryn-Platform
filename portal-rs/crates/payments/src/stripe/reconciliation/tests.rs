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
    fail_verification: AtomicBool,
    transition_at: Option<i64>,
    late_settled: AtomicBool,
    wrong_refund_binding: AtomicBool,
    oversized_continuation: bool,
    require_single: bool,
    prevented: AtomicBool,
    late_dispute: bool,
    appeals: bool,
    dispute_rows: Option<Vec<serde_json::Value>>,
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
                "/v1/disputes/dp_pending" if self.transition_at.is_some() => json!({
                    "id":"dp_pending","charge":"ch_mismatch","amount":499,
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
                "/v1/disputes/dp_pending" if self.late_dispute => json!({
                    "id":"dp_pending","charge":"ch_mismatch","amount":499,"currency":"pln","status":"lost","livemode":false,
                }),
                "/v1/disputes" if self.dispute_rows.is_some() => {
                    list(self.dispute_rows.clone().unwrap_or_default())
                }
                "/v1/disputes" if self.appeals => list(vec![
                    json!({"id":"du_first","charge":"ch_match","amount":499,"currency":"pln",
                           "status":"appeal_needs_response","livemode":false}),
                    json!({"id":"dp_second","charge":"ch_match","amount":499,"currency":"pln",
                           "status":"appeal_under_review","livemode":false}),
                ]),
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
        checkout_ready: true,
        dispute_reinstatement_enabled: false,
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
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn reconciliation_appeal_dispute_fixtures_are_open() -> TestResult {
    let (root, pool, schema) = reconciliation_database().await?;
    let service = reconciliation(
        pool.clone(),
        Arc::new(StripeMock {
            appeals: true,
            ..StripeMock::default()
        }),
    );
    let end = OffsetDateTime::UNIX_EPOCH + Duration::days(4);
    let window = Window {
        start: end - Duration::days(3),
        end,
    };
    let records = scan_provider_fixture(&service.0, window).await?.0;
    for id in ["du_first", "dp_second"] {
        assert_eq!(
            records[&("dispute", id.into())].fact.status.as_deref(),
            Some("open")
        );
    }
    close_reconciliation_db(root, pool, schema).await
}

#[tokio::test]
async fn reconciliation_reads_past_twenty_pages_and_refuses_a_repeated_cursor() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let mut provider = StripeProvider {
        pool: pool.clone(),
        environment: ENVIRONMENT.into(),
        merchant: Some(MERCHANT.into()),
        checkout_ready: true,
        dispute_reinstatement_enabled: false,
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
    let records = scan_provider_fixture(&provider, window).await?.0;
    assert_eq!(records.keys().filter(|key| key.0 == "charge").count(), 1001);
    assert!(records.contains_key(&("charge", "ch_bulk_1000".into())));
    provider.transport = Arc::new(StripeMock {
        charge_count: 1001,
        repeat_page: true,
        ..StripeMock::default()
    });
    assert!(matches!(
        scan_provider_fixture(&provider, window).await,
        Err(ScanError::Payment(Error::Unavailable))
    ));
    close_reconciliation_db(root, pool, schema).await
}

async fn scan_provider_fixture(
    provider: &StripeProvider,
    window: Window,
) -> Result<(BTreeMap<Key, Remote>, super::provider::RefundActivity), ScanError> {
    sqlx::query("DELETE FROM stripe_reconciliation_windows WHERE environment=$1 AND merchant=$2")
        .bind(ENVIRONMENT)
        .bind(MERCHANT)
        .execute(&provider.pool)
        .await?;
    sqlx::query("INSERT INTO stripe_reconciliation_windows(environment,merchant,window_end) VALUES($1,$2,$3)")
        .bind(ENVIRONMENT).bind(MERCHANT).bind(window.end).execute(&provider.pool).await?;
    super::provider::Scan::new(provider, MERCHANT, window)
        .list_facts(window)
        .await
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
        checkout_ready: true,
        dispute_reinstatement_enabled: false,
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
        "SELECT run.window_start,run.covered_until,d.reason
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
        "SELECT window_start,covered_until FROM payment_reconciliation_runs
         WHERE environment=$1 AND merchant=$2 ORDER BY window_end DESC LIMIT 1",
    )
    .bind(ENVIRONMENT)
    .bind(MERCHANT)
    .fetch_one(&pool)
    .await?;
    assert_eq!(following, (bridged.0, current_cutoff(&pool).await?));
    assert!(following.1 > bridged.1);
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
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
        checkout_ready: true,
        dispute_reinstatement_enabled: false,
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
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn round_three_reconciliation_reduces_oversized_pages_without_skipping_the_cursor()
-> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let mut provider = mock_provider(
        pool.clone(),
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
    let facts = scan_provider_fixture(&provider, window).await?.0;
    for i in 0..83 {
        assert!(facts.contains_key(&("charge", format!("ch_bulk_{i}"))));
    }
    assert_eq!(facts.keys().filter(|key| key.0 == "charge").count(), 83);
    provider.transport = Arc::new(StripeMock {
        require_single: true,
        ..StripeMock::default()
    });
    assert!(matches!(
        scan_provider_fixture(&provider, window).await,
        Err(ScanError::Payment(Error::Unavailable))
    ));
    close_reconciliation_db(root, pool, schema).await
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
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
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
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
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
        checkout_ready: true,
        dispute_reinstatement_enabled: false,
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
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

fn mock_provider(pool: PgPool, transport: Arc<StripeMock>) -> StripeProvider {
    StripeProvider {
        pool,
        environment: ENVIRONMENT.into(),
        merchant: Some(MERCHANT.into()),
        checkout_ready: true,
        dispute_reinstatement_enabled: false,
        live: false,
        origin: "https://example.test".into(),
        key: "sk_test_fixture".into(),
        webhook_secret: "whsec_fixture".into(),
        transport,
    }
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
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

fn reconciliation(pool: PgPool, transport: Arc<dyn Transport>) -> Reconciliation {
    Reconciliation(StripeProvider {
        pool,
        environment: ENVIRONMENT.into(),
        merchant: Some(MERCHANT.into()),
        live: false,
        checkout_ready: true,
        dispute_reinstatement_enabled: false,
        origin: "https://example.test".into(),
        key: "sk_test_fixture".into(),
        webhook_secret: "whsec_fixture".into(),
        transport,
    })
}

struct CoverageMock {
    refund_start: i64,
    paginated: AtomicBool,
    cursor_resumed: AtomicBool,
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
         FROM stripe_dispute_revisions WHERE dispute_id='dp_pending' AND status='lost'",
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
        dispute_reinstatement_enabled: false,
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
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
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
async fn postgres_money_lane_dispute_status_sweep() -> TestResult {
    let (root, pool, schema) = reconciliation_database().await?;
    let end = OffsetDateTime::UNIX_EPOCH + Duration::days(4);
    let window = Window {
        start: end - Duration::days(3),
        end,
    };
    let cases = [
        ("needs_response", "open"),
        ("under_review", "open"),
        ("appeal_needs_response", "open"),
        ("appeal_under_review", "open"),
        ("warning_needs_response", "inquiry"),
        ("warning_under_review", "inquiry"),
        ("won", "won"),
        ("lost", "lost"),
        ("prevented", "prevented"),
        ("warning_closed", "withdrawn"),
        ("withdrawn", "withdrawn"),
    ];
    let fixture = |id: &str, status: serde_json::Value| json!({"id":id,"charge":"ch_match","amount":499,"currency":"pln","status":status,"livemode":false});
    let mock = |rows| {
        reconciliation(
            pool.clone(),
            Arc::new(StripeMock {
                dispute_rows: Some(rows),
                ..StripeMock::default()
            }),
        )
    };
    for prefix in ["du", "dp"] {
        let service = mock(
            cases
                .iter()
                .map(|(status, _)| fixture(&format!("{prefix}_{status}"), json!(status)))
                .collect(),
        );
        let records = scan_provider_fixture(&service.0, window).await?.0;
        for (status, expected) in cases {
            let fact = &records[&("dispute", format!("{prefix}_{status}"))].fact;
            assert_eq!(fact.status.as_deref(), Some(expected));
            assert_eq!(
                fact.status.as_deref(),
                crate::stripe::inbox::dispute_status(status)
            );
            assert_eq!(fact.amount, 499);
            assert_eq!(fact.currency, "PLN");
        }
    }
    for status in [json!("future_unknown"), json!(null)] {
        let service = mock(vec![fixture("du_invalid", status)]);
        assert!(matches!(
            scan_provider_fixture(&service.0, window).await,
            Err(ScanError::Payment(Error::Unavailable))
        ));
    }
    close_reconciliation_db(root, pool, schema).await
}

fn pending_payout() -> Value {
    json!({
        "id": "po_pending", "livemode": false, "amount": 490, "currency": "pln",
        "status": "paid", "automatic": true, "reconciliation_status": "in_progress",
        "balance_transaction": "txn_payout"
    })
}

#[derive(Default)]
struct PayoutTransport {
    detail: Option<Value>,
    list_reads: AtomicUsize,
    detail_reads: AtomicUsize,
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
                "/v1/payouts" => {
                    assert_eq!(query["status"], "paid");
                    self.list_reads.fetch_add(1, Ordering::Relaxed);
                    json!({"data": [pending_payout()], "has_more": false})
                }
                "/v1/payouts/po_pending" => {
                    self.detail_reads.fetch_add(1, Ordering::Relaxed);
                    self.detail.clone().ok_or(Error::NotFound)?
                }
                "/v1/balance_transactions" => {
                    assert_eq!(query["payout"], "po_pending");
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

fn payout_job(pool: &PgPool, transport: Arc<PayoutTransport>) -> Reconciliation {
    Reconciliation(StripeProvider {
        pool: pool.clone(),
        environment: ENVIRONMENT.into(),
        merchant: Some(MERCHANT.into()),
        checkout_ready: true,
        dispute_reinstatement_enabled: false,
        live: false,
        origin: "https://example.test".into(),
        key: "sk_test_fixture".into(),
        webhook_secret: "whsec_fixture".into(),
        transport,
    })
}

#[tokio::test]
async fn postgres_reconciliation_refreshes_in_progress_payout_statement() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = reconciliation_database().await?;
    let end: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    let window = Window {
        start: end - Duration::days(3),
        end,
    };
    let counts = || {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM payment_reconciliation_runs),
                    (SELECT count(*) FROM payment_reconciliation_discrepancies)",
        )
        .fetch_one(&pool)
    };

    // A refreshed payout must still be the same paid automatic payout.
    for (field, value) in [
        ("id", json!("po_other")),
        ("livemode", json!(true)),
        ("status", json!("failed")),
        ("automatic", json!(false)),
        ("reconciliation_status", json!("unknown")),
    ] {
        let mut wrong = pending_payout();
        wrong[field] = value;
        let transport = Arc::new(PayoutTransport {
            detail: Some(wrong),
            ..PayoutTransport::default()
        });
        assert!(matches!(
            payout_job(&pool, transport).scan(window).await,
            Err(Error::Unavailable)
        ));
    }
    let missing = Arc::new(PayoutTransport::default());
    assert!(matches!(
        payout_job(&pool, missing.clone()).scan(window).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(missing.detail_reads.load(Ordering::Relaxed), 1);
    assert_eq!(counts().await?, (0, 0));

    // The saved list still shows the payout in progress. The retry reads the
    // payout again and verifies the statement Stripe has since completed.
    let mut completed = pending_payout();
    completed["reconciliation_status"] = json!("completed");
    let transport = Arc::new(PayoutTransport {
        detail: Some(completed),
        ..PayoutTransport::default()
    });
    payout_job(&pool, transport.clone()).scan(window).await?;
    assert_eq!(transport.list_reads.load(Ordering::Relaxed), 0);
    assert_eq!(transport.detail_reads.load(Ordering::Relaxed), 1);
    assert!(transport.statement_reads.load(Ordering::Relaxed) > 0);
    assert_eq!(counts().await?, (1, 0));
    let completed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='stripe.payment_reconciliation.completed'
           AND after @> '{\"provider_records\":1,\"discrepancies\":0}'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(completed, 1);

    // A payout Stripe still reports in progress stays flagged for review.
    let later = Window {
        start: window.start + Duration::hours(1),
        end: window.end + Duration::hours(1),
    };
    let transport = Arc::new(PayoutTransport {
        detail: Some(pending_payout()),
        ..PayoutTransport::default()
    });
    payout_job(&pool, transport.clone()).scan(later).await?;
    assert_eq!(transport.detail_reads.load(Ordering::Relaxed), 1);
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
            "po_pending".into(),
            "payout_unverifiable".into(),
            "in_progress".into()
        )]
    );
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}
