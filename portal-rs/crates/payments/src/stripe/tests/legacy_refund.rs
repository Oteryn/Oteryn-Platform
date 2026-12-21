use super::*;
use crate::{
    coin_store::audit_order,
    refund_policy::{Dispatch, JOB_KIND, Refund},
};
use oteryn_db::outbox::{self, Cleanup};

struct LegacyRemote {
    session: Value,
    refund_list: Vec<Value>,
    calls: Mutex<Vec<(String, String)>>,
    merchant: &'static str,
    payout: QualifiedRemote,
}

impl Transport for LegacyRemote {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            let path = request.uri().path();
            let verb = request.method().as_str();
            self.calls
                .lock()
                .map_err(|_| Error::Unavailable)?
                .push((verb.into(), path.into()));
            let result = match (verb, path) {
                ("GET", "/v1/account") => json!({"id": self.merchant}),
                ("GET", path) if path.starts_with("/v1/checkout/sessions/") => {
                    assert_eq!(
                        request.uri().query(),
                        Some("expand%5B%5D=payment_intent.latest_charge")
                    );
                    self.session.clone()
                }
                ("GET", "/v1/refunds") => json!({"data":self.refund_list,"has_more":false}),
                _ => return self.payout.send(request).await,
            };
            serde_json::to_vec(&result).map_err(|_| Error::Unavailable)
        })
    }
}

impl LegacyRemote {
    fn new(order: &CoinOrder) -> TestResult<Self> {
        Ok(Self {
            session: json!({
                "id": format!("cs_{}", order.order_id.simple()), "livemode": true,
                "mode": "payment", "status": "complete", "payment_status": "paid",
                "client_reference_id": order.order_id, "amount_total": 499, "currency": "pln",
                "payment_intent": {
                    "id": pi(order), "livemode": true, "status": "succeeded",
                    "amount_received": 499, "currency": "pln",
                    "latest_charge": {
                        "id": format!("ch_{}", order.order_id.simple()), "livemode": true,
                        "created": webhook::now()?, "payment_intent": pi(order),
                        "captured": true, "status": "succeeded",
                        "amount": 499, "amount_captured": 499, "currency": "pln",
                        "payment_method_details": authenticated_card(),
                    }
                }
            }),
            refund_list: Vec::new(),
            calls: Mutex::new(Vec::new()),
            merchant: MERCHANT,
            payout: QualifiedRemote::default(),
        })
    }
}

async fn book(h: &Harness) -> TestResult<(CoinOrder, Refund)> {
    let order = h.new_order().await?;
    h.start(&order).await?;
    h.deliver(
        &session(&order, "legacy_booked_refund", "completed", "paid"),
        StatusCode::OK,
    )
    .await?;
    let refund = h
        .coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 100)
        .await?;
    assert_eq!(job(h, &order).await?.1, "pending");
    h.assert_state(&order, OrderState::Paid, 0).await?;
    Ok((order, refund))
}

fn qualified_provider(h: &Harness, remote: Arc<LegacyRemote>) -> StripeProvider {
    let mut provider = provider(h.pool.clone(), remote, false);
    provider.merchant = Some(MERCHANT.into());
    provider
}

fn dispatch(h: &Harness, provider: &StripeProvider) -> Dispatch {
    Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider.clone()),
    )
}

async fn job(h: &Harness, order: &CoinOrder) -> TestResult<(Uuid, String, i32, Value)> {
    Ok(sqlx::query_as(
        "SELECT id,state,attempts,payload FROM outbox WHERE kind=$1 AND idempotency_key=$2",
    )
    .bind(JOB_KIND)
    .bind(order.order_id.to_string())
    .fetch_one(&h.pool)
    .await?)
}

async fn claim(
    h: &Harness,
    dispatch: &Dispatch,
    disabled: &[String],
) -> TestResult<Vec<outbox::Job>> {
    Ok(outbox::claim_with_coin_refund_scope(
        &h.pool,
        5,
        60,
        std::time::Duration::from_secs(5),
        disabled,
        Some(&dispatch.claim_scope()),
    )
    .await?)
}

async fn evidence(h: &Harness, refund: &Refund) -> TestResult<(i64, i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT
           (SELECT count(*) FROM stripe_capture_evidence WHERE order_id=$1),
           (SELECT count(*) FROM audit_log WHERE request_id=$2 AND action='coin_purchase.refund_capture_reconciled'),
           (SELECT count(*) FROM wallet_operations WHERE id=$2 AND reason='coin-purchase-refund'),
           (SELECT count(*) FROM wallet_incoming_capacity WHERE id=$2)",
    )
    .bind(refund.order).bind(refund.request_id)
    .fetch_one(&h.pool).await?)
}

