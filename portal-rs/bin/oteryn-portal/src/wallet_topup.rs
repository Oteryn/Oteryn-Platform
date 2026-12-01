//! Checkout-bound paid coin delivery. No conversion is inferred from money units.
use crate::worker::{DeliveryFuture, DeliveryOutcome, Handler, HandlerFuture, Registry};
use oteryn_db::outbox::{Cleanup, CleanupFuture, Job, PgPool};
use oteryn_payments::TopUpJob;
use oteryn_wallet::{self as wallet, AdjustmentKind, Ledger, WalletFlags};
use serde_json::json;
use sqlx::{Acquire, PgConnection, Row};
use std::sync::Arc;
use uuid::Uuid;

pub(crate) const RECOVERY_JOB: &str = "wallet.top_up.recover";

#[derive(Debug, Clone)]
pub struct Delivery {
    pub pool: PgPool,
    pub payments_enabled: bool,
    pub wallet_enabled: bool,
}
pub fn register(registry: &mut Registry, pool: PgPool) -> Result<(), String> {
    registry.register(
        "wallet.top_up",
        Arc::new(Delivery {
            pool: pool.clone(),
            payments_enabled: std::env::var("OTERYN_PAYMENTS_ENABLED").as_deref() == Ok("true"),
            wallet_enabled: std::env::var("OTERYN_WALLET_ENABLED").as_deref() == Ok("true"),
        }),
    )?;
    registry.cleanup(RECOVERY_JOB, 60, Arc::new(Recovery(pool)))
}

#[derive(Debug)]
struct Recovery(PgPool);

impl Cleanup for Recovery {
    fn clean(&self) -> CleanupFuture<'_> {
        Box::pin(async { self.requeue().await.map_err(|error| error.to_string()) })
    }
}

impl Recovery {
    async fn requeue(&self) -> Result<(), sqlx::Error> {
        let mut tx = self.0.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        // Keep each original job and its attempt counter, which fences old
        // owners. The credit handler rechecks the intent, refund and capacity
        // under their usual locks. A legacy generic refusal gets one new try.
        sqlx::query(
            "WITH eligible AS (
                SELECT j.id FROM outbox j
                JOIN payment_intents i ON i.id = CASE
                    WHEN pg_input_is_valid(j.idempotency_key, 'uuid') THEN j.idempotency_key::uuid
                END
                JOIN store_web_topups t ON t.payment_intent_id=i.id
                    AND (t.account_id,t.minor_units,t.currency)=(i.account_id,i.amount,i.currency)
                WHERE j.kind='wallet.top_up' AND j.state='dead' AND j.run_after<=now()
                  AND j.last_error IN ('top-up wallet refused', 'lease expired on final attempt',
                                       'top-up checkout missing', 'top-up refund approved')
                  AND i.state='succeeded' AND t.coins>0 AND j.idempotency_key=i.id::text
                  AND j.payload=jsonb_build_object('intent_id',i.id,'account_id',i.account_id,
                                                   'amount',i.amount,'currency',i.currency)
                  AND NOT EXISTS (
                      SELECT FROM commerce_refunds r JOIN commerce_operations o ON o.id=r.operation_id
                      WHERE r.intent_id=i.id AND
                          (r.provider_reference IS NOT NULL OR o.result->>'refund_outcome' IS DISTINCT FROM 'refused')
                  )
                ORDER BY j.run_after,j.id LIMIT 100 FOR UPDATE OF j SKIP LOCKED
            )
            UPDATE outbox j SET state='pending',run_after=now(),last_error=NULL,updated_at=now()
            FROM eligible WHERE j.id=eligible.id",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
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
            return Err("top-up refund approved");
        }
        let topup = sqlx::query("SELECT account_id,coins,minor_units,currency FROM store_web_topups WHERE payment_intent_id=$1 FOR SHARE")
            .bind(payload.intent_id).fetch_optional(&mut *tx).await.map_err(|_| "top-up checkout unavailable")?.ok_or("top-up checkout missing")?;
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
        let ledger = Ledger::new(
            self.pool.clone(),
            WalletFlags {
                enabled: self.wallet_enabled,
            },
            Policy,
            Policy,
            Policy,
        )
        .with_adjustment_kind(AdjustmentKind::TopUp);
        // Claiming the intent as a top_up operation consumes its pending capacity
        // under the wallet lock. A failed credit rolls back that claim as well.
        let credit = ledger
            .adjust_in(
                &mut tx,
                payload.intent_id,
                payload.account_id,
                coins,
                payload.account_id,
                &format!("wallet-top-up:{}", payload.intent_id),
            )
            .await;
        let defer = match &credit {
            // A later debit or release of incoming capacity can make this fit.
            Err(wallet::Error::Refused(wallet::Refusal::Overflow)) => true,
            Err(wallet::Error::Refused(wallet::Refusal::AccountDenied)) => {
                // Only new credits reach this gate. Read the shared policy
                // reason under the identity lock, including a recent expiry.
                let restriction: Option<String> =
                    sqlx::query_scalar("SELECT account_value_restriction($1)")
                        .bind(payload.account_id)
                        .fetch_one(&mut *tx)
                        .await
                        .map_err(|_| "top-up account restriction unavailable")?;
                matches!(
                    restriction.as_deref(),
                    None | Some("email_change_lock" | "termination_pending" | "sanction" | "ban")
                )
            }
            _ => false,
        };
        if defer {
            tx.rollback()
                .await
                .map_err(|_| "top-up rollback unavailable")?;
            return Ok(DeliveryOutcome::Deferred);
        }
        credit.map_err(|_| "top-up wallet delivery failed")?;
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
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let admin = PgPool::connect(&url).await?;
        let schema = format!("staff_topup_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let pool = PgPoolOptions::new()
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
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        let provider = TestProvider::new(&[42; 32])?;
        let flags = PaymentFlags { enabled: true };
        let payments = Payments::new(pool.clone(), provider.clone(), Active, flags);
        let staff = TestPaymentAdapter::new(pool.clone(), provider.clone(), flags);
        let delivery = Delivery {
            pool: pool.clone(),
            payments_enabled: true,
            wallet_enabled: true,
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
