//! Checkout-bound paid coin delivery. No conversion is inferred from money units.
use crate::worker::{DeliveryFuture, DeliveryOutcome, Handler, HandlerFuture, Registry};
use oteryn_db::outbox::{Job, PgPool};
use oteryn_payments::TopUpJob;
use oteryn_wallet::{self as wallet, AdjustmentKind, Ledger, WalletFlags};
use serde_json::json;
use sqlx::{Acquire, PgConnection, Row};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct Delivery {
    pub pool: PgPool,
    pub payments_enabled: bool,
    pub wallet_enabled: bool,
    pub capacity_refunds_enabled: bool,
}
pub fn register(
    registry: &mut Registry,
    pool: PgPool,
    capacity_refunds_enabled: bool,
) -> Result<(), String> {
    registry.register(
        "wallet.top_up",
        Arc::new(Delivery {
            pool,
            payments_enabled: std::env::var("OTERYN_PAYMENTS_ENABLED").as_deref() == Ok("true"),
            wallet_enabled: std::env::var("OTERYN_WALLET_ENABLED").as_deref() == Ok("true"),
            capacity_refunds_enabled,
        }),
    )
}
impl Handler for Delivery {
    fn run<'a>(&'a self, job: &'a Job) -> HandlerFuture<'a> {
        Box::pin(async move {
            match self.deliver(job).await? {
                DeliveryOutcome::Complete => Ok(()),
                DeliveryOutcome::Deferred => Err("top-up temporarily restricted".into()),
            }
        })
    }