#[tokio::test]
async fn postgres_booked_legacy_refund_migrates_and_resumes_on_the_original_job() -> TestResult {
    let mut h = Harness::in_mode_at(0, false, Schema::Without(&[20261220120330])).await?;
    let (order, refund) = book(&h).await?;
    let before = job(&h, &order).await?;
    oteryn_db::migrate(&h.pool).await?;
    let remote = Arc::new(LegacyRemote::new(&order)?);
    let provider = qualified_provider(&h, remote.clone());
    let earlier = dispatch(&h, &provider);
    assert!(claim(&h, &earlier, &[]).await?.is_empty());
    assert_eq!(evidence(&h, &refund).await?, (0, 0, 1, 1));

    let signed = charge_capture(
        &order,
        "legacy_capture_replay",
        webhook::now()?,
        authenticated_card(),
    );
    h.app = stripe_router(h.service(&provider)?, provider.clone());
    h.deliver(&signed, StatusCode::ACCEPTED).await?;

    // A separate Stripe settlement worker can bind the capture during a
    // voluntary-refund pause. The disabled delivery does not take the job.
    let (left, right) = tokio::join!(h.run_recovery(&provider), h.run_recovery(&provider));
    left?;
    right?;
    assert_eq!(evidence(&h, &refund).await?, (1, 1, 1, 1));
    let historical: (String, String, bool) = sqlx::query_as(
        "SELECT merchant,request_body,historical_capture_binding FROM stripe_checkout_requests WHERE order_id=$1 AND status='bound'",
    )
    .bind(order.order_id).fetch_one(&h.pool).await?;
    assert_eq!(historical, (MERCHANT.to_owned(), String::new(), true));
    assert!(
        claim(&h, &earlier, &[JOB_KIND.to_owned()])
            .await?
            .is_empty()
    );
    assert_eq!(job(&h, &order).await?, before);

    h.deliver(&signed, StatusCode::OK).await?;
    let restarted = dispatch(&h, &provider);
    let jobs = claim(&h, &restarted, &[]).await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, before.0);
    restarted.deliver(&jobs[0]).await?;
    restarted.deliver(&jobs[0]).await?;
    assert!(outbox::finish(&h.pool, &jobs[0], None, false).await?);
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    assert_eq!(evidence(&h, &refund).await?, (1, 1, 1, 0));
    h.run_recovery(&provider).await?;
    assert!(claim(&h, &restarted, &[]).await?.is_empty());
    assert_eq!(h.deliver(&signed, StatusCode::OK).await?["replay"], true);
    assert_eq!(evidence(&h, &refund).await?, (1, 1, 1, 0));
    assert_eq!(
        remote
            .payout
            .state
            .lock()
            .map_err(|_| "fixture lock poisoned")?
            .refunds,
        vec![(format!("refund:{}", refund.intent), 499)],
    );
    assert_eq!(
        remote
            .calls
            .lock()
            .map_err(|_| "fixture lock poisoned")?
            .iter()
            .filter(|(_, path)| path.contains("/checkout/sessions/"))
            .count(),
        1
    );
    h.close().await
}

#[tokio::test]
async fn postgres_booked_legacy_refund_checks_authority_and_retries_after_lease_expiry()
-> TestResult {
    let h = Harness::new(0).await?;
    // The rolled-back booking code is still able to commit on the migrated schema.
    let (order, refund) = book(&h).await?;
    let jobs = outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    let live = job(&h, &order).await?;
    let mut remote = LegacyRemote::new(&order)?;
    remote.merchant = "acct_unrelated";
    let wrong_account = Arc::new(remote);
    h.run_recovery(&qualified_provider(&h, wrong_account.clone()))
        .await?;
    assert!(
        wrong_account
            .calls
            .lock()
            .map_err(|_| "fixture lock poisoned")?
            .is_empty()
    );
    assert_eq!(job(&h, &order).await?, live);

    sqlx::query("UPDATE outbox SET leased_until=now() WHERE id=$1")
        .bind(live.0)
        .execute(&h.pool)
        .await?;
    let expired = job(&h, &order).await?;
    h.run_recovery(&qualified_provider(&h, wrong_account))
        .await?;
    assert_eq!(evidence(&h, &refund).await?, (0, 0, 1, 1));
    for (field, wrong) in [
        ("/client_reference_id", json!(Uuid::now_v7())),
        ("/payment_intent/id", json!("pi_other")),
        ("/payment_intent/latest_charge/amount_captured", json!(498)),
        ("/payment_intent/latest_charge/livemode", json!(false)),
    ] {
        sqlx::query("UPDATE stripe_refund_capture_retries SET retry_at=now() WHERE job_id=$1")
            .bind(live.0)
            .execute(&h.pool)
            .await?;
        let mut remote = LegacyRemote::new(&order)?;
        *remote
            .session
            .pointer_mut(field)
            .ok_or("fixture field missing")? = wrong;
        let provider = qualified_provider(&h, Arc::new(remote));
        h.run_recovery(&provider).await?;
        assert_eq!(job(&h, &order).await?, expired);
        assert!(claim(&h, &dispatch(&h, &provider), &[]).await?.is_empty());
        assert_eq!(evidence(&h, &refund).await?, (0, 0, 1, 1));
    }

    // A wrong merchant's distinct retry lease cannot delay the real account.
    let mut wrong_provider = qualified_provider(&h, Arc::new(LegacyRemote::new(&order)?));
    wrong_provider.merchant = Some("acct_unrelated".into());
    h.run_recovery(&wrong_provider).await?;
    sqlx::query(
        "UPDATE stripe_refund_capture_retries SET retry_at=now() WHERE job_id=$1 AND merchant=$2",
    )
    .bind(live.0)
    .bind(MERCHANT)
    .execute(&h.pool)
    .await?;
    let provider = qualified_provider(&h, Arc::new(LegacyRemote::new(&order)?));
    h.run_recovery(&provider).await?;
    let worker = dispatch(&h, &provider);
    let retry = claim(&h, &worker, &[]).await?;
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].attempts, 2);
    assert_eq!(retry[0].id, live.0);
    worker.deliver(&retry[0]).await?;
    assert!(outbox::finish(&h.pool, &retry[0], None, false).await?);
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    h.close().await
}

async fn make_dead(h: &Harness, order: &CoinOrder) -> TestResult<Uuid> {
    let id = job(h, order).await?.0;
    sqlx::query("UPDATE outbox SET state='dead',attempts=max_attempts WHERE id=$1")
        .bind(id)
        .execute(&h.pool)
        .await?;
    Ok(id)
}