    fn deliver<'a>(&'a self, job: &'a Job) -> DeliveryFuture<'a> {
        Box::pin(async move {
            match self.credit(job).await {
                Ok(outcome) => Ok(outcome),
                Err(reason) => {
                    // The credit transaction has rolled back. Denials must survive
                    // that rollback; retry/dead-letter remains owned by the worker.
                    let mut tx = self
                        .pool
                        .begin()
                        .await
                        .map_err(|_| "top-up denial audit unavailable")?;
                    oteryn_admin::audit::append(
                        &mut tx,
                        oteryn_admin::audit::Entry {
                            context: oteryn_admin::audit::AuditContext {
                                actor: None,
                                request_id: job.id,
                            },
                            action: "wallet.top_up.denied",
                            target: &job.id.to_string(),
                            before: serde_json::Value::Null,
                            after: json!({"reason":reason}),
                        },
                    )
                    .await
                    .map_err(|_| "top-up denial audit unavailable")?;
                    tx.commit()
                        .await
                        .map_err(|_| "top-up denial audit unavailable")?;
                    Err(reason.into())
                }
            }
        })
    }
}
impl Delivery {
    async fn credit(&self, job: &Job) -> Result<DeliveryOutcome, &'static str> {
        if job.kind != "wallet.top_up" || job.payload.len() > 1024 {
            return Err("invalid top-up job");
        }
        let payload: TopUpJob =
            serde_json::from_str(&job.payload).map_err(|_| "invalid top-up job")?;
        if payload.intent_id.is_nil()
            || payload.intent_id.get_version_num() != 7
            || payload.account_id.is_nil()
            || payload.amount <= 0
        {
            return Err("invalid top-up job");
        }
        if !self.payments_enabled || !self.wallet_enabled {
            return Err("top-up features disabled");
        }
        let mut connection = self
            .pool
            .acquire()
            .await
            .map_err(|_| "top-up storage unavailable")?;
        // A cancelled lock wait must not return a still-busy session to the pool.
        // This dedicated payment session is closed even when the future is dropped.
        connection.close_on_drop();
        let mut tx = connection
            .begin()
            .await
            .map_err(|_| "top-up storage unavailable")?;
        oteryn_db::transaction::arm_mutation_budget(&mut tx)
            .await
            .map_err(|_| "top-up acquisition deadline unavailable")?;
        // Staff reconciliation and provider events retain identity before the
        // intent. The payload binding is checked again under the intent lock.
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
            .bind(payload.account_id)
            .execute(&mut *tx)
            .await
            .map_err(|_| "top-up account unavailable")?;
        // Lock the intent first, as webhook processing does. A refund that wins
        // this lock prevents later delivery; a credit never rewrites refunds.
        oteryn_db::mutation_budget(&mut tx)
            .await
            .map_err(|_| "top-up intent deadline unavailable")?;
        let intent = sqlx::query(
            "SELECT account_id,amount,currency,state FROM payment_intents WHERE id=$1 FOR UPDATE",
        )
        .bind(payload.intent_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| "top-up intent unavailable")?
        .ok_or("top-up intent missing")?;
        // Check after acquiring the intent lock so a concurrent approval is visible.
        let refund_approved = oteryn_payments::approved_refund_in(&mut tx, payload.intent_id)
            .await
            .map_err(|_| "top-up refund lookup unavailable")?;
        if refund_approved {
            if oteryn_admin::commerce::topup_capacity_refund_in(&mut tx, payload.intent_id)
                .await
                .map_err(|_| "top-up refund lookup unavailable")?
            {
                return Ok(DeliveryOutcome::Complete);
            }
            return Err("top-up refund approved");
        }
        let topup = sqlx::query(
            "SELECT account_id,coins,minor_units,currency,payment_intent_id FROM store_web_topups
             WHERE payment_intent_id=$1
                OR (payment_intent_id IS NULL AND intended_payment_intent_id=$1)
             LIMIT 2 FOR UPDATE",
        )
        .bind(payload.intent_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|_| "top-up checkout unavailable")?;
        let topup = match topup.as_slice() {
            [row] => row,
            [] => return Err("top-up checkout missing"),
            _ => return Err("top-up checkout ambiguous"),
        };
        let matches = intent.try_get::<Uuid, _>("account_id").ok() == Some(payload.account_id)
            && topup.try_get::<Uuid, _>("account_id").ok() == Some(payload.account_id)
            && intent.try_get::<i64, _>("amount").ok() == Some(payload.amount)
            && topup.try_get::<i64, _>("minor_units").ok() == Some(payload.amount)
            && intent.try_get::<String, _>("currency").ok().as_deref()
                == Some(payload.currency.as_str())
            && topup.try_get::<String, _>("currency").ok().as_deref()
                == Some(payload.currency.as_str())
            && intent.try_get::<String, _>("state").ok().as_deref() == Some("succeeded");
        if !matches {
            return Err("top-up checkout/intent/job mismatch");
        }
        let coins: i64 = topup.try_get("coins").map_err(|_| "invalid top-up coins")?;
        if coins <= 0 {
            return Err("invalid top-up coins");
        }
        // Repair pre-existing interrupted checkouts before crediting so the
        // refund rail can resolve the same link once delivery commits.
        let linked: Option<Uuid> = topup
            .try_get("payment_intent_id")
            .map_err(|_| "top-up checkout link unavailable")?;
        if linked.is_none() {
            sqlx::query(
                "UPDATE store_web_topups SET payment_intent_id=$1,updated_at=now()
                 WHERE intended_payment_intent_id=$1 AND payment_intent_id IS NULL",
            )
            .bind(payload.intent_id)
            .execute(&mut *tx)
            .await
            .map_err(|_| "top-up checkout link unavailable")?;
        }
        let ledger = Ledger::new(
            self.pool.clone(),
            WalletFlags {
                enabled: self.wallet_enabled,
            },
            Policy,
            Policy,
            Policy,
        )
        .with_adjustment_kind(AdjustmentKind::BrowserTopUp);
        // Retain the wallet lock across a failed credit and refund enqueue.
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(payload.account_id)
            .execute(&mut *tx)
            .await
            .map_err(|_| "top-up wallet unavailable")?;
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
            .bind(payload.account_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| "top-up wallet unavailable")?;
        let mut attempt = tx.begin().await.map_err(|_| "top-up wallet unavailable")?;
        let credit = ledger
            .adjust_in(
                &mut attempt,
                payload.intent_id,
                payload.account_id,
                coins,
                payload.account_id,
                &format!("wallet-top-up:{}", payload.intent_id),
            )
            .await;
        if credit.is_ok() {
            attempt
                .commit()
                .await
                .map_err(|_| "top-up commit unavailable")?;
        } else {
            attempt
                .rollback()
                .await
                .map_err(|_| "top-up rollback unavailable")?;
        }
        if matches!(
            &credit,
            Err(wallet::Error::Refused(wallet::Refusal::Overflow))
        ) {
            if !self.capacity_refunds_enabled {
                // An approval would fence the payment out of staff top-up recovery.
                // Leave it unfenced so the normal retry and dead-letter path can recover it.
                return Err("top-up capacity refund consumer unavailable");
            }
            oteryn_admin::commerce::queue_topup_capacity_refund_in(&mut tx, payload.intent_id)
                .await
                .map_err(|_| "top-up capacity refund unavailable")?;
            tx.commit().await.map_err(|_| "top-up commit unavailable")?;
            return Ok(DeliveryOutcome::Complete);
        }
        if matches!(
            &credit,
            Err(wallet::Error::Refused(wallet::Refusal::AccountDenied))
        ) {
            // Only new credits reach this gate. Read the shared policy reason
            // under the retained identity lock, including a lock that just expired.
            let restriction: Option<String> =
                sqlx::query_scalar("SELECT account_value_restriction($1)")
                    .bind(payload.account_id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(|_| "top-up account restriction unavailable")?;
            if matches!(
                restriction.as_deref(),
                None | Some("email_change_lock" | "termination_pending" | "sanction" | "ban")
            ) {
                tx.rollback()
                    .await
                    .map_err(|_| "top-up rollback unavailable")?;
                return Ok(DeliveryOutcome::Deferred);
            }
        }
        credit.map_err(|_| "top-up wallet refused")?;
        tx.commit().await.map_err(|_| "top-up commit unavailable")?;
        Ok(DeliveryOutcome::Complete)
    }
}
#[derive(Debug, Clone, Copy)]
pub(crate) struct Policy;
impl wallet::AccountStateReader for Policy {
    async fn state(&self, conn: &mut PgConnection, account: Uuid) -> wallet::AccountState {
        // Serialize account restriction/closure against delivery. Match payments'
        // shared value eligibility policy; database errors and missing rows deny.
        match oteryn_wallet::value_eligible_in(conn, account).await {
            Ok(true) => wallet::AccountState::Active,
            _ => wallet::AccountState::Unknown,
        }
    }
}
impl wallet::TransferBlockCheck for Policy {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> wallet::TransferPermission {
        wallet::TransferPermission::Unknown
    }
}
impl wallet::AuditHook for Policy {
    async fn adjustment(&self, conn: &mut PgConnection, event: &wallet::AdjustmentAudit) -> bool {
        if event.amount <= 0
            || event.actor_id != event.account_id
            || event.reason != format!("wallet-top-up:{}", event.operation_id)
        {
            return false;
        }
        sqlx::query("INSERT INTO audit_log(actor,action,target,before,after,request_id) VALUES(NULL,'wallet.top_up.credited',$1,$2,$3,$4)")
            .bind(event.operation_id.to_string())
            .bind(json!({"available":event.before.available,"reserved":event.before.reserved}))
            .bind(json!({"available":event.after.available,"reserved":event.after.reserved,"coins":event.amount}))
            .bind(event.operation_id).execute(conn).await.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oteryn_admin::commerce::{Command, PaymentActions, Request, TestPaymentAdapter};
    use oteryn_payments::{
        AccountReader, AccountState, Amount, Error, IntentState, PaymentEvent, PaymentFlags,
        Payments, TestProvider, WebhookOutcome,
    };
    use sqlx::postgres::PgPoolOptions;

    struct Active;
    impl AccountReader for Active {
        async fn state(&self, _: Uuid) -> Result<AccountState, Error> {
            Ok(AccountState::Active)
        }

        async fn state_in(&self, _: &mut PgConnection, _: Uuid) -> Result<AccountState, Error> {
            Ok(AccountState::Active)
        }
    }

    async fn isolated_pool() -> Result<(PgPool, PgPool, String), Box<dyn std::error::Error>> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let admin = PgPool::connect(&url).await?;
        let schema = format!("browser_topup_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let pool = schema_pool(&url, &schema).await?;
        Ok((pool, admin, schema))
    }

    async fn schema_pool(url: &str, schema: &str) -> Result<PgPool, sqlx::Error> {
        let schema = schema.to_owned();
        PgPoolOptions::new()
            .after_connect({
                let schema = schema.clone();
                move |db, _| {
                    let schema = schema.clone();
                    Box::pin(async move {
                        sqlx::query("SELECT set_config('search_path',$1,false)")
                            .bind(schema)
                            .execute(db)
                            .await?;
                        Ok(())
                    })
                }
            })
            .connect(url)
            .await
    }

    #[tokio::test]
    async fn postgres_overflow_requires_configured_refund_consumer()
    -> Result<(), Box<dyn std::error::Error>> {
        const CHILD: &str = "OTERYN_TEST_TOPUP_CAPACITY_SCHEMA";
        if let Ok(schema) = std::env::var(CHILD) {
            let pool = schema_pool(&std::env::var("PORTAL_TEST_DATABASE_URL")?, &schema).await?;
            crate::worker::configured(pool.clone())
                .await?
                .batch(&pool)
                .await?;
            return Ok(());
        }

        let (pool, admin, schema) = isolated_pool().await?;
        oteryn_db::migrate(&pool).await?;
        let key = tempfile::NamedTempFile::new()?;
        std::fs::write(key.path(), [42; 32])?;
        let worker = |commerce: bool, refunds: bool, custody: bool, wallet: bool| {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command
                .args([
                    "--exact",
                    "wallet_topup::tests::postgres_overflow_requires_configured_refund_consumer",
                ])
                .env(CHILD, &schema)
                .env("OTERYN_ENV", "testing")
                .env("OTERYN_PAYMENTS_ENABLED", "true")
                .env("OTERYN_WALLET_ENABLED", wallet.to_string())
                .env("OTERYN_ADMIN_COMMERCE", commerce.to_string())
                .env("OTERYN_REFUNDS_ENABLED", refunds.to_string())
                .env_remove("OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE");
            if custody {
                command.env("OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE", key.path());
            }
            let output = command.output()?;
            assert!(
                output.status.success(),
                "worker failed: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            Ok::<(), std::io::Error>(())
        };
        let provider = TestProvider::new(&[42; 32])?;
        let payments = Payments::new(
            pool.clone(),
            provider.clone(),
            Active,
            PaymentFlags { enabled: true },
        );
        for (commerce, refunds, custody) in [
            (true, false, true),
            (false, true, true),
            (true, true, false),
            (true, true, true),
        ] {
            let payer: Uuid = sqlx::query_scalar(
                "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
                 VALUES($1,now(),'unused','active','en') RETURNING id",
            )
            .bind(format!("{}@example.invalid", Uuid::now_v7()))
            .fetch_one(&pool)
            .await?;
            let balance = wallet::MAX_BALANCE - 49;
            let opening_key = Uuid::now_v7();
            let mut opening = pool.begin().await?;
            sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
                .bind(payer)
                .execute(&mut *opening)
                .await?;
            sqlx::query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,$3)")
                .bind(opening_key).bind(payer).bind(balance).execute(&mut *opening).await?;
            wallet::credit_in(&mut opening, opening_key, payer, balance).await?;
            opening.commit().await?;

            let intent = payments
                .create_intent(
                    payer,
                    Amount {
                        minor_units: 149,
                        currency: "EUR".into(),
                    },
                )
                .await?;
            let id = intent.id;
            let checkout: Uuid = sqlx::query_scalar(
                "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,intended_payment_intent_id)
                 VALUES(uuidv7(),$1,'legacy',25,149,'EUR',$2) RETURNING operation_id",
            ).bind(payer).bind(id).fetch_one(&pool).await?;
            let mut event = PaymentEvent {
                event_id: Uuid::now_v7().to_string(),
                intent_id: id,
                provider_reference: intent.provider_reference,
                amount: intent.amount,
                state: IntentState::Succeeded,
            };
            let paid = serde_json::to_vec(&event)?;
            let signature = provider.sign(&paid)?;
            assert_eq!(
                payments.webhook(&paid, &signature).await?,
                WebhookOutcome::Applied
            );
            // Model a payout promised by the old capacity policy. The current
            // reservation API sees the paid checkout and would refuse it.
            let payout = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO wallet_incoming_capacity(id,account_id,amount) VALUES($1,$2,25)",
            )
            .bind(payout)
            .bind(payer)
            .execute(&pool)
            .await?;

            let job: Uuid = sqlx::query_scalar(
                "UPDATE outbox SET max_attempts=2 WHERE kind='wallet.top_up' AND idempotency_key=$1 RETURNING id",
            ).bind(id.to_string()).fetch_one(&pool).await?;
            let state = || async {
                sqlx::query_as::<_, (String, i32, Option<String>)>(
                    "SELECT state,attempts,last_error FROM outbox WHERE id=$1",
                )
                .bind(job)
                .fetch_one(&pool)
                .await
            };
            // A deployment with Wallet off leaves the paid job untouched.
            worker(commerce, refunds, custody, false)?;
            assert_eq!(state().await?, ("pending".into(), 0, None));

            worker(commerce, refunds, custody, true)?;
            let recovered = commerce && !refunds;
            if commerce && refunds && custody {
                assert_eq!(state().await?, ("done".into(), 1, None));
                let refund_state = || async {
                    sqlx::query_as::<_, (String, i32)>(
                        "SELECT state,attempts FROM outbox WHERE kind='commerce.refund' AND idempotency_key=$1",
                    ).bind(id.to_string()).fetch_one(&pool).await
                };
                // A handoff from an earlier process survives a rollback of the
                // refund configuration, then a separate refund-only process resumes it.
                worker(true, false, true, true)?;
                assert_eq!(refund_state().await?, ("pending".into(), 0));
                worker(true, true, true, false)?;
                worker(true, true, true, false)?;
                assert_eq!(refund_state().await?, ("done".into(), 1));
                assert_eq!(payments.intent(id).await?.state, IntentState::Succeeded);
                let reference: String = sqlx::query_scalar(
                    "SELECT provider_reference FROM commerce_refunds WHERE intent_id=$1",
                )
                .bind(id)
                .fetch_one(&pool)
                .await?;
                assert_eq!(reference, format!("refund:{id}"));
                event.event_id = Uuid::now_v7().to_string();
                event.state = IntentState::Refunded;
                let refund = serde_json::to_vec(&event)?;
                let signature = provider.sign(&refund)?;
                assert_eq!(
                    payments.webhook(&refund, &signature).await?,
                    WebhookOutcome::Applied
                );
                assert_eq!(
                    payments.webhook(&refund, &signature).await?,
                    WebhookOutcome::Replay
                );
            } else {
                let error = Some("top-up capacity refund consumer unavailable".into());
                assert_eq!(state().await?, ("pending".into(), 1, error.clone()));
                // Make the retry due, then restart with the same incomplete configuration.
                sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
                    .bind(job)
                    .execute(&pool)
                    .await?;
                worker(commerce, refunds, custody, true)?;
                assert_eq!(state().await?, ("dead".into(), 2, error));
                let (link, fenced): (Option<Uuid>, bool) = sqlx::query_as(
                    "SELECT t.payment_intent_id,
                        EXISTS(SELECT FROM commerce_refunds WHERE intent_id=$1)
                        OR EXISTS(SELECT FROM outbox WHERE kind='commerce.refund' AND idempotency_key=$1::text)
                     FROM store_web_topups t WHERE t.operation_id=$2",
                ).bind(id).bind(checkout).fetch_one(&pool).await?;
                assert_eq!((link, fenced), (None, false));
                assert_eq!(payments.intent(id).await?.state, IntentState::Succeeded);
                assert_eq!(
                    payments.webhook(&paid, &signature).await?,
                    WebhookOutcome::Replay
                );
                assert_eq!(state().await?.0, "dead");
                if recovered {
                    recover_overflow_in_staff_panel(&pool, id, checkout, job).await?;
                    assert_eq!(state().await?.0, "pending");
                    sqlx::query("DELETE FROM wallet_incoming_capacity WHERE id=$1")
                        .bind(payout)
                        .execute(&pool)
                        .await?;
                    worker(true, false, true, true)?;
                    worker(true, false, true, true)?;
                    assert_eq!(state().await?, ("done".into(), 3, None));
                    let audit: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM audit_log WHERE target=$1 AND action='wallet.top_up.requeued'",
                    ).bind(id.to_string()).fetch_one(&pool).await?;
                    assert_eq!(audit, 1);
                }
            }

            let actual: i64 = sqlx::query_scalar(
                "SELECT sum(available_delta)::bigint FROM wallet_entries WHERE account_id=$1",
            )
            .bind(payer)
            .fetch_one(&pool)
            .await?;
            assert_eq!(actual, balance + if recovered { 25 } else { 0 });
        }
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
        Ok(())
    }

    async fn recover_overflow_in_staff_panel(
        pool: &PgPool,
        intent: Uuid,
        checkout: Uuid,
        job: Uuid,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use oteryn_admin::{
            commerce,
            web::{PanelConfig, PortalIdentity},
        };
        use sha2::{Digest, Sha256};
        use tower::ServiceExt;

        const REVIEW: &str = "/admin/commerce/reconciliation";
        const CSRF: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let action = format!("{REVIEW}/{intent}/retry-top-up");
        let make_app = |wallet| {
            let flags = commerce::Flags {
                enabled: true,
                payments: true,
                wallet,
                ..Default::default()
            };
            let identity = PortalIdentity::configured_from(pool.clone(), &|key| {
                (key == "OTERYN_MFA_KEY").then(|| "07".repeat(32))
            });
            commerce::router(
                pool.clone(),
                PanelConfig {
                    admin_panel: true,
                    host: "staff.test".into(),
                },
                identity.clone(),
                identity,
                commerce::domain_effects(pool.clone(), flags, None),
                flags,
            )
        };
        let app = make_app(true);
        let seed_staff = |role: &'static str, bearer: &'static str| async move {
            let actor: Uuid = sqlx::query_scalar(
                "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
                 VALUES($1,now(),'unused','active','en') RETURNING id",
            )
            .bind(format!("{role}@example.invalid"))
            .fetch_one(pool)
            .await?;
            sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2")
                .bind(actor).bind(role).execute(pool).await?;
            sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,sudo_until)
                         VALUES($1,$2,'top-up recovery',$3,now()+interval '1 hour',now()+interval '1 day',now()+interval '1 hour')")
                .bind(&Sha256::digest(bearer)[..]).bind(actor).bind(CSRF).execute(pool).await?;
            let cookie = format!("__Host-oteryn_session={bearer}");
            crate::test_staff::browser(pool, actor, &cookie).await?;
            Ok::<_, sqlx::Error>(cookie)
        };
        let staff = seed_staff(
            "platform_admin",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .await?;
        let moderator = seed_staff(
            "moderator",
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        )
        .await?;
        let get = |path: &str, lang: &str| {
            Request::get(path)
                .header("host", "staff.test")
                .header("accept-language", lang)
                .header("cookie", &staff)
                .body(Body::empty())
        };
        for (lang, retry, stopped) in [
            ("en", "Retry wallet delivery", "Stopped after retries"),
            (
                "pl",
                "Ponów dostarczenie do portfela",
                "Zatrzymano po ponowieniach",
            ),
        ] {
            let response = app.clone().oneshot(get(REVIEW, lang)?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
            assert!(html.contains(&action) && html.contains(retry));
            let panel = format!("/admin/commerce?intent={intent}");
            let response = app.clone().oneshot(get(&panel, lang)?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
            assert!(html.contains(REVIEW) && html.contains(stopped));
            let response = make_app(false).oneshot(get(REVIEW, lang)?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
            assert!(!html.contains(&action));
        }
        let post = |cookie: &str, csrf: &str, job: Uuid| {
            Request::post(&action).header("host", "staff.test")
                .header("origin", "https://staff.test").header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&checkout={checkout}&job={job}&attempts=2&note=Verified+paid+checkout")))
        };
        assert_eq!(
            make_app(false)
                .oneshot(post(&staff, CSRF, job)?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&moderator, CSRF, job)?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&staff, "invalid", job)?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&staff, CSRF, Uuid::now_v7())?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&staff, CSRF, job)?)
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            app.oneshot(post(&staff, CSRF, job)?).await?.status(),
            StatusCode::CONFLICT
        );
        Ok(())
    }

    #[tokio::test]
    async fn postgres_legacy_topup_and_payout_keep_capacity_and_replay_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pool, admin, schema) = isolated_pool().await?;
        oteryn_db::MIGRATOR.run_to(20261203100000, &pool).await?;
        let provider = TestProvider::new(&[42; 32])?;
        let flags = PaymentFlags { enabled: true };
        let payments = Payments::new(pool.clone(), provider.clone(), Active, flags);
        let refunds = TestPaymentAdapter::new(pool.clone(), provider.clone(), flags);
        let delivery = Delivery {
            pool: pool.clone(),
            payments_enabled: true,
            wallet_enabled: true,
            capacity_refunds_enabled: true,
        };

        let mut promised = Vec::new();
        for fits in [true, false] {
            let payer: Uuid = sqlx::query_scalar(
                "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
                 VALUES($1,now(),'unused','active','en') RETURNING id",
            )
            .bind(format!("capacity-{fits}@example.invalid"))
            .fetch_one(&pool)
            .await?;
            let balance = wallet::MAX_BALANCE - 50 + i64::from(!fits);
            let mut opening = pool.begin().await?;
            let opening_key = Uuid::now_v7();
            sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
                .bind(payer)
                .execute(&mut *opening)
                .await?;
            sqlx::query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,$3)")
                .bind(opening_key).bind(payer).bind(balance).execute(&mut *opening).await?;
            wallet::credit_in(&mut opening, opening_key, payer, balance).await?;
            opening.commit().await?;

            let intent = payments
                .create_intent(
                    payer,
                    Amount {
                        minor_units: 149,
                        currency: "EUR".into(),
                    },
                )
                .await?;
            sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,
                        minor_units,currency,payment_intent_id) VALUES(uuidv7(),$1,'legacy',25,149,'EUR',$2)")
                .bind(payer).bind(intent.id).execute(&pool).await?;
            let event = PaymentEvent {
                event_id: Uuid::now_v7().to_string(),
                intent_id: intent.id,
                provider_reference: intent.provider_reference,
                amount: intent.amount,
                state: IntentState::Succeeded,
            };
            let paid = serde_json::to_vec(&event)?;
            assert_eq!(
                payments.webhook(&paid, &provider.sign(&paid)?).await?,
                WebhookOutcome::Applied
            );
            // Simulate a payout already promised by the pre-upgrade binary.
            let payout = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO wallet_incoming_capacity(id,account_id,amount) VALUES($1,$2,25)",
            )
            .bind(payout)
            .bind(payer)
            .execute(&pool)
            .await?;
            let (id, kind, payload, attempts) = sqlx::query_as(
                "SELECT id,kind,payload::text,attempts FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=$1",
            ).bind(intent.id.to_string()).fetch_one(&pool).await?;
            let job = Job {
                id,
                kind,
                payload,
                attempts,
            };
            promised.push((fits, payer, balance, event, job));
        }
        oteryn_db::migrate(&pool).await?;

        for (fits, payer, balance, mut event, job) in promised {
            let intent = event.intent_id;
            for _ in 0..2 {
                assert!(matches!(
                    delivery.credit(&job).await?,
                    DeliveryOutcome::Complete
                ));
            }
            let refund: Option<Uuid> =
                sqlx::query_scalar("SELECT operation_id FROM commerce_refunds WHERE intent_id=$1")
                    .bind(intent)
                    .fetch_optional(&pool)
                    .await?;
            if fits {
                assert_eq!(refund, None);
            } else {
                let operation = refund.ok_or("refund was not queued")?;
                let queued_operation: Uuid = sqlx::query_scalar(
                    "SELECT (payload->>'operation')::uuid FROM outbox WHERE kind='commerce.refund' AND idempotency_key=$1",
                ).bind(intent.to_string()).fetch_one(&pool).await?;
                assert_eq!(queued_operation, operation);
                refunds.deliver_refund(&pool, operation).await?;
                refunds.deliver_refund(&pool, operation).await?;
                assert_eq!(payments.intent(intent).await?.state, IntentState::Succeeded);
                event.event_id = Uuid::now_v7().to_string();
                event.state = IntentState::Refunded;
                let body = serde_json::to_vec(&event)?;
                let signature = provider.sign(&body)?;
                assert_eq!(
                    payments.webhook(&body, &signature).await?,
                    WebhookOutcome::Applied
                );
                assert_eq!(
                    payments.webhook(&body, &signature).await?,
                    WebhookOutcome::Replay
                );
                assert_eq!(payments.intent(intent).await?.state, IntentState::Refunded);
                assert!(matches!(
                    delivery.credit(&job).await?,
                    DeliveryOutcome::Complete
                ));
                let audits: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM audit_log WHERE request_id=$1 AND
                     action IN ('wallet.top_up.capacity_refund_queued','commerce.refund.dispatched')",
                ).bind(operation).fetch_one(&pool).await?;
                assert_eq!(audits, 2);
            }
            let mut tx = pool.begin().await?;
            sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
                .bind(payer)
                .fetch_one(&mut *tx)
                .await?;
            assert_eq!(
                wallet::reserved_incoming_capacity_in(&mut tx, payer).await?,
                25
            );
            assert_eq!(wallet::incoming_capacity_in(&mut tx, payer).await?, 25);
            let actual: i64 = sqlx::query_scalar(
                "SELECT sum(available_delta)::bigint FROM wallet_entries WHERE account_id=$1",
            )
            .bind(payer)
            .fetch_one(&mut *tx)
            .await?;
            assert_eq!(actual, balance + if fits { 25 } else { 0 });
            let credits: i64 =
                sqlx::query_scalar("SELECT count(*) FROM wallet_operations WHERE id=$1")
                    .bind(intent)
                    .fetch_one(&mut *tx)
                    .await?;
            assert_eq!(credits, i64::from(fits));
            tx.commit().await?;
        }
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_topup_delivery_serializes_with_staff_refund()
    -> Result<(), Box<dyn std::error::Error>> {
        // Isolate the real environment configuration from concurrent tests.
        const CHILD: &str = "OTERYN_TEST_TOPUP_REFUND_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "wallet_topup::tests::postgres_topup_delivery_serializes_with_staff_refund",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("OTERYN_ENV", "testing")
                .env("OTERYN_COIN_MATURITY_ENABLED", "true")
                .env("OTERYN_SHOP_TEST_PAYMENTS_ENABLED", "true")
                .env("OTERYN_WALLET_ENABLED", "true")
                .env("PORTAL_COIN_PURCHASES_ENABLED", "true")
                .env("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED", "true")
                .status()?;
            assert!(status.success());
            return Ok(());
        }
        let (pool, admin, schema) = isolated_pool().await?;
        oteryn_db::migrate(&pool).await?;
        let provider = TestProvider::new(&[42; 32])?;
        let flags = PaymentFlags { enabled: true };
        let payments = Payments::new(pool.clone(), provider.clone(), Active, flags);
        let staff = TestPaymentAdapter::new(pool.clone(), provider.clone(), flags);
        let delivery = Delivery {
            pool: pool.clone(),
            payments_enabled: true,
            wallet_enabled: true,
            capacity_refunds_enabled: false,
        };

        for credit_first in [false, true] {
            let payer = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
                 VALUES($1,$2,now(),'unused','active','en')",
            )
            .bind(payer)
            .bind(format!("{payer}@example.invalid"))
            .execute(&pool)
            .await?;
            let intent = payments
                .create_intent(
                    payer,
                    Amount {
                        minor_units: 149,
                        currency: "EUR".to_owned(),
                    },
                )
                .await?;
            sqlx::query(
                "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,
                     minor_units,currency,payment_intent_id) VALUES($1,$2,'fixture',25,$3,$4,$1)",
            )
            .bind(intent.id)
            .bind(payer)
            .bind(intent.amount.minor_units)
            .bind(&intent.amount.currency)
            .execute(&pool)
            .await?;
            let mut event = PaymentEvent {
                event_id: Uuid::now_v7().to_string(),
                intent_id: intent.id,
                provider_reference: intent.provider_reference.clone(),
                amount: intent.amount.clone(),
                state: IntentState::Succeeded,
            };
            let body = serde_json::to_vec(&event)?;
            payments.webhook(&body, &provider.sign(&body)?).await?;
            let (id, kind, payload, attempts) = sqlx::query_as(
                "SELECT id,kind,payload::text,attempts FROM outbox
                 WHERE kind='wallet.top_up' AND idempotency_key=$1",
            )
            .bind(intent.id.to_string())
            .fetch_one(&pool)
            .await?;
            let job = Job {
                id,
                kind,
                payload,
                attempts,
            };
            if credit_first {
                assert!(matches!(
                    delivery.credit(&job).await?,
                    DeliveryOutcome::Complete
                ));
            }
            let operation = approve(&pool, &staff, intent.id).await?;
            if !credit_first {
                assert!(matches!(
                    delivery.credit(&job).await,
                    Err("top-up refund approved")
                ));
            }
            assert!(matches!(
                staff.deliver_refund(&pool, Uuid::now_v7()).await,
                Err(oteryn_admin::commerce::Error::Denied)
            ));
            staff.deliver_refund(&pool, operation).await?;
            staff.deliver_refund(&pool, operation).await?;
            assert_eq!(
                payments.intent(intent.id).await?.state,
                IntentState::Succeeded
            );
            let submitted: (String, String) = sqlx::query_as(
                "SELECT state,provider_reference FROM commerce_refunds WHERE operation_id=$1",
            )
            .bind(operation)
            .fetch_one(&pool)
            .await?;
            assert_eq!(
                submitted,
                ("done".to_owned(), format!("refund:{}", intent.id))
            );

            event.event_id = Uuid::now_v7().to_string();
            event.state = IntentState::Refunded;
            let refund = serde_json::to_vec(&event)?;
            let signature = provider.sign(&refund)?;
            assert_eq!(
                payments.webhook(&refund, &signature).await?,
                WebhookOutcome::Applied
            );
            assert_eq!(
                payments.webhook(&refund, &signature).await?,
                WebhookOutcome::Replay
            );
            assert_eq!(
                payments.intent(intent.id).await?.state,
                IntentState::Refunded
            );
            let reversal: Option<i64> = sqlx::query_scalar(
                "SELECT debited FROM browser_topup_reversals WHERE intent_id=$1",
            )
            .bind(intent.id)
            .fetch_optional(&pool)
            .await?;
            assert_eq!(reversal, credit_first.then_some(25));
        }
        native_staff_refund(&pool, &staff, provider).await?;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
        Ok(())
    }

    async fn approve(
        pool: &PgPool,
        staff: &TestPaymentAdapter,
        intent: Uuid,
    ) -> Result<Uuid, Box<dyn std::error::Error>> {
        let request = Request {
            request_id: Uuid::now_v7(),
            target: intent,
            reason: "Reviewed test refund".into(),
            command: Command::Refund,
        };
        let mut tx = pool.begin().await?;
        staff.inspect(&mut tx, &request).await?;
        sqlx::query(
            "INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,
                     requires_approval,approved_by)
                 VALUES($1,$2,$3,$4,repeat('a',64),true,$5)",
        )
        .bind(request.request_id)
        .bind(Uuid::now_v7())
        .bind(intent)
        .bind(json!(&request.command))
        .bind(Uuid::now_v7())
        .execute(&mut *tx)
        .await?;
        let result = staff.apply(&mut tx, &request).await?;
        assert_eq!(result["queued"], true);
        sqlx::query("UPDATE commerce_operations SET result=$2 WHERE id=$1")
            .bind(request.request_id)
            .bind(result)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(request.request_id)
    }

    async fn native_staff_refund(
        pool: &PgPool,
        staff: &TestPaymentAdapter,
        provider: TestProvider,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use oteryn_payments::{
            coin::{CoinOrderRequest, CoinSettings, OrderState, parse_packages},
            coin_store::CoinPurchases,
        };

        let payer = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
             VALUES($1,$2,now(),'unused','active','en')",
        )
        .bind(payer)
        .bind(format!("{payer}@example.invalid"))
        .execute(pool)
        .await?;
        use oteryn_characters::lcfa;
        let host = crate::coin_purchases::Host {
            pool: pool.clone(),
            oauth: oteryn_gameauth::oauth::Config::from_env(),
            projection: lcfa::Projection::new(
                pool.clone(),
                lcfa::Settings::default(),
                Arc::new(lcfa::DenyAccounts),
            ),
        };
        let packages = parse_packages(
            r#"[{"id":"01934f10-7c02-7001-805b-3b1122334402","title":"25 coins","coins":25,
                "price":{"minor_units":149,"currency":"EUR","exponent":2},"valid_for_seconds":120}]"#,
        ).ok_or("test package invalid")?;
        let coins = CoinPurchases::new(
            pool.clone(),
            CoinSettings {
                enabled: true,
                packages,
                origin: "https://portal.example".into(),
                environment: "testing".into(),
            },
            provider.clone(),
            Arc::new(host),
        );
        let catalogue = coins.catalogue(payer, None).await?;
        let package = catalogue.packages.first().ok_or("missing test package")?;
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
        let paid = coins.sandbox_complete(payer, order.order_id, true).await?;
        assert_eq!(paid.state, OrderState::Paid);
        let (intent, reference): (Uuid, String) = sqlx::query_as(
            "SELECT i.id,i.provider_reference FROM payment_intents i
             JOIN coin_purchase_orders o ON o.payment_intent_id=i.id WHERE o.id=$1",
        )
        .bind(order.order_id)
        .fetch_one(pool)
        .await?;
        let operation = approve(pool, staff, intent).await?;
        staff.deliver_refund(pool, operation).await?;
        assert_eq!(
            coins.order(payer, order.request_id).await?.state,
            OrderState::Paid
        );
        let body = serde_json::to_vec(&PaymentEvent {
            event_id: Uuid::now_v7().to_string(),
            intent_id: intent,
            provider_reference: reference,
            amount: Amount {
                minor_units: paid.price.minor_units,
                currency: paid.price.currency.clone(),
            },
            state: IntentState::Refunded,
        })?;
        let signature = provider.sign(&body)?;
        assert_eq!(
            coins.webhook(&body, &signature).await?,
            WebhookOutcome::Applied
        );
        assert_eq!(
            coins.webhook(&body, &signature).await?,
            WebhookOutcome::Replay
        );
        let refunded = coins.order(payer, order.request_id).await?;
        assert_eq!(refunded.state, OrderState::Refunded);
        assert_eq!(refunded.receipt_id, paid.receipt_id);
        assert_eq!(coins.balance(payer).await?.total_coins, 0);
        Ok(())
    }
}