#[tokio::test]
async fn postgres_booked_stripe_refund_revives_unattempted_dead_job_with_bound_checkout()
-> TestResult {
    let h = Harness::new(0).await?;
    let (order, refund) = book(&h).await?;
    let remote = Arc::new(LegacyRemote::new(&order)?);
    let provider = qualified_provider(&h, remote.clone());
    sqlx::query(
        "INSERT INTO stripe_checkout_requests(order_id,environment,merchant,request_key,minor_units,currency,request_body,status)
         VALUES($1,$2,$3,$4,499,'PLN','original body','bound')",
    )
    .bind(order.order_id).bind(&provider.environment).bind(MERCHANT).bind(refund.intent)
    .execute(&h.pool).await?;
    let id = make_dead(&h, &order).await?;
    h.run_recovery(&provider).await?;
    let (_, state, attempts, payload) = job(&h, &order).await?;
    assert_eq!((state.as_str(), attempts), ("pending", 10));
    assert_eq!(serde_json::from_value::<Refund>(payload)?, refund);
    assert!(
        remote
            .payout
            .state
            .lock()
            .map_err(|_| "fixture lock poisoned")?
            .refunds
            .is_empty()
    );
    let body: String =
        sqlx::query_scalar("SELECT request_body FROM stripe_checkout_requests WHERE order_id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(body, "original body");
    let worker = dispatch(&h, &provider);
    let jobs = claim(&h, &worker, &[]).await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, id);
    assert_eq!(jobs[0].attempts, 11);
    worker.deliver(&jobs[0]).await?;
    assert!(outbox::finish(&h.pool, &jobs[0], None, false).await?);
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_booked_legacy_refund_dead_attempt_uses_readback_and_restores_exact_debit()
-> TestResult {
    let h = Harness::new(0).await?;
    let (order, refund) = book(&h).await?;
    let id = make_dead(&h, &order).await?;
    let mut tx = h.pool.begin().await?;
    audit_order(
        &mut tx,
        None,
        "coin_purchase.refund_attempted",
        &order.order_id.to_string(),
        refund.request_id,
        Value::Null,
        json!({"tagged":true}),
    )
    .await?;
    tx.commit().await?;
    let uncertain_provider = qualified_provider(&h, Arc::new(LegacyRemote::new(&order)?));
    h.run_recovery(&uncertain_provider).await?;
    let uncertain = dispatch(&h, &uncertain_provider);
    assert_eq!(job(&h, &order).await?.1, "dead");
    assert!(claim(&h, &uncertain, &[]).await?.is_empty());
    assert!(uncertain.clean().await.is_err());
    assert_eq!(evidence(&h, &refund).await?, (1, 1, 1, 1));
    h.assert_state(&order, OrderState::Paid, 0).await?;

    sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
        .bind(id)
        .execute(&h.pool)
        .await?;
    let mut remote = LegacyRemote::new(&order)?;
    remote.refund_list = vec![json!({
        "id":"re_legacyfailed", "status":"failed", "amount":499, "currency":"pln",
        "payment_intent":pi(&order), "charge":format!("ch_{}", order.order_id.simple()),
        "metadata":{"oteryn_refund":refund.request_id},
    })];
    let remote = Arc::new(remote);
    let provider = qualified_provider(&h, remote.clone());
    let restarted = dispatch(&h, &provider);
    restarted.clean().await?;
    restarted.clean().await?;
    assert_eq!(job(&h, &order).await?.1, "done");
    h.assert_state(&order, OrderState::Paid, 100).await?;
    assert_eq!(evidence(&h, &refund).await?, (1, 1, 1, 0));
    let restored: (i64, i64) = sqlx::query_as(
        "SELECT remaining, (SELECT count(*) FROM wallet_operations WHERE reference_id=$2
           AND reason='coin-purchase-refund-return' AND amount=100)
         FROM wallet_purchase_lots WHERE purchase_id=$1",
    )
    .bind(order.order_id)
    .bind(refund.request_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(restored, (100, 1));
    assert!(
        remote
            .calls
            .lock()
            .map_err(|_| "fixture lock poisoned")?
            .iter()
            .all(|(verb, _)| verb == "GET")
    );
    h.close().await
}

#[tokio::test]
async fn postgres_booked_legacy_refund_rearms_an_expired_final_claim_without_an_aba() -> TestResult
{
    let h = Harness::new(0).await?;
    let (order, refund) = book(&h).await?;
    let id = job(&h, &order).await?.0;
    sqlx::query("UPDATE outbox SET attempts=max_attempts-1 WHERE id=$1")
        .bind(id)
        .execute(&h.pool)
        .await?;
    let stale = outbox::claim(&h.pool, 5, 60)
        .await?
        .pop()
        .ok_or("last old lease")?;
    sqlx::query("UPDATE outbox SET leased_until=now() WHERE id=$1")
        .bind(id)
        .execute(&h.pool)
        .await?;
    let provider = qualified_provider(&h, Arc::new(LegacyRemote::new(&order)?));
    h.run_recovery(&provider).await?;
    let worker = dispatch(&h, &provider);
    let job = claim(&h, &worker, &[])
        .await?
        .pop()
        .ok_or("revived lease")?;
    assert_eq!(job.id, stale.id);
    assert_eq!(job.attempts, stale.attempts + 1);
    assert!(!outbox::finish(&h.pool, &stale, None, false).await?);
    worker.deliver(&job).await?;
    assert!(outbox::finish(&h.pool, &job, None, false).await?);
    assert_eq!(evidence(&h, &refund).await?, (1, 1, 1, 0));
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_booked_legacy_refund_with_expired_stripe_key_does_not_resubmit() -> TestResult {
    let h = Harness::new(0).await?;
    let (order, refund) = book(&h).await?;
    sqlx::query(
        "INSERT INTO audit_log(action,target,before,after,request_id,created_at)
         VALUES('coin_purchase.refund_attempted',$1,'null','{\"tagged\":true}',$2,now()-interval '24 hours')",
    )
    .bind(order.order_id.to_string()).bind(refund.request_id).execute(&h.pool).await?;
    let mut remote = LegacyRemote::new(&order)?;
    remote.refund_list = vec![json!({
        "id":"re_legacysettled", "status":"succeeded", "amount":499, "currency":"pln",
        "payment_intent":pi(&order), "charge":format!("ch_{}", order.order_id.simple()),
        "metadata":{"oteryn_refund":refund.request_id},
    })];
    let remote = Arc::new(remote);
    let provider = qualified_provider(&h, remote.clone());
    h.run_recovery(&provider).await?;
    let worker = dispatch(&h, &provider);
    let job = claim(&h, &worker, &[])
        .await?
        .pop()
        .ok_or("reconciled pending job")?;
    worker.deliver(&job).await?;
    assert!(outbox::finish(&h.pool, &job, None, false).await?);
    assert_eq!(evidence(&h, &refund).await?, (1, 1, 1, 0));
    assert!(
        remote
            .calls
            .lock()
            .map_err(|_| "fixture lock poisoned")?
            .iter()
            .all(|(verb, _)| verb == "GET")
    );
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    h.close().await
}
