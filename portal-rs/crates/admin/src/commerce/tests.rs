#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request as HttpRequest, StatusCode},
};
use oteryn_store::premium;
use oteryn_wallet as wallet;
use sqlx::{AssertSqlSafe, PgConnection, postgres::PgPoolOptions};
use std::sync::Arc;
use tower::ServiceExt;

#[derive(Debug, Clone)]
struct Authority(PgPool);
impl rbac::AccountStateReader for Authority {
    // Synthetic session authority for this fixture; production denies missing proofs.
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: oteryn_admin::rbac::CheckContext,
    ) -> std::result::Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        if let Some(proof) = context.session_proof {
            oteryn_admin::rbac::durable_session_in(connection, context.account, proof).await
        } else {
            Ok(!context.require_staff_mfa || context.mfa_verified)
        }
    }

    async fn state_in(
        &self,
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<rbac::AccountState, rbac::AccountStateUnavailable> {
        rbac::AccountStateReader::state_in(
            &crate::web::PortalIdentity::configured(self.0.clone()),
            connection,
            id,
        )
        .await
    }
    async fn state(&self, id: Uuid) -> Result<rbac::AccountState, rbac::AccountStateUnavailable> {
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND status='active')",
        )
        .bind(id)
        .fetch_one(&self.0)
        .await
        .map_err(|_| rbac::AccountStateUnavailable)?;
        Ok(if active {
            rbac::AccountState::Active
        } else {
            rbac::AccountState::Unknown
        })
    }
}
impl wallet::AccountStateReader for Authority {
    async fn state(&self, conn: &mut PgConnection, id: Uuid) -> wallet::AccountState {
        match sqlx::query_scalar::<_, String>("SELECT status FROM accounts WHERE id=$1 FOR SHARE")
            .bind(id)
            .fetch_optional(conn)
            .await
        {
            Ok(Some(s)) if s == "active" => wallet::AccountState::Active,
            _ => wallet::AccountState::Unknown,
        }
    }
}
impl wallet::TransferBlockCheck for Authority {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> wallet::TransferPermission {
        wallet::TransferPermission::Unknown
    }
}
impl wallet::AuditHook for Authority {
    async fn adjustment(&self, conn: &mut PgConnection, event: &wallet::AdjustmentAudit) -> bool {
        // Commerce owns the outer atomic audit; this hook independently checks the
        // exact actor permission in the caller transaction.
        sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM account_roles ar JOIN role_permissions rp ON ar.role_id=rp.role_id WHERE ar.account_id=$1 AND rp.permission='marketplace.manage')")
            .bind(event.actor_id).fetch_one(conn).await.unwrap_or(false)
    }
}
impl premium::Accounts for Authority {
    fn state<'a>(
        &'a self,
        id: Uuid,
        conn: &'a mut PgConnection,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<premium::AccountState, premium::Error>> + Send + 'a>,
    > {
        Box::pin(async move {
            Ok(
                match wallet::AccountStateReader::state(self, conn, id).await {
                    wallet::AccountState::Active => premium::AccountState::Known,
                    _ => premium::AccountState::Unknown,
                },
            )
        })
    }
}
#[derive(Clone)]
struct Session(Uuid, PgPool);
impl crate::web::StaffSession for Session {
    async fn resolve(
        &self,
        session: &oteryn_web::session::BrowserSession,
    ) -> Option<crate::web::StaffIdentity> {
        crate::test_staff_authenticate(&self.1, session, self.0)
            .await
            .ok()?;
        Some(crate::web::StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}
type RealEffects = LedgerEffects<Authority, Authority, Authority, TestPaymentAdapter>;
type Service = Commerce<Authority, RealEffects>;
struct Harness {
    root: PgPool,
    pool: PgPool,
    schema: String,
    actor: Uuid,
    second: Uuid,
    target: Uuid,
}
fn flags() -> Flags {
    Flags {
        enabled: true,
        premium: true,
        wallet: true,
        payments: true,
        refunds: true,
    }
}
async fn context(pool: &PgPool, account: Uuid) -> rbac::CheckContext {
    rbac::CheckContext {
        account,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: crate::test_staff::proof(pool, account).await.ok(),
    }
}
fn request(target: Uuid, command: Command) -> Request {
    Request {
        request_id: Uuid::now_v7(),
        target,
        reason: "Reviewed support request".into(),
        command,
    }
}
impl Harness {
    async fn new() -> Option<Self> {
        Self::with_connections(8).await
    }
    async fn with_connections(maximum: u32) -> Option<Self> {
        Self::with_migration(maximum, None).await
    }
    async fn with_migration(maximum: u32, version: Option<i64>) -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("Skipping PostgreSQL commerce test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let root = PgPool::connect(&url).await.unwrap();
        let schema = format!("t50_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await
            .unwrap();
        let path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
            .max_connections(maximum)
            .after_connect(move |c, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(path)).execute(c).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        match version {
            Some(version) => oteryn_db::MIGRATOR.run_to(version, &pool).await.unwrap(),
            None => oteryn_db::migrate(&pool).await.unwrap(),
        }
        let actor = Uuid::now_v7();
        let second = Uuid::now_v7();
        let target = Uuid::now_v7();
        for (id, name) in [(actor, "staff1"), (second, "staff2"), (target, "player")] {
            sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES ($1,$2,'test-only','active',now(),'en')").bind(id).bind(format!("{name}@example.test")).execute(&pool).await.unwrap();
        }
        for id in [actor, second] {
            sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(id).execute(&pool).await.unwrap();
        }
        Some(Self {
            root,
            pool,
            schema,
            actor,
            second,
            target,
        })
    }
    fn effects(&self) -> RealEffects {
        let authority = Authority(self.pool.clone());
        LedgerEffects {
            wallet: wallet::Ledger::new(
                self.pool.clone(),
                wallet::WalletFlags { enabled: true },
                authority.clone(),
                authority.clone(),
                authority.clone(),
            ),
            premium: premium::repository::Ledger::new(self.pool.clone(), Arc::new(authority), true),
            payments: TestPaymentAdapter::new(
                self.pool.clone(),
                oteryn_payments::TestProvider::new(&[7; 32]).unwrap(),
                oteryn_payments::PaymentFlags { enabled: true },
            ),
            store: oteryn_store::delivery::Delivery::new(
                self.pool.clone(),
                service_refund::settings(),
            ),
        }
    }
    fn service(&self) -> Service {
        Commerce::new(
            self.pool.clone(),
            Authority(self.pool.clone()),
            self.effects(),
            flags(),
        )
    }
    async fn close(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema)
            .await
            .unwrap();
        self.root.close().await;
    }
    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}
#[tokio::test]
async fn postgres_premium_success_replay_refusal_and_bad_input() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let service = h.service();
    let ctx = context(&h.pool, h.actor).await;
    let no_mfa = rbac::CheckContext {
        mfa_verified: false,
        session_proof: None,
        require_staff_mfa: false,
        ..ctx
    };
    assert!(matches!(
        service
            .submit(no_mfa, request(h.target, Command::Grant { days: 1 }))
            .await,
        Err(Error::Denied)
    ));
    let req = request(h.target, Command::Grant { days: 30 });
    // Four eyes: the grant waits for a second staff member before any ledger row.
    assert!(service.submit(ctx, req.clone()).await.unwrap().pending);
    let replay = service.submit(ctx, req.clone()).await.unwrap();
    assert!(replay.replayed && replay.pending);
    assert_eq!(h.count("premium_ledger").await, 0);
    assert!(
        !service
            .approve(context(&h.pool, h.second).await, req.request_id)
            .await
            .unwrap()
            .pending
    );
    assert!(service.submit(ctx, req.clone()).await.unwrap().replayed);
    assert_eq!(h.count("premium_ledger").await, 1);
    let mut conflict = req.clone();
    conflict.reason = "Different support request".into();
    assert!(matches!(
        service.submit(ctx, conflict).await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        service
            .submit(ctx, request(h.target, Command::Grant { days: 0 }))
            .await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        service
            .submit(
                context(&h.pool, h.target).await,
                request(h.target, Command::Revoke)
            )
            .await,
        Err(Error::Denied)
    ));
    service
        .submit(ctx, request(h.target, Command::Revoke))
        .await
        .unwrap();
    assert!(matches!(
        service
            .submit(ctx, request(h.target, Command::Revoke))
            .await,
        Err(Error::Conflict)
    ));
    let mut short = request(h.target, Command::Grant { days: 1 });
    short.reason = "short".into();
    assert!(matches!(
        service.submit(ctx, short).await,
        Err(Error::Invalid)
    ));
    let unknown = request(Uuid::now_v7(), Command::Grant { days: 1 });
    assert!(matches!(
        service.submit(ctx, unknown).await,
        Err(Error::Denied)
    ));
    assert_eq!(h.count("premium_ledger").await, 2);
    let plain:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_log WHERE after::text LIKE '%Reviewed support request%')").fetch_one(&h.pool).await.unwrap();
    assert!(!plain);
    h.close().await;
}
#[test]
fn wallet_reversal_unit_requires_approval() {
    let command = Command::ReverseTransfer;
    assert!(command.approval());
    assert_eq!(command.permission(), rbac::Permission::ManageMarketplace);
    assert!(command.validate(flags()).is_ok());
    assert!(matches!(
        command.validate(Flags {
            wallet: false,
            ..flags()
        }),
        Err(Error::Disabled)
    ));
}

#[tokio::test]
async fn wallet_reversal_unit_rejects_bad_input_before_storage() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgresql://localhost/unused")
        .unwrap();
    // A closed pool makes any attempt to access storage fail immediately.
    pool.close().await;
    let service = Commerce::new(
        pool.clone(),
        Authority(pool.clone()),
        domain_effects(
            pool,
            flags(),
            None,
            oteryn_store::purchase::Settings::default(),
        ),
        flags(),
    );
    let context = rbac::CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    let valid = request(Uuid::now_v7(), Command::ReverseTransfer);
    for invalid in [
        Request {
            target: Uuid::nil(),
            ..valid.clone()
        },
        Request {
            request_id: Uuid::nil(),
            ..valid.clone()
        },
        Request {
            reason: "  short  ".into(),
            ..valid.clone()
        },
    ] {
        assert!(matches!(
            service.submit(context, invalid).await,
            Err(Error::Invalid)
        ));
    }
    assert!(matches!(
        service.approve(context, Uuid::nil()).await,
        Err(Error::Invalid)
    ));
}

#[tokio::test]
async fn postgres_wallet_four_eyes_atomicity_concurrency_and_revocation() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let s = h.service();
    let ctx = context(&h.pool, h.actor).await;
    let approver = context(&h.pool, h.second).await;
    assert!(matches!(
        s.submit(ctx, request(Uuid::now_v7(), Command::Adjust { amount: 1 }))
            .await,
        Err(Error::Denied)
    ));
    let req = request(h.target, Command::Adjust { amount: 50 });
    assert!(s.submit(ctx, req.clone()).await.unwrap().pending);
    assert_eq!(h.count("wallet_entries").await, 0);
    assert!(matches!(
        s.approve(ctx, req.request_id).await,
        Err(Error::Denied)
    ));
    let (a, b) = tokio::join!(
        s.approve(approver, req.request_id),
        s.approve(approver, req.request_id)
    );
    assert!(!a.unwrap().pending);
    assert!(!b.unwrap().pending);
    assert_eq!(h.count("wallet_entries").await, 1);
    let debit = request(h.target, Command::Adjust { amount: -51 });
    assert!(matches!(
        s.submit(ctx, debit.clone()).await,
        Err(Error::Conflict)
    ));
    // A request accepted before a competing debit must still recheck at approval.
    let debit = request(h.target, Command::Adjust { amount: -50 });
    s.submit(ctx, debit.clone()).await.unwrap();
    let other = request(h.target, Command::Adjust { amount: -1 });
    s.submit(ctx, other.clone()).await.unwrap();
    s.approve(approver, other.request_id).await.unwrap();
    assert!(matches!(
        s.approve(approver, debit.request_id).await,
        Err(Error::Conflict)
    ));
    assert_eq!(h.count("wallet_entries").await, 2);
    assert!(matches!(
        s.submit(ctx, request(h.target, Command::Adjust { amount: i64::MIN }))
            .await,
        Err(Error::Invalid)
    ));
    let req = request(h.target, Command::Adjust { amount: 1 });
    s.submit(ctx, req.clone()).await.unwrap();
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(h.actor)
        .execute(&h.pool)
        .await
        .unwrap();
    assert!(matches!(
        s.approve(approver, req.request_id).await,
        Err(Error::Denied)
    ));
    assert_eq!(h.count("wallet_entries").await, 2);
    h.close().await;
}
#[tokio::test]
async fn postgres_staff_approval_dispatches_the_unspent_purchase_lot_once()
-> Result<(), Box<dyn std::error::Error>> {
    staff_exact_lot_refund(false).await
}

#[tokio::test]
async fn postgres_staff_requeues_exhausted_sandbox_coin_refund()
-> Result<(), Box<dyn std::error::Error>> {
    staff_exact_lot_refund(true).await
}

fn sandbox_refund_settings(key: &str) -> Option<String> {
    Some(
        match key {
            "OTERYN_PAYMENTS_ENABLED"
            | "OTERYN_REFUNDS_ENABLED"
            | "PORTAL_COIN_PURCHASES_ENABLED" => "true",
            "OTERYN_ENV" => "testing",
            "OTERYN_PUBLIC_ORIGIN" => "https://staff.test",
            _ => return None,
        }
        .into(),
    )
}

async fn paid_sandbox_purchase(h: &Harness) -> Result<(Uuid, Uuid), sqlx::Error> {
    let intent = Uuid::now_v7();
    let order = Uuid::now_v7();
    let invoice = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES($1,$2,'test',$1::uuid::text,499,'PLN','succeeded')")
        .bind(intent).bind(h.target).execute(&h.pool).await?;
    sqlx::query(
        "INSERT INTO invoices(id,intent_id,account_id,amount,currency) VALUES($1,$2,$3,499,'PLN')",
    )
    .bind(invoice)
    .bind(intent)
    .bind(h.target)
    .execute(&h.pool)
    .await?;
    sqlx::query("WITH quote AS (
        INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
        VALUES(uuidv7(),$1,uuidv7(),100,499,'PLN',2,'testing',now()) RETURNING id,package_id
    ) INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,
              minor_units,currency,exponent,environment,payment_intent_id,state,code,receipt_id)
      SELECT $2,$1,uuidv7(),id,package_id,100,499,'PLN',2,'testing',$3,'paid','COIN_ORDER_PAID',$4 FROM quote")
        .bind(h.target).bind(order).bind(intent).bind(invoice).execute(&h.pool).await?;
    let mut tx = h.pool.begin().await?;
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(h.target)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'top_up',$2,100)",
    )
    .bind(intent)
    .bind(h.target)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta) VALUES(uuidv7(),$1,$2,100,0)")
        .bind(intent).bind(h.target).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,capture_id,
                                     method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
                 VALUES($1,$2,$3,'test',$3::uuid::text,'test:sandbox',true,now(),now(),0,'fixture',100,100)")
        .bind(order).bind(h.target).bind(intent).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok((intent, order))
}

async fn staff_exact_lot_refund(dead: bool) -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new().await.ok_or("PostgreSQL required")?;
    let (intent, order) = paid_sandbox_purchase(&h).await?;
    let dispatch = oteryn_payments::refund_policy::Dispatch::configured(
        h.pool.clone(),
        sandbox_refund_settings,
    )
    .ok_or("coin refund fixture must be enabled")?;
    let mut effects = domain_effects(
        h.pool.clone(),
        flags(),
        None,
        oteryn_store::purchase::Settings::default(),
    );
    effects.payments.coin_refunds = Some(dispatch.clone());
    let service = Commerce::new(h.pool.clone(), Authority(h.pool.clone()), effects, flags());
    let ledger = h.effects().wallet.with_coin_maturity(true);
    ledger
        .adjust(Uuid::now_v7(), h.target, -60, h.actor, "fixture spend")
        .await?;
    ledger
        .adjust(
            Uuid::now_v7(),
            h.target,
            500,
            h.actor,
            "unrelated fixture funds",
        )
        .await?;

    let first = context(&h.pool, h.actor).await;
    let second = context(&h.pool, h.second).await;
    assert!(matches!(
        service
            .submit(first, request(intent, Command::RefundCoins { coins: 41 }))
            .await,
        Err(Error::RefundPolicy(
            oteryn_payments::refund_policy::Refusal::ExceedsUnspent { available: 40 }
        ))
    ));
    let requested = request(intent, Command::RefundCoins { coins: 40 });
    assert!(service.submit(first, requested.clone()).await?.pending);
    assert!(matches!(
        service.approve(first, requested.request_id).await,
        Err(Error::Denied)
    ));
    assert_eq!(h.count("outbox").await, 0);
    assert!(!service.approve(second, requested.request_id).await?.pending);
    assert!(
        service
            .approve(second, requested.request_id)
            .await?
            .replayed
    );
    let app = commerce_app(&h, h.second, h.effects(), flags());
    let lookup = format!("/admin/commerce?intent={intent}");
    let html = commerce_get(&app, &lookup, StatusCode::OK).await;
    assert!(html.contains("<dt>Refund</dt><dd>Queued</dd>"));
    assert!(html.contains("<dt>Refund delivery job</dt><dd>Pending</dd>"));
    let jobs = oteryn_db::outbox::claim(&h.pool, 10, 60).await?;
    assert_eq!(jobs.len(), 1);
    let job = if dead {
        sqlx::query(
            "UPDATE outbox SET state='dead',attempts=max_attempts,leased_until=NULL WHERE id=$1",
        )
        .bind(jobs[0].id)
        .execute(&h.pool)
        .await?;
        assert!(matches!(
            reconcile::reconcile_dead_refunds_with_lookup(
                &h.pool,
                h.target,
                false,
                sandbox_refund_settings
            )
            .await,
            Err(Error::Denied)
        ));
        sqlx::query("UPDATE outbox SET payload=jsonb_set(payload,'{coins}','39') WHERE id=$1")
            .bind(jobs[0].id)
            .execute(&h.pool)
            .await?;
        assert!(
            reconcile::reconcile_dead_refunds_with_lookup(
                &h.pool,
                h.actor,
                false,
                sandbox_refund_settings
            )
            .await?
            .is_empty()
        );
        sqlx::query("UPDATE outbox SET payload=$2::jsonb WHERE id=$1")
            .bind(jobs[0].id)
            .bind(&jobs[0].payload)
            .execute(&h.pool)
            .await?;
        let listed = reconcile::reconcile_dead_refunds_with_lookup(
            &h.pool,
            h.actor,
            true,
            sandbox_refund_settings,
        )
        .await?;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].job, jobs[0].id);
        assert!(oteryn_db::outbox::claim(&h.pool, 10, 60).await?.is_empty());
        assert_eq!(
            reconcile::reconcile_dead_refunds_with_lookup(
                &h.pool,
                h.actor,
                false,
                sandbox_refund_settings
            )
            .await?,
            listed
        );
        assert!(
            reconcile::reconcile_dead_refunds_with_lookup(
                &h.pool,
                h.actor,
                false,
                sandbox_refund_settings
            )
            .await?
            .is_empty()
        );
        assert!(
            reconcile::reconcile_dead_refunds_with_lookup(&h.pool, h.actor, true, |_| None)
                .await?
                .is_empty()
        );
        let revived = oteryn_db::outbox::claim(&h.pool, 10, 60).await?;
        assert_eq!(revived.len(), 1);
        let revived = revived.into_iter().next().ok_or("revived refund job")?;
        assert_eq!(revived.id, jobs[0].id);
        assert_eq!(revived.payload, jobs[0].payload);
        revived
    } else {
        jobs[0].clone()
    };
    dispatch.deliver(&job).await?;
    dispatch.deliver(&job).await?;
    oteryn_db::outbox::finish(&h.pool, &job, None, false).await?;
    let html = commerce_get(&app, &lookup, StatusCode::OK).await;
    assert!(html.contains("<dt>Refund</dt><dd>Refunded</dd>"));
    assert!(html.contains("<dt>Refund delivery job</dt><dd>Completed</dd>"));
    let (remaining, code, audits, amount): (i64, String, i64, i64) = sqlx::query_as(
        "SELECT l.remaining,o.code,
                (SELECT count(*) FROM audit_log WHERE action='coin_purchase.refund_dispatched'),
                (SELECT (after->'amount'->>'minor_units')::bigint FROM audit_log
                 WHERE action='coin_purchase.refund_dispatched' AND request_id=$2)
         FROM coin_purchase_orders o JOIN wallet_purchase_lots l ON l.purchase_id=o.id WHERE o.id=$1",
    ).bind(order).bind(requested.request_id).fetch_one(&h.pool).await?;
    assert_eq!(
        (remaining, code.as_str(), audits, amount),
        (0, "COIN_ORDER_PARTIALLY_REFUNDED", 1, 199)
    );
    assert_eq!(ledger.balance(h.target).await?.available, 500);
    h.close().await;
    Ok(())
}

async fn paid_coin_purchase(h: &Harness) -> Result<(Uuid, Uuid), sqlx::Error> {
    paid_coin_purchase_in(h, 499, "PLN", 2).await
}

async fn paid_coin_purchase_in(
    h: &Harness,
    minor_units: i64,
    currency: &str,
    exponent: i16,
) -> Result<(Uuid, Uuid), sqlx::Error> {
    let intent = Uuid::now_v7();
    let order = Uuid::now_v7();
    let invoice = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES($1,$2,'test',$1::uuid::text,$3,$4,'succeeded')")
        .bind(intent).bind(h.target).bind(minor_units).bind(currency).execute(&h.pool).await?;
    sqlx::query(
        "INSERT INTO invoices(id,intent_id,account_id,amount,currency) VALUES($1,$2,$3,$4,$5)",
    )
    .bind(invoice)
    .bind(intent)
    .bind(h.target)
    .bind(minor_units)
    .bind(currency)
    .execute(&h.pool)
    .await?;
    sqlx::query("WITH quote AS (
        INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
        VALUES(uuidv7(),$1,uuidv7(),100,$5,$6,$7,'testing',now())
        RETURNING id,package_id,minor_units,currency,exponent
    ) INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,
              minor_units,currency,exponent,environment,payment_intent_id,state,code,receipt_id)
      SELECT $2,$1,uuidv7(),id,package_id,100,minor_units,currency,exponent,'testing',$3,'paid','COIN_ORDER_PAID',$4 FROM quote")
        .bind(h.target).bind(order).bind(intent).bind(invoice)
        .bind(minor_units).bind(currency).bind(exponent).execute(&h.pool).await?;
    let mut tx = h.pool.begin().await?;
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(h.target)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'top_up',$2,100)",
    )
    .bind(intent)
    .bind(h.target)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta) VALUES(uuidv7(),$1,$2,100,0)")
        .bind(intent).bind(h.target).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,capture_id,
                                     method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
                 VALUES($1,$2,$3,'test',$3::uuid::text,'test:sandbox',true,now(),now(),0,'fixture',100,100)")
        .bind(order).bind(h.target).bind(intent).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok((intent, order))
}

#[tokio::test]
async fn postgres_native_refund_approval_displays_stored_exponent() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let (intent, _) = paid_coin_purchase_in(&h, 250, "EUR", 3).await.unwrap();
    let app = |actor| {
        let mut effects = domain_effects(
            h.pool.clone(),
            flags(),
            None,
            oteryn_store::purchase::Settings::default(),
        );
        effects.payments.coin_refunds = Some(native_refund_dispatch(&h).unwrap());
        router(
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            effects,
            flags(),
        )
    };
    let proposer = app(h.actor);
    let (cookie, csrf) = login(proposer.clone()).await;
    let id = Uuid::now_v7();
    let response = proposer
        .oneshot(
            HttpRequest::post("/admin/commerce/refund-coins")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&target={intent}&request_id={id}&amount=100&reason=refund_requested"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let form = format!(r#"action="/admin/commerce/approvals/{id}""#);
    let reviewer = app(h.second);
    for (language, label) in [("en", "Refund amount"), ("pl", "Kwota zwrotu")] {
        let response = reviewer
            .clone()
            .oneshot(
                HttpRequest::get("/admin/commerce")
                    .header("host", "staff.test")
                    .header("accept-language", language)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let html = payment_review_html(response).await;
        let approval_form = html
            .split_once(&form)
            .expect("approval form")
            .1
            .split_once("</form>")
            .expect("approval form end")
            .0;
        // The EUR order was stored with three minor-unit digits.
        assert!(
            approval_form.contains(&format!("<p>{label}: 0.250 EUR</p>")),
            "{language}: {approval_form}"
        );
    }
    h.close().await;
}

fn payment_review_app(h: &Harness) -> axum::Router {
    router(
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(h.actor, h.pool.clone()),
        Authority(h.pool.clone()),
        h.effects(),
        flags(),
    )
}

async fn payment_review_get(app: &axum::Router, query: &str) -> axum::response::Response {
    app.clone()
        .oneshot(
            HttpRequest::get(format!("/admin/commerce/reconcile?lang=en&{query}"))
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn payment_review_html(response: axum::response::Response) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

#[tokio::test]
async fn postgres_staff_refund_final_lease_expiry_needs_review_until_dispatched() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let (operation, payment) = queued_refund(&h).await;
    let app = payment_review_app(&h);
    let queue_query = format!("id={payment}&queue=true");
    let set_job = async |sql: &'static str| {
        let updated = sqlx::query(sql)
            .bind(payment.to_string())
            .execute(&h.pool)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(updated, 1);
    };
    // The final attempt is still leased: the worker may yet finish it.
    set_job(
        "UPDATE outbox SET state='running',attempts=max_attempts,
         leased_until=now()+interval '1 hour' WHERE kind='commerce.refund' AND idempotency_key=$1",
    )
    .await;
    assert_eq!(
        payment_review_get(&app, &queue_query).await.status(),
        StatusCode::NOT_FOUND
    );
    // No worker reclaims an expired final lease, so it needs a review.
    set_job(
        "UPDATE outbox SET leased_until=now()-interval '1 second'
         WHERE kind='commerce.refund' AND idempotency_key=$1",
    )
    .await;
    let expired = payment_review_html(payment_review_get(&app, &queue_query).await).await;
    assert!(expired.contains("Provider delivery attempts exhausted"));
    // A committed dispatch keeps both the expired and the dead job out of the queue.
    sqlx::query(
        "UPDATE commerce_refunds SET state='done',provider_reference='provider-ref'
         WHERE operation_id=$1",
    )
    .bind(operation)
    .execute(&h.pool)
    .await
    .unwrap();
    assert_eq!(
        payment_review_get(&app, &queue_query).await.status(),
        StatusCode::NOT_FOUND
    );
    set_job(
        "UPDATE outbox SET state='dead',leased_until=NULL
         WHERE kind='commerce.refund' AND idempotency_key=$1",
    )
    .await;
    assert_eq!(
        payment_review_get(&app, &queue_query).await.status(),
        StatusCode::NOT_FOUND
    );
    h.close().await;
}

#[tokio::test]
async fn postgres_native_refund_review_rejects_stale_disposition_evidence() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let (intent, order) = paid_coin_purchase(&h).await.unwrap();
    let dispatch = native_refund_dispatch(&h).unwrap();
    let request = Uuid::now_v7();
    let mut tx = h.pool.begin().await.unwrap();
    let refund = dispatch
        .queue_in(&mut tx, intent, request, Some(40), h.actor, Some(h.target))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query(
        "UPDATE outbox SET state='running', attempts=max_attempts,
         leased_until=now()+interval '1 hour' WHERE idempotency_key=$1",
    )
    .bind(order.to_string())
    .execute(&h.pool)
    .await
    .unwrap();

    let app = payment_review_app(&h);
    let detail_query = format!("id={intent}");
    let queue_query = format!("{detail_query}&queue=true");
    assert_eq!(
        payment_review_get(&app, &queue_query).await.status(),
        StatusCode::NOT_FOUND
    );
    sqlx::query(
        "UPDATE outbox SET leased_until=now()-interval '1 second' WHERE idempotency_key=$1",
    )
    .bind(order.to_string())
    .execute(&h.pool)
    .await
    .unwrap();
    let expired = payment_review_html(payment_review_get(&app, &queue_query).await).await;
    assert!(expired.contains("Provider delivery attempts exhausted"));
    sqlx::query("UPDATE outbox SET state='dead', leased_until=NULL WHERE idempotency_key=$1")
        .bind(order.to_string())
        .execute(&h.pool)
        .await
        .unwrap();

    // A dead job for the same order cannot stand in for the booked request.
    for (job_request, expected) in [
        (Uuid::now_v7(), StatusCode::NOT_FOUND),
        (request, StatusCode::OK),
    ] {
        sqlx::query(
            "UPDATE outbox SET payload=jsonb_set(payload,'{request_id}',to_jsonb($2::uuid))
             WHERE idempotency_key=$1",
        )
        .bind(order.to_string())
        .bind(job_request)
        .execute(&h.pool)
        .await
        .unwrap();
        assert_eq!(
            payment_review_get(&app, &queue_query).await.status(),
            expected
        );
    }

    let detail = payment_review_get(&app, &queue_query).await;
    let cookie = detail.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let detail = payment_review_html(detail).await;
    fn field<'a>(html: &'a str, name: &str) -> &'a str {
        html.split_once(&format!("name=\"{name}\" value=\""))
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
    }
    let csrf = field(&detail, "_csrf");
    let stale = field(&detail, "version");
    let review_id = Uuid::now_v7();
    let post = |version| {
        HttpRequest::post("/admin/commerce/reconcile?lang=en")
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={csrf}&request_id={review_id}&id={intent}&version={version}&reason=evidence_reviewed")))
            .unwrap()
    };

    // Simulate a verified provider refusal during recovery. Keep the order and
    // job generations unchanged to isolate the effect of the append-only disposition.
    let mut tx = h.pool.begin().await.unwrap();
    wallet::finish_purchase_refund_in(&mut tx, h.target, request, refund.coins, true)
        .await
        .unwrap();
    sqlx::query("INSERT INTO audit_log(action,target,before,after,request_id)
                 VALUES('coin_purchase.refund_refused',$1,'null',
                        jsonb_build_object('coins',$2::bigint,'amount',$3::jsonb,'provider_reference','refused-fixture'),$4)")
        .bind(order.to_string()).bind(refund.coins).bind(serde_json::to_value(refund.amount).unwrap())
        .bind(request).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        app.clone().oneshot(post(stale)).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(h.count("commerce_operations").await, 0);
    assert_eq!(
        payment_review_get(&app, &queue_query).await.status(),
        StatusCode::NOT_FOUND
    );
    let refused = payment_review_html(payment_review_get(&app, &detail_query).await).await;
    assert!(refused.contains("Refund refused by provider"));
    assert!(!refused.contains("Refund settlement verified"));
    assert!(!refused.contains("1.99 PLN"));
    assert_eq!(
        app.oneshot(post(field(&refused, "version")))
            .await
            .unwrap()
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(h.count("commerce_operations").await, 1);
    h.close().await;
}

#[tokio::test]
async fn postgres_staff_refund_requires_fresh_approval_when_quote_changes()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_payments::refund_policy::{Dispatch, Refund};

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new().await.ok_or("PostgreSQL required")?;
    let (intent, order) = paid_sandbox_purchase(&h).await?;
    let app_for = |actor, flags: Flags| {
        let mut effects = domain_effects(
            h.pool.clone(),
            flags,
            None,
            oteryn_store::purchase::Settings::default(),
        );
        effects.payments.coin_refunds = Dispatch::configured(h.pool.clone(), |key| {
            if key == "OTERYN_REFUNDS_ENABLED" && !flags.refunds {
                return None;
            }
            sandbox_refund_settings(key)
        });
        router(
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            effects,
            flags,
        )
    };
    let proposer = app_for(h.actor, flags());
    let (proposer_cookie, proposer_csrf) = login(proposer.clone()).await;
    let post = |path: &str, cookie: &str, language: &str, form: String| {
        HttpRequest::post(format!("/admin/commerce/{path}"))
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", cookie)
            .header("accept-language", language)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap()
    };
    let propose = |id, coins| {
        post(
            "refund-coins",
            &proposer_cookie,
            "en",
            format!(
                "_csrf={proposer_csrf}&request_id={id}&target={intent}&amount={coins}&reason=Reviewed+support+request"
            ),
        )
    };
    assert_eq!(
        proposer
            .clone()
            .oneshot(propose(Uuid::now_v7(), 0))
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let old = Uuid::now_v7();
    assert_eq!(
        proposer.clone().oneshot(propose(old, 75)).await?.status(),
        StatusCode::SEE_OTHER
    );
    let old_approval = format!("approvals/{old}");
    assert_eq!(
        proposer
            .oneshot(post(
                &old_approval,
                &proposer_cookie,
                "en",
                format!("_csrf={proposer_csrf}&reason=refund_verified"),
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    // Seed the durable inputs left by an applied external refund. The
    // sandbox dispatch fixture uses the same journal and price calculation.
    let ledger = h.effects().wallet.with_coin_maturity(true);
    let mut reversal = h.pool.begin().await?;
    let debited = wallet::bazaar_funding::reverse_purchase_in(
        &mut reversal,
        Uuid::now_v7(),
        h.target,
        order,
        25,
    )
    .await?;
    assert_eq!(debited, 25);
    sqlx::query(
        "WITH event AS (
             INSERT INTO stripe_events(event_id,body_sha256,outcome)
             VALUES('evt_external_refund',decode(repeat('00',32),'hex'),'applied') RETURNING event_id
         )
         INSERT INTO coin_capture_reversals
             (id,order_id,event_id,payer,phase,dispute_debit_proven,minor_units,coins,allocated,debited)
         SELECT uuidv7(),$1,event_id,$2,'refund',false,126,25,0,25 FROM event",
    )
    .bind(order)
    .bind(h.target)
    .execute(&mut *reversal)
    .await?;
    reversal.commit().await?;

    let approver = app_for(h.second, flags());
    let (cookie, csrf) = login(approver.clone()).await;
    let approve_old = |language| {
        post(
            &old_approval,
            &cookie,
            language,
            format!("_csrf={csrf}&reason=refund_verified"),
        )
    };
    let queue = |language: &str| {
        HttpRequest::get("/admin/commerce")
            .header("host", "staff.test")
            .header("cookie", &cookie)
            .header("accept-language", language)
            .body(Body::empty())
            .unwrap()
    };
    let off = app_for(
        h.second,
        Flags {
            refunds: false,
            ..flags()
        },
    );
    let response = off.clone().oneshot(queue("en")).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
    assert!(html.contains("action=\"/admin/commerce/grant\""));
    assert!(!html.contains("action=\"/admin/commerce/refund"));
    assert!(!html.contains(&old_approval));
    assert_eq!(
        off.oneshot(approve_old("en")).await?.status(),
        StatusCode::NOT_FOUND
    );
    let off_proposer = app_for(
        h.actor,
        Flags {
            refunds: false,
            ..flags()
        },
    );
    assert_eq!(
        off_proposer
            .oneshot(propose(Uuid::now_v7(), 75))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        approver
            .clone()
            .oneshot(post(&old_approval, &cookie, "en", String::new()))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    for (language, label, conflict) in [
        ("en", "Refund amount", "Change conflict"),
        ("pl", "Kwota zwrotu", "Konflikt zmian"),
    ] {
        let response = approver.clone().oneshot(queue(language)).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
        assert!(html.contains(&old_approval));
        assert!(html.contains(&format!("<p>{label}: 3.74 PLN</p>")));
        let response = approver.clone().oneshot(approve_old(language)).await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let html = String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
        assert!(html.contains(conflict), "{html}");
    }
    let (review, pending, debits, approvals): (Value, bool, i64, i64) = sqlx::query_as(
        "SELECT review, result IS NULL AND approved_by IS NULL,
             (SELECT count(*) FROM wallet_operations WHERE id=$1),
             (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='commerce.approved')
         FROM commerce_operations WHERE id=$1",
    )
    .bind(old)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(review, json!({"coins":75,"amount":374,"currency":"PLN"}));
    assert!(pending);
    assert_eq!((debits, approvals, h.count("outbox").await), (0, 0, 0));
    assert_eq!(ledger.balance(h.target).await?.available, 75);

    assert_eq!(
        approver
            .clone()
            .oneshot(post(
                &format!("cancellations/{old}"),
                &cookie,
                "en",
                format!("_csrf={csrf}&reason=refund_withdrawn"),
            ))
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let fresh = Uuid::now_v7();
    assert_eq!(
        app_for(h.actor, flags())
            .oneshot(propose(fresh, 75))
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let response = approver.clone().oneshot(queue("en")).await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
    let fresh_approval = format!("approvals/{fresh}");
    assert!(html.contains(&fresh_approval));
    assert!(html.contains("<p>Refund amount: 3.73 PLN</p>"));
    assert!(!html.contains(&old_approval));
    for _ in 0..2 {
        assert_eq!(
            approver
                .clone()
                .oneshot(post(
                    &fresh_approval,
                    &cookie,
                    "en",
                    format!("_csrf={csrf}&reason=refund_verified"),
                ))
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
    }
    let (review, result): (Value, Value) =
        sqlx::query_as("SELECT review,result FROM commerce_operations WHERE id=$1")
            .bind(fresh)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(review, json!({"coins":75,"amount":373,"currency":"PLN"}));
    assert_eq!(
        result,
        json!({"intent":intent,"queued":true,"coins":75,"amount":373,"currency":"PLN"})
    );
    let worker_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(
            h.pool
                .connect_options()
                .as_ref()
                .clone()
                .options([("search_path", h.schema.as_str())]),
        )
        .await?;
    let jobs = oteryn_db::outbox::claim(&worker_pool, 10, 60).await?;
    let [job] = jobs.as_slice() else {
        return Err("expected one refund job".into());
    };
    let refund: Refund = serde_json::from_str(&job.payload)?;
    assert_eq!(refund.request_id, fresh);
    assert_eq!(
        (
            refund.coins,
            refund.amount.minor_units,
            refund.amount.currency.as_str()
        ),
        (75, 373, "PLN")
    );
    let worker = Dispatch::configured_delivery(worker_pool.clone(), sandbox_refund_settings)
        .ok_or("refund worker must be enabled")?;
    worker.deliver(job).await?;
    worker.deliver(job).await?;
    let (state, payouts): (String, Vec<i64>) = sqlx::query_as(
        "SELECT state, ARRAY(SELECT (after->'amount'->>'minor_units')::bigint FROM audit_log
                       WHERE action='coin_purchase.refund_dispatched') FROM coin_purchase_orders WHERE id=$1",
    ).bind(order).fetch_one(&h.pool).await?;
    assert_eq!((state.as_str(), payouts), ("refunded", vec![373]));
    assert_eq!(ledger.balance(h.target).await?.available, 0);
    worker_pool.close().await;
    h.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_payments_review_and_refund_queue_without_forged_settlement() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let s = h.service();
    let ctx = context(&h.pool, h.actor).await;
    let approver = context(&h.pool, h.second).await;
    let payment = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES ($1,$2,'test',$3,100,'PLN','succeeded')").bind(payment).bind(h.target).bind(format!("test:{payment}")).execute(&h.pool).await.unwrap();
    let review = request(payment, Command::Reconcile);
    s.submit(ctx, review.clone()).await.unwrap();
    assert!(s.submit(ctx, review).await.unwrap().replayed);
    let refund = request(payment, Command::Refund);
    s.submit(ctx, refund.clone()).await.unwrap();
    assert_eq!(h.count("commerce_refunds").await, 0);
    assert!(matches!(
        s.approve(ctx, refund.request_id).await,
        Err(Error::Denied)
    ));
    s.approve(approver, refund.request_id).await.unwrap();
    assert_eq!(h.count("commerce_refunds").await, 1);
    assert_eq!(h.count("outbox").await, 1);
    let jobs = oteryn_db::outbox::claim(&h.pool, 10, 60).await.unwrap();
    assert_eq!(jobs.len(), 1);
    let delivery = RefundDelivery {
        pool: h.pool.clone(),
        adapter: h.effects().payments,
    };
    delivery.run(&jobs[0]).await.unwrap();
    delivery.run(&jobs[0]).await.unwrap();
    let mut invalid = jobs[0].clone();
    invalid.payload = "{}".into();
    assert!(matches!(delivery.run(&invalid).await, Err(Error::Invalid)));
    oteryn_db::outbox::finish(&h.pool, &jobs[0], None, false)
        .await
        .unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM payment_intents WHERE id=$1")
        .bind(payment)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(state, "succeeded");
    let duplicate = request(payment, Command::Refund);
    s.submit(ctx, duplicate.clone()).await.unwrap();
    assert!(matches!(
        s.approve(approver, duplicate.request_id).await,
        Err(Error::Conflict)
    ));
    assert_eq!(h.count("outbox").await, 1);
    assert!(matches!(
        s.submit(ctx, request(Uuid::now_v7(), Command::Reconcile))
            .await,
        Err(Error::Invalid)
    ));
    sqlx::query("UPDATE payment_intents SET state='pending' WHERE id=$1")
        .bind(payment)
        .execute(&h.pool)
        .await
        .unwrap();
    let pending = request(payment, Command::Refund);
    assert!(matches!(s.submit(ctx, pending).await, Err(Error::Conflict)));
    h.close().await;
}
#[tokio::test]
async fn default_flags_and_host_deny_without_database() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    let app = router(
        pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(Uuid::now_v7(), pool.clone()),
        Authority(pool.clone()),
        PendingEffects,
        Flags::default(),
    );
    let response = app
        .oneshot(
            HttpRequest::get("/admin/commerce")
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let s = Commerce::new(
        pool.clone(),
        Authority(pool),
        PendingEffects,
        Flags::default(),
    );
    assert!(matches!(
        s.submit(
            rbac::CheckContext {
                mfa_verified: true,
                ..rbac::CheckContext::new(Uuid::now_v7())
            },
            request(Uuid::now_v7(), Command::Refund)
        )
        .await,
        Err(Error::Disabled)
    ));
    assert!(serde_json::from_str::<Command>(r#"{"kind":"grant","days":2,"extra":true}"#).is_err());
}
#[tokio::test]
async fn postgres_http_forms_localization_csrf_permissions_and_input() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let app = router(
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(h.actor, h.pool.clone()),
        Authority(h.pool.clone()),
        h.effects(),
        flags(),
    );
    let response = app
        .clone()
        .oneshot(
            HttpRequest::get("/admin/commerce")
                .header("host", "staff.test")
                .header("accept-language", "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    if let Ok(path) = std::env::var("PORTAL_COMMERCE_RENDER_PATH") {
        std::fs::write(path, &html).unwrap();
    }
    let polish = app
        .clone()
        .oneshot(
            HttpRequest::get("/admin/commerce?lang=pl")
                .header("host", "staff.test")
                .header("accept-language", "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // Admin navigation links carry the site-wide locale parameter.
    assert_eq!(polish.status(), StatusCode::OK);
    assert_eq!(polish.headers()["content-language"], "pl");
    let polish =
        String::from_utf8(to_bytes(polish.into_body(), 200000).await.unwrap().to_vec()).unwrap();
    assert!(polish.contains("Nadaj premium"));
    assert!(html.contains("Grant premium"));
    assert!(html.contains("op-input"));
    for command in ["grant", "revoke", "adjust", "refund"] {
        assert!(html.contains(&format!(r#"action="/admin/commerce/{command}""#)));
    }
    assert!(html.contains(r#"action="/admin/commerce#payment-qualification""#));
    let token = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let body = format!(
        "_csrf={token}&request_id={}&target={}&days=30&reason=Reviewed+support+request",
        Uuid::now_v7(),
        h.target
    );
    for (input, status) in [
        (body.clone(), StatusCode::SEE_OTHER),
        (
            body.replace("days=30", "days=0"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (body.replace(token, "bad"), StatusCode::FORBIDDEN),
    ] {
        let response = app
            .clone()
            .oneshot(
                HttpRequest::post("/admin/commerce/grant")
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(input))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    let response = app
        .oneshot(
            HttpRequest::get("/admin/commerce")
                .header("host", "wrong.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    h.close().await;
}

#[tokio::test]
async fn postgres_catalog_activation_requires_matching_request_and_distinct_approver() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("local PostgreSQL required");
    let artifact = include_str!("../../../store/tests/fixtures/game-runtime-catalogue.json");
    let mut revisions = Vec::new();
    for source in [
        artifact.to_owned(),
        artifact.replace("\"price\": 25", "\"price\": 26"),
    ] {
        let catalog = oteryn_store::catalog::Catalog::parse(source.as_bytes()).unwrap();
        sqlx::query("INSERT INTO store_price_list_imports(catalog_revision,canonical_bytes,imported_by) VALUES($1,$2,$3)")
            .bind(catalog.revision())
            .bind(catalog.canonical_bytes())
            .bind(h.target)
            .execute(&h.pool)
            .await
            .unwrap();
        revisions.push(catalog.revision().to_owned());
    }
    let [revision, other] = revisions.as_slice() else {
        panic!("expected two revisions")
    };
    let router = |account| {
        crate::web::guarded(
            panels::catalog::activation(h.pool.clone()),
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(account, h.pool.clone()),
            Authority(h.pool.clone()),
            rbac::Permission::ActivateStoreCatalog,
        )
        .layer(axum::Extension(oteryn_ui::Registry::default().chrome(
            "en",
            "/admin/store-activation",
            oteryn_ui::Account::Anonymous,
        )))
    };
    let apps = [router(h.actor), router(h.second), router(h.target)];
    let mut sessions = Vec::new();
    for account in [h.actor, h.second, h.target] {
        let (proof, cookie) = crate::test_staff::proof_with_cookie(&h.pool, account)
            .await
            .unwrap();
        let token: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(proof.session_hash.as_slice())
                .fetch_one(&h.pool)
                .await
                .unwrap();
        sessions.push((cookie, token));
    }
    let base = "/admin/store-activation";
    let get = |actor: usize| {
        apps[actor].clone().oneshot(
            HttpRequest::get(base)
                .header("host", "staff.test")
                .header("cookie", &sessions[actor].0)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let post = |actor: usize, form: &str, csrf: bool| {
        let (cookie, token) = &sessions[actor];
        let token = if csrf { token.as_str() } else { "bad" };
        apps[actor].clone().oneshot(
            HttpRequest::post(base)
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={token}&{form}")))
                .unwrap(),
        )
    };
    let form = format!("current=&revision={revision}&generation=0&reason=game_catalog_verified");
    assert_eq!(
        post(0, &form, true).await.unwrap().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let missing = format!("{form}&request={}", Uuid::now_v7());
    assert_eq!(
        post(1, &missing, true).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let new = format!("{form}&request=new");
    let submit_page = to_bytes(get(0).await.unwrap().into_body(), 200_000)
        .await
        .unwrap();
    assert!(
        std::str::from_utf8(&submit_page)
            .unwrap()
            .contains("name=\"request\" value=\"new\"")
    );
    for _ in 0..2 {
        assert_eq!(
            post(0, &new, true).await.unwrap().status(),
            StatusCode::SEE_OTHER
        );
    }
    let request: Uuid =
        sqlx::query_scalar("SELECT request_id FROM store_catalog_browser_activation_requests")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(
        h.count("store_catalog_browser_activation_requests").await,
        1
    );

    let approval_page = to_bytes(get(1).await.unwrap().into_body(), 200_000)
        .await
        .unwrap();
    assert!(
        std::str::from_utf8(&approval_page)
            .unwrap()
            .contains(&format!("name=\"request\" value=\"{request}\""))
    );
    let approve = format!("{form}&request={request}");
    for (actor, body, csrf, status) in [
        (0, approve.clone(), true, StatusCode::FORBIDDEN),
        (2, approve.clone(), true, StatusCode::FORBIDDEN),
        (1, approve.clone(), false, StatusCode::FORBIDDEN),
        (
            1,
            approve.replace(revision, other),
            true,
            StatusCode::CONFLICT,
        ),
        (
            1,
            approve.replace("generation=0", "generation=1"),
            true,
            StatusCode::CONFLICT,
        ),
        (
            1,
            format!("{form}&request=bad"),
            true,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(post(actor, &body, csrf).await.unwrap().status(), status);
    }
    assert_eq!(h.count("store_catalog_activations").await, 0);
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT catalog_revision FROM store_active_catalog WHERE id=1"
        )
        .fetch_one(&h.pool)
        .await
        .unwrap(),
        None
    );

    let (first, second) = tokio::join!(post(1, &approve, true), post(1, &approve, true));
    let mut statuses = [first.unwrap().status(), second.unwrap().status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::SEE_OTHER, StatusCode::CONFLICT]);
    assert_eq!(h.count("store_catalog_activations").await, 1);
    let active: (String, Uuid) =
        sqlx::query_as("SELECT catalog_revision,activated_by FROM store_active_catalog WHERE id=1")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(active, (revision.clone(), h.second));
    let audit: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT action,actor FROM audit_log WHERE request_id=$1 AND staff_reason='game_catalog_verified' ORDER BY action",
    ).bind(request).fetch_all(&h.pool).await.unwrap();
    assert_eq!(
        audit,
        [
            ("store.catalog.activated".into(), h.second),
            ("store.catalog.activation_requested".into(), h.actor),
        ]
    );
    h.close().await;
}

#[tokio::test]
async fn postgres_catalog_rolls_back_an_older_revision_with_approval_and_generation_fence()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_store::catalog::{Catalog, insert_revision};

    const ROUTE: &str = "/admin/store-activation?lang=en";
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new().await.ok_or("PostgreSQL required")?;
    let mut revisions = Vec::new();
    let mut conn = h.pool.acquire().await?;
    for price in 1..=12 {
        let catalog = Catalog::parse(&serde_json::to_vec(&serde_json::json!({
            "schema": "OTERYN_STORE_RUNTIME_CATALOGUE/v1",
            "source": {},
            "offers": [{
                "key": "store:charm-expansion", "category": "test", "title": "Charm Expansion",
                "price": price, "currency": "TIBIA_COIN", "unlock_key": "charm-expansion",
                "source_line": 1
            }]
        }))?)?;
        assert!(insert_revision(&mut conn, &catalog, h.target).await?);
        revisions.push(catalog.revision().to_owned());
    }
    drop(conn);

    let older = &revisions[0];
    let current = &revisions[11];
    let app_for = |actor| {
        crate::web::guarded(
            panels::catalog::activation(h.pool.clone()),
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            rbac::Permission::ActivateStoreCatalog,
        )
        .layer(axum::Extension(oteryn_ui::Chrome::default()))
    };
    let app = app_for(h.actor);
    let first = app
        .clone()
        .oneshot(
            HttpRequest::get(ROUTE)
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(first.status(), StatusCode::OK);
    let cookie = first.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .unwrap();
    let cookie = cookie.to_owned();
    let first = String::from_utf8(to_bytes(first.into_body(), 200_000).await?.to_vec())?;
    let csrf = first
        .split_once("name=\"_csrf\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let second_app = app_for(h.second);
    let (proof, second_cookie) = crate::test_staff::proof_with_cookie(&h.pool, h.second).await?;
    let second_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
            .bind(proof.session_hash.as_slice())
            .fetch_one(&h.pool)
            .await?;
    let post = async |app: &axum::Router,
                      cookie: &str,
                      current: &str,
                      revision: &str,
                      generation: &str,
                      reason: &str,
                      token: &str,
                      request: &str| {
        app.clone()
            .oneshot(
                HttpRequest::post(ROUTE)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={token}&current={current}&revision={revision}&generation={generation}&reason={reason}&request={request}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    };

    let reason = "game_catalog_verified";
    let activate = async |previous: &str, revision: &str, generation: &str| {
        assert_eq!(
            post(
                &app, &cookie, previous, revision, generation, reason, csrf, "new"
            )
            .await,
            StatusCode::SEE_OTHER
        );
        let id: Uuid = sqlx::query_scalar(
            "SELECT request_id FROM store_catalog_browser_activation_requests
             WHERE generation=$1 AND catalog_revision=$2",
        )
        .bind(generation.parse::<i64>().unwrap())
        .bind(revision)
        .fetch_one(&h.pool)
        .await
        .unwrap();
        assert_eq!(
            post(
                &second_app,
                &second_cookie,
                previous,
                revision,
                generation,
                reason,
                &second_csrf,
                &id.to_string()
            )
            .await,
            StatusCode::SEE_OTHER
        );
        id
    };
    // Seed activation history through the same guarded write path used for rollback.
    activate("", older, "0").await;
    activate(older, current, "1").await;
    let get = async |uri: &str| {
        app.clone()
            .oneshot(
                HttpRequest::get(uri)
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    };
    let latest = get(ROUTE).await;
    let latest = String::from_utf8(to_bytes(latest.into_body(), 200_000).await?.to_vec())?;
    assert!(!latest.contains(older));
    let next = latest
        .split_once("rel=\"next\" href=\"")
        .expect("older revisions must be reachable")
        .1
        .split('"')
        .next()
        .unwrap()
        .replace("&amp;", "&");
    let older_url = format!("/admin/store-activation{next}");
    let page = get(&older_url).await;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 200_000).await?.to_vec())?;
    assert!(html.contains("store:charm-expansion · 12 → 1</li>"));
    assert!(html.contains(&format!("name=\"revision\" value=\"{older}\"")));
    assert!(html.contains(&format!("name=\"current\" value=\"{current}\"")));
    let generation = html
        .split_once("name=\"generation\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    assert!(!html.contains("rel=\"next\""));
    assert_eq!(
        get(&format!("{ROUTE}&before=bad")).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        app_for(h.target)
            .oneshot(
                HttpRequest::get(&older_url)
                    .header("host", "staff.test")
                    .body(Body::empty())?
            )
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &app,
            &cookie,
            current,
            older,
            generation,
            "unapproved",
            csrf,
            "new"
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(
            &app, &cookie, current, older, generation, reason, "bad", "new"
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &app,
            &cookie,
            current,
            &"0".repeat(64),
            generation,
            reason,
            csrf,
            "new"
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(h.count("store_catalog_activations").await, 2);

    // This listener is a separate actor from both staff sessions.
    #[derive(Clone)]
    struct NoNativeSession;
    impl wallet::native_intent::Authenticator for NoNativeSession {
        async fn session(&self, _: &str) -> Option<wallet::native_intent::Session> {
            None
        }
        async fn verify_totp(
            &self,
            _: &mut PgConnection,
            _: Uuid,
            _: &str,
        ) -> Result<bool, sqlx::Error> {
            Ok(false)
        }
    }
    let settings = oteryn_store::purchase::Settings::from_lookup(|key| {
        Some(match key {
            "PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED"
            | "PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED" => "true".into(),
            "OTERYN_ENV" => "testing".into(),
            "PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY" => "game".into(),
            "PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY" => "store.oteryn.internal".into(),
            "PRODUCTS_ENTITLEMENTS_STORE_V2_CAPABILITY" => serde_json::json!({
                "contract_version": 2,
                "peer_identity": "store.oteryn.internal",
                "source_authority": "game",
                "world_id": Uuid::now_v7(),
                "catalog_revision": current,
            })
            .to_string(),
            _ => return None,
        })
    });
    let listener = oteryn_store::purchase::http::router_with_native(
        oteryn_store::purchase::database(h.pool.clone(), settings, false),
        vec![],
        true,
        NoNativeSession,
    )
    .await;
    assert_eq!(
        post(
            &app, &cookie, current, older, generation, reason, csrf, "new"
        )
        .await,
        StatusCode::SEE_OTHER
    );
    let pending: Uuid = sqlx::query_scalar(
        "SELECT request_id FROM store_catalog_browser_activation_requests WHERE generation=$1 AND catalog_revision=$2",
    ).bind(generation.parse::<i64>()?).bind(older).fetch_one(&h.pool).await?;
    let audit_before = h.count("audit_log").await;
    for locale in ["en", "pl"] {
        let response = second_app.clone().oneshot(
            HttpRequest::post(format!("/admin/store-activation?lang={locale}"))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &second_cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={second_csrf}&current={current}&revision={older}&generation={generation}&reason={reason}&request={pending}"
                )))?,
        ).await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let html = String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
        assert!(html.contains(&format!(r#"<html lang="{locale}""#)));
    }
    let active: String =
        sqlx::query_scalar("SELECT catalog_revision FROM store_active_catalog WHERE id=1")
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(&active, current);
    assert_eq!(h.count("store_catalog_activations").await, 2);
    assert_eq!(h.count("audit_log").await, audit_before);
    drop(listener);
    // Wait for PostgreSQL to observe the listener connection closing.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let pinned: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE locktype='advisory' AND classid=29 AND objid='store_active_catalog'::regclass::oid AND objsubid=2 AND mode='ShareLock')",
            ).fetch_one(&h.pool).await?;
            if !pinned {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await??;

    let rollback = activate(current, older, generation).await;
    assert_eq!(rollback, pending);
    let active: String =
        sqlx::query_scalar("SELECT catalog_revision FROM store_active_catalog WHERE id=1")
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(&active, older);
    let audit: (String, String, String) = sqlx::query_as(
        "SELECT before->>'revision',after->>'revision',staff_reason FROM audit_log
         WHERE actor=$1 AND action='store.catalog.activated' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(h.second)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(audit, (current.clone(), older.clone(), reason.into()));

    activate(older, current, "3").await;
    assert_eq!(
        post(
            &second_app,
            &second_cookie,
            current,
            older,
            generation,
            reason,
            &second_csrf,
            &rollback.to_string()
        )
        .await,
        StatusCode::CONFLICT
    );
    assert_eq!(h.count("store_catalog_activations").await, 4);
    h.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_audit_failure_rolls_back_domain_effect_and_request() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    sqlx::raw_sql("CREATE FUNCTION refuse_commerce_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.action='commerce.requested' THEN RAISE EXCEPTION 'audit unavailable'; END IF; RETURN NEW; END $$; CREATE TRIGGER refuse_commerce_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION refuse_commerce_audit();").execute(&h.pool).await.unwrap();
    assert!(matches!(
        h.service()
            .submit(
                context(&h.pool, h.actor).await,
                request(h.target, Command::Grant { days: 1 })
            )
            .await,
        Err(Error::Storage(_))
    ));
    assert_eq!(h.count("premium_ledger").await, 0);
    assert_eq!(h.count("premium_audit").await, 0);
    assert_eq!(h.count("commerce_operations").await, 0);
    h.close().await;
}

#[tokio::test]
async fn lk_commerce_single_connection_and_sixteen_mutations() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    for maximum in [1, 16] {
        let h = Harness::with_connections(maximum)
            .await
            .expect("PORTAL_TEST_DATABASE_URL required");
        let service = Arc::new(Commerce::new(
            h.pool.clone(),
            crate::web::PortalIdentity::configured(h.pool.clone()),
            h.effects(),
            flags(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let adjustment = service.submit(context(&h.pool, h.actor).await, request(h.target, Command::Adjust { amount: 50 })).await.unwrap();
            service.approve(context(&h.pool, h.second).await, adjustment.id).await.unwrap();
            let payment = Uuid::now_v7();
            sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES ($1,$2,'test',$3,100,'PLN','succeeded')")
                .bind(payment).bind(h.target).bind(format!("test:{payment}")).execute(&h.pool).await.unwrap();
            service.submit(context(&h.pool, h.actor).await, request(payment, Command::Reconcile)).await.unwrap();
            let refund = service.submit(context(&h.pool, h.actor).await, request(payment, Command::Refund)).await.unwrap();
            service.approve(context(&h.pool, h.second).await, refund.id).await.unwrap();
            let delivery = RefundDelivery { pool: h.pool.clone(), adapter: TestPaymentAdapter::new(h.pool.clone(), oteryn_payments::TestProvider::new(&[7;32]).unwrap(), oteryn_payments::PaymentFlags { enabled: true }) };
            delivery.adapter.deliver_refund(&h.pool, refund.id).await.unwrap();
        }).await.unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(16));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..16 {
            let service = service.clone();
            let barrier = barrier.clone();
            let actor = h.actor;
            let target = h.target;
            let context = context(&h.pool, actor).await;
            tasks.spawn(async move {
                barrier.wait().await;
                service
                    .submit(context, request(target, Command::Grant { days: 1 }))
                    .await
            });
        }
        // Poll all requests concurrently without needing a second pool for auth.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(result) = tasks.join_next().await {
                result.unwrap().unwrap();
            }
        })
        .await
        .unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(16));
        let mut logins = tokio::task::JoinSet::new();
        for index in 0..16 {
            let hash = Sha256::digest(format!("lk-browser-{}-{index}", h.target)).to_vec();
            sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,$4,now()+interval '1 hour',now()+interval '2 hours')")
                .bind(&hash).bind(h.target).bind(format!("Browser {index}")).bind("c".repeat(64)).execute(&h.pool).await.unwrap();
            let sessions = oteryn_identity::sessions::Sessions {
                pool: h.pool.clone(),
            };
            let actor = oteryn_identity::sessions::Actor {
                account: h.target,
                hash,
            };
            let barrier = barrier.clone();
            logins.spawn(async move {
                barrier.wait().await;
                sessions.record_login(&actor).await
            });
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(result) = logins.join_next().await {
                result.unwrap().unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(h.count("email_outbox").await, 16);
        h.close().await;
    }
    eprintln!(
        "lk_commerce_single_connection_and_sixteen_mutations duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a2_configured_commerce_domain_adapters_commit_ledgers() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let h = Harness::with_connections(1)
        .await
        .expect("PostgreSQL required");
    let app_for = |actor| {
        crate::web::guarded(
            http::configured_routes(
                h.pool.clone(),
                flags(),
                None,
                oteryn_store::purchase::Settings::default(),
            ),
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            rbac::Permission::Access,
        )
    };
    let app = app_for(h.actor);
    let response = app
        .clone()
        .oneshot(
            HttpRequest::get("/admin/commerce")
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let grant_id = Uuid::now_v7();
    let adjustment_id = Uuid::now_v7();
    for (action, id, argument) in [
        ("grant", grant_id, "days=2"),
        ("adjust", adjustment_id, "amount=77"),
    ] {
        let response = app.clone().oneshot(HttpRequest::post(format!("/admin/commerce/{action}")).header("host","staff.test").header("origin","https://staff.test").header("cookie",&cookie).header("content-type","application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={csrf}&request_id={id}&target={}&reason=Reviewed+support+request&{argument}",h.target))).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{action}");
    }
    let second_app = app_for(h.second);
    let response = second_app
        .clone()
        .oneshot(
            HttpRequest::get("/admin/commerce")
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let second_cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    for id in [adjustment_id, grant_id] {
        for decision in ["approvals", "cancellations"] {
            let response = second_app
                .clone()
                .oneshot(
                    HttpRequest::post(format!("/admin/commerce/{decision}/{id}"))
                        .header("host", "staff.test")
                        .header("origin", "https://staff.test")
                        .header("cookie", &second_cookie)
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(format!("_csrf={csrf}")))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        }
    }
    let response = second_app
        .clone()
        .oneshot(
            HttpRequest::post(format!("/admin/commerce/approvals/{adjustment_id}"))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &second_cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&reason=value_verified")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM premium_ledger WHERE request_id=$1")
        .bind(grant_id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "a staff grant waits for a second staff member");
    assert!(html.contains(&format!("/admin/commerce/approvals/{grant_id}")));
    let response = second_app
        .clone()
        .oneshot(
            HttpRequest::post(format!("/admin/commerce/approvals/{grant_id}"))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &second_cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&reason=value_verified")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM premium_ledger WHERE request_id=$1")
        .bind(grant_id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    let balance: i64 = sqlx::query_scalar(
        "SELECT sum(available_delta)::bigint FROM wallet_entries WHERE account_id=$1",
    )
    .bind(h.target)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(balance, 77);
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='commerce.wallet.adjusted'",
    )
    .bind(adjustment_id)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(audits, 1);
    h.close().await;
    eprintln!(
        "a2_configured_commerce_domain_adapters_commit_ledgers duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn refund_submission_audits_reason_atomically() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let payment = Uuid::now_v7();
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES($1,$2,'test',$3,250,'EUR','succeeded')")
        .bind(payment).bind(h.target).bind(payment.to_string()).execute(&h.pool).await.unwrap();
    let app_for = |flags| {
        router(
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(h.actor, h.pool.clone()),
            Authority(h.pool.clone()),
            h.effects(),
            flags,
        )
    };
    let app = app_for(flags());
    let (cookie, csrf) = login(app.clone()).await;
    let submit = |app: &axum::Router, token: &str, reason: &str| {
        app.clone().oneshot(
            HttpRequest::post("/admin/commerce/refund")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={token}&reason={reason}&request_id={id}&target={payment}"
                )))
                .unwrap(),
        )
    };
    assert_eq!(
        submit(&app, "bad", "refund_requested")
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        submit(&app, &csrf, "").await.unwrap().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let disabled = app_for(Flags {
        refunds: false,
        ..flags()
    });
    assert_eq!(
        submit(&disabled, &csrf, "refund_requested")
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(h.count("commerce_operations").await, 0);
    sqlx::raw_sql("CREATE FUNCTION reject_refund_request() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test audit failure'; END $$; CREATE TRIGGER reject_refund_request BEFORE INSERT ON audit_log FOR EACH ROW WHEN (NEW.action='commerce.requested') EXECUTE FUNCTION reject_refund_request()")
        .execute(&h.pool).await.unwrap();
    assert_eq!(
        submit(&app, &csrf, "refund_requested")
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(h.count("commerce_operations").await, 0);
    sqlx::query("DROP TRIGGER reject_refund_request ON audit_log")
        .execute(&h.pool)
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            submit(&app, &csrf, "refund_requested")
                .await
                .unwrap()
                .status(),
            StatusCode::SEE_OTHER
        );
    }
    assert_eq!(h.count("commerce_operations").await, 1);
    assert_eq!(h.count("commerce_refunds").await, 0);
    let audits: Vec<(String, Value)> = sqlx::query_as(
        "SELECT staff_reason,after FROM audit_log WHERE action='commerce.requested' AND request_id=$1",
    ).bind(id).fetch_all(&h.pool).await.unwrap();
    assert_eq!(
        audits,
        vec![(
            "refund_requested".to_owned(),
            json!({
                "pending": true, "command": "refund", "operation": id, "amount": 250, "currency": "EUR"
            })
        )]
    );
    h.close().await;
}

#[tokio::test]
async fn a2_commerce_role_writer_waits_are_bounded() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let h = Harness::new().await.expect("PostgreSQL required");
    let service = h.service();
    let pending = service
        .submit(
            context(&h.pool, h.actor).await,
            request(h.target, Command::Adjust { amount: 1 }),
        )
        .await
        .unwrap();
    let mut blocker = h.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(71010)")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let (submit, approve) = tokio::join!(
        tokio::time::timeout(
            std::time::Duration::from_secs(4),
            service.submit(
                context(&h.pool, h.actor).await,
                request(h.target, Command::Grant { days: 1 })
            )
        ),
        tokio::time::timeout(
            std::time::Duration::from_secs(4),
            service.approve(context(&h.pool, h.second).await, pending.id)
        )
    );
    assert!(matches!(submit.unwrap(), Err(Error::Storage(_))));
    assert!(matches!(approve.unwrap(), Err(Error::Storage(_))));
    blocker.rollback().await.unwrap();
    h.close().await;
    eprintln!(
        "a2_commerce_role_writer_waits_are_bounded duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_a3_commerce_locks_payment_owner_before_role_fence() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let h = Harness::new().await.expect("PostgreSQL required");
    let payment = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES($1,$2,'test',$3,100,'PLN','succeeded')").bind(payment).bind(h.target).bind(payment.to_string()).execute(&h.pool).await.unwrap();
    let service = Commerce::new(
        h.pool.clone(),
        crate::web::PortalIdentity::configured(h.pool.clone()),
        h.effects(),
        flags(),
    );
    let actor = context(&h.pool, h.actor).await;
    crate::test_staff::race_account_before_fence(&h.pool, h.target, async move {
        service
            .submit(actor, request(payment, Command::Reconcile))
            .await
    })
    .await
    .unwrap()
    .unwrap();
    h.close().await;
    eprintln!(
        "postgres_a3_commerce_locks_payment_owner_before_role_fence duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a3_commerce_queue_pagination_and_terminal_disposition() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let h = Harness::new().await.expect("PostgreSQL required");
    let service = h.service();
    let mut blocked = Vec::new();
    for _ in 0..100 {
        blocked.push(
            service
                .submit(
                    context(&h.pool, h.actor).await,
                    request(h.target, Command::Adjust { amount: 1 }),
                )
                .await
                .unwrap()
                .id,
        );
    }
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(h.actor)
        .execute(&h.pool)
        .await
        .unwrap();
    assert!(matches!(
        service
            .approve(context(&h.pool, h.second).await, blocked[0])
            .await,
        Err(Error::Denied)
    ));
    sqlx::query("UPDATE commerce_operations SET created_at='2026-01-01T00:00:00Z'")
        .execute(&h.pool)
        .await
        .unwrap();
    let valid = service
        .submit(
            context(&h.pool, h.second).await,
            request(h.target, Command::Adjust { amount: 50 }),
        )
        .await
        .unwrap()
        .id;
    // A third currently authorized staff member reviews the newer request.
    let reviewer = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,'reviewer@example.test','test-only','active',now(),'en')").bind(reviewer).execute(&h.pool).await.unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(reviewer).execute(&h.pool).await.unwrap();
    let app = router(
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(reviewer, h.pool.clone()),
        Authority(h.pool.clone()),
        h.effects(),
        flags(),
    );
    let response = app
        .clone()
        .oneshot(
            HttpRequest::get("/admin/commerce")
                .header("host", "staff.test")
                .header("accept-language", "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!html.contains(&valid.to_string()));
    let next = html
        .split("rel=\"next\" href=\"")
        .nth(1)
        .expect("next page must be reachable")
        .split('"')
        .next()
        .unwrap()
        .replace("&amp;", "&");
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let response = app
        .clone()
        .oneshot(
            HttpRequest::get(&next)
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let second = String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(second.contains(&valid.to_string()));
    // An audit failure must leave the intent pending and produce no money effect.
    sqlx::raw_sql("CREATE FUNCTION reject_cancellation() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.action='commerce.cancelled' THEN RAISE EXCEPTION 'test audit failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER reject_cancellation BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION reject_cancellation()")
        .execute(&h.pool).await.unwrap();
    let response = app
        .clone()
        .oneshot(
            HttpRequest::post(format!("/admin/commerce/cancellations/{}", blocked[0]))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&reason=value_withdrawn")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let pending: bool =
        sqlx::query_scalar("SELECT result IS NULL FROM commerce_operations WHERE id=$1")
            .bind(blocked[0])
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert!(pending);
    sqlx::query("DROP TRIGGER reject_cancellation ON audit_log")
        .execute(&h.pool)
        .await
        .unwrap();
    // Simulate the grant reaching its deadline while the audit is being written.
    sqlx::raw_sql("CREATE FUNCTION expire_reviewer() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN UPDATE account_mfa_tokens SET expires_at=clock_timestamp() WHERE account_id=NEW.actor; RETURN NEW; END $$; CREATE TRIGGER expire_reviewer BEFORE INSERT ON audit_log FOR EACH ROW WHEN (NEW.action='commerce.cancelled') EXECUTE FUNCTION expire_reviewer()").execute(&h.pool).await.unwrap();
    let response = app
        .clone()
        .oneshot(
            HttpRequest::post(format!("/admin/commerce/cancellations/{}", blocked[0]))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&reason=value_withdrawn")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "reviewer grant expired at audit"
    );
    sqlx::query("DROP TRIGGER expire_reviewer ON audit_log")
        .execute(&h.pool)
        .await
        .unwrap();
    for (path, token, reason, expected) in [
        (
            format!("/admin/commerce/cancellations/{}", blocked[0]),
            "bad",
            "value_withdrawn",
            StatusCode::FORBIDDEN,
        ),
        (
            format!("/admin/commerce/cancellations/{}", blocked[0]),
            csrf,
            "value_withdrawn",
            StatusCode::SEE_OTHER,
        ),
        (
            format!("/admin/commerce/cancellations/{}", blocked[0]),
            csrf,
            "value_withdrawn",
            StatusCode::SEE_OTHER,
        ),
        (
            format!("/admin/commerce/approvals/{valid}"),
            csrf,
            "value_verified",
            StatusCode::SEE_OTHER,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                HttpRequest::post(path)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={token}&reason={reason}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    let response = app
        .clone()
        .oneshot(
            HttpRequest::post(format!("/admin/commerce/cancellations/{valid}"))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&reason=value_withdrawn")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let cancelled: Value = sqlx::query_scalar("SELECT result FROM commerce_operations WHERE id=$1")
        .bind(blocked[0])
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(cancelled, json!({"status":"cancelled"}));
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE request_id=$1 AND actor=$2 AND action='commerce.cancelled'").bind(blocked[0]).bind(reviewer).fetch_one(&h.pool).await.unwrap();
    assert_eq!(audits, 1);
    assert_eq!(h.count("wallet_operations").await, 1);
    h.close().await;
    eprintln!(
        "a3_commerce_queue_pagination_and_terminal_disposition duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_staff_approval_preserves_settled_checkout_capacity() {
    use oteryn_payments::{
        AccountReader, AccountState, Amount, IntentState, PaymentEvent, PaymentFlags, Payments,
        TestProvider, WebhookOutcome,
    };
    struct Payer(PgPool);
    impl AccountReader for Payer {
        async fn state(&self, account: Uuid) -> Result<AccountState, oteryn_payments::Error> {
            self.state_in(&mut *self.0.acquire().await?, account).await
        }

        async fn state_in(
            &self,
            connection: &mut PgConnection,
            account: Uuid,
        ) -> Result<AccountState, oteryn_payments::Error> {
            Ok(
                if wallet::value_eligible_in(connection, account)
                    .await
                    .unwrap()
                {
                    AccountState::Active
                } else {
                    AccountState::Restricted
                },
            )
        }
    }

    let h = Harness::new().await.expect("PostgreSQL required");
    let ledger = h.effects().wallet;
    let balance = wallet::MAX_BALANCE - 100;
    ledger
        .adjust(
            Uuid::now_v7(),
            h.target,
            balance,
            h.actor,
            "Opening balance",
        )
        .await
        .unwrap();
    let provider = TestProvider::new(&[7; 32]).unwrap();
    let payments = Payments::new(
        h.pool.clone(),
        provider.clone(),
        Payer(h.pool.clone()),
        PaymentFlags { enabled: true },
    );
    let intent = payments
        .create_intent(
            h.target,
            Amount {
                minor_units: 250,
                currency: "PLN".into(),
            },
        )
        .await
        .unwrap();
    // The checkout predates intended_payment_intent_id.
    sqlx::query(
        "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id)
         VALUES($1,$2,'fixture',100,250,'PLN',$1)",
    ).bind(intent.id).bind(h.target).execute(&h.pool).await.unwrap();
    let body = serde_json::to_vec(&PaymentEvent {
        event_id: "settled".into(),
        intent_id: intent.id,
        provider_reference: intent.provider_reference,
        amount: intent.amount,
        state: IntentState::Succeeded,
    })
    .unwrap();
    let signature = provider.sign(&body).unwrap();
    assert_eq!(
        payments.webhook(&body, &signature).await.unwrap(),
        WebhookOutcome::Applied
    );

    let app_for = |actor, flags| {
        crate::web::guarded(
            http::configured_routes(
                h.pool.clone(),
                flags,
                None,
                oteryn_store::purchase::Settings::default(),
            ),
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            rbac::Permission::Access,
        )
    };
    let proposer = app_for(h.actor, flags());
    let reviewer = app_for(h.second, flags());
    let disabled = app_for(
        h.actor,
        Flags {
            wallet: false,
            ..flags()
        },
    );
    let payments_off = app_for(
        h.second,
        Flags {
            payments: false,
            ..flags()
        },
    );
    let (cookie, csrf) = login(proposer.clone()).await;
    let (reviewer_cookie, reviewer_csrf) = login(reviewer.clone()).await;
    let (disabled_cookie, disabled_csrf) = login(disabled.clone()).await;
    let (payments_off_cookie, payments_off_csrf) = login(payments_off.clone()).await;
    let id = Uuid::now_v7();
    let submit = |token: &str, amount| {
        format!(
            "_csrf={token}&request_id={id}&target={}&reason=Reviewed+correction&amount={amount}",
            h.target
        )
    };
    let approval = format!("/admin/commerce/approvals/{id}");
    let approve = |token: &str| format!("_csrf={token}&reason=value_verified");
    let post = |path: &str, cookie: &str, lang: &str, body: String| {
        HttpRequest::post(path)
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", cookie)
            .header("accept-language", lang)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap()
    };

    for lang in ["en", "pl"] {
        let page = disabled
            .clone()
            .oneshot(
                HttpRequest::get("/admin/commerce")
                    .header("host", "staff.test")
                    .header("cookie", &disabled_cookie)
                    .header("accept-language", lang)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let html =
            String::from_utf8(to_bytes(page.into_body(), 200_000).await.unwrap().to_vec()).unwrap();
        assert!(html.contains("/admin/commerce/grant"));
        assert!(!html.contains("/admin/commerce/adjust"));
        let response = disabled
            .clone()
            .oneshot(post(
                "/admin/commerce/adjust",
                &disabled_cookie,
                lang,
                submit(&disabled_csrf, 1),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    let response = proposer
        .clone()
        .oneshot(post(
            "/admin/commerce/adjust",
            &cookie,
            "en",
            submit(&csrf, 0),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let response = proposer
        .clone()
        .oneshot(post(
            "/admin/commerce/adjust",
            &cookie,
            "en",
            submit(&csrf, 1),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let response = proposer
        .oneshot(post(&approval, &cookie, "en", approve(&csrf)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = reviewer
        .clone()
        .oneshot(post(&approval, &reviewer_cookie, "en", approve("invalid")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    for (app, cookie, csrf, lang) in [
        (reviewer.clone(), &reviewer_cookie, &reviewer_csrf, "en"),
        (payments_off, &payments_off_cookie, &payments_off_csrf, "pl"),
    ] {
        let response = app
            .oneshot(post(&approval, cookie, lang, approve(csrf)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let html = String::from_utf8(
            to_bytes(response.into_body(), 200_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains(&format!("lang=\"{lang}\"")));
    }
    assert!(ledger.operation(id).await.unwrap().is_none());
    assert_eq!(ledger.balance(h.target).await.unwrap().available, balance);
    let pending: bool = sqlx::query_scalar(
        "SELECT approved_by IS NULL AND result IS NULL FROM commerce_operations WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert!(pending);
    assert_eq!(
        payments.webhook(&body, &signature).await.unwrap(),
        WebhookOutcome::Replay
    );

    ledger
        .adjust(Uuid::now_v7(), h.target, -1, h.actor, "Free headroom")
        .await
        .unwrap();
    for _ in 0..2 {
        let response = reviewer
            .clone()
            .oneshot(post(
                &approval,
                &reviewer_cookie,
                "pl",
                approve(&reviewer_csrf),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
    }
    assert_eq!(ledger.balance(h.target).await.unwrap().available, balance);
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='commerce.wallet.adjusted'",
    )
    .bind(id)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(audits, 1);
    h.close().await;
}

#[tokio::test]
async fn a3_l6_02_staff_routes_refuse_restricted_acquisitions() {
    let started = std::time::Instant::now();
    let h = Harness::new().await.expect("PostgreSQL required");
    let app_for = |actor| {
        crate::web::guarded(
            http::configured_routes(
                h.pool.clone(),
                flags(),
                None,
                oteryn_store::purchase::Settings::default(),
            ),
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            rbac::Permission::Access,
        )
    };
    let app = app_for(h.actor);
    let second = app_for(h.second);
    let (cookie, csrf) = login(app.clone()).await;
    let (second_cookie, second_csrf) = login(second.clone()).await;
    for restriction in ["restriction", "suspension", "termination", "cooldown"] {
        let adjustment_id = Uuid::now_v7();
        let response = app.clone().oneshot(HttpRequest::post("/admin/commerce/adjust").header("host","staff.test").header("origin","https://staff.test").header("cookie",&cookie).header("content-type","application/x-www-form-urlencoded").body(Body::from(format!("_csrf={csrf}&request_id={adjustment_id}&target={}&reason=Reviewed+support+request&amount=77",h.target))).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        match restriction {
            "restriction" | "suspension" => {
                sqlx::query("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,$2,'active','test',now()-interval '1 hour',now()+interval '1 day',$1)").bind(h.target).bind(restriction).execute(&h.pool).await.unwrap();
            }
            "termination" => {
                sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '14 days')").bind(h.target).execute(&h.pool).await.unwrap();
            }
            _ => {
                sqlx::query("UPDATE accounts SET email_change_blocked_until=now()+interval '1 day' WHERE id=$1").bind(h.target).execute(&h.pool).await.unwrap();
            }
        }
        let response = app.clone().oneshot(HttpRequest::post("/admin/commerce/grant").header("host","staff.test").header("origin","https://staff.test").header("cookie",&cookie).header("content-type","application/x-www-form-urlencoded").body(Body::from(format!("_csrf={csrf}&request_id={}&target={}&reason=Reviewed+support+request&days=2",Uuid::now_v7(),h.target))).unwrap()).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "grant {restriction}"
        );
        let response = second
            .clone()
            .oneshot(
                HttpRequest::post(format!("/admin/commerce/approvals/{adjustment_id}"))
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &second_cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={second_csrf}&reason=value_verified"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "approval {restriction}"
        );
        for table in ["premium_ledger", "wallet_entries", "premium_authority"] {
            assert_eq!(h.count(table).await, 0, "{restriction} {table}");
        }
        sqlx::query("UPDATE sanctions SET status='revoked' WHERE account_id=$1")
            .bind(h.target)
            .execute(&h.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE account_terminations SET cancelled_at=now() WHERE account_id=$1")
            .bind(h.target)
            .execute(&h.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE accounts SET email_change_blocked_until='-infinity' WHERE id=$1")
            .bind(h.target)
            .execute(&h.pool)
            .await
            .unwrap();
    }
    h.close().await;
    eprintln!(
        "PG a3_l6_02_staff_routes_refuse_restricted_acquisitions {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

/// Provider double for refund dispatch: records every idempotency key it is
/// given, can fail the next calls and can hold a call open until released.
#[derive(Debug, Clone, Default)]
struct RefundStub {
    keys: Arc<std::sync::Mutex<Vec<Uuid>>>,
    failures: Arc<std::sync::atomic::AtomicUsize>,
    refuse: bool,
    malformed: Arc<std::sync::atomic::AtomicUsize>,
    hold: bool,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
impl RefundStub {
    fn holding() -> Self {
        Self {
            hold: true,
            ..Self::default()
        }
    }
    fn keys(&self) -> Vec<Uuid> {
        self.keys.lock().unwrap().clone()
    }
}
impl oteryn_payments::PaymentProvider for RefundStub {
    fn name(&self) -> &'static str {
        "test"
    }
    async fn create_intent(
        &self,
        _: Uuid,
        _: &oteryn_payments::Amount,
    ) -> Result<String, oteryn_payments::Error> {
        Err(oteryn_payments::Error::InvalidInput)
    }
    fn verify_webhook_signature(&self, _: &[u8], _: &[u8]) -> Result<(), oteryn_payments::Error> {
        Err(oteryn_payments::Error::BadSignature)
    }
    fn parse_event(
        &self,
        _: &[u8],
    ) -> Result<oteryn_payments::PaymentEvent, oteryn_payments::Error> {
        Err(oteryn_payments::Error::InvalidInput)
    }
    async fn refund(
        &self,
        intent_id: Uuid,
        _: &oteryn_payments::Amount,
    ) -> Result<String, oteryn_payments::Error> {
        self.keys.lock().unwrap().push(intent_id);
        if self.hold {
            self.entered.notify_one();
            self.release.notified().await;
        }
        if self.refuse {
            return Err(oteryn_payments::Error::InvalidInput);
        }
        let failing = self
            .failures
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |n| n.checked_sub(1),
            )
            .is_ok();
        if failing {
            return Err(oteryn_payments::Error::Database(sqlx::Error::PoolTimedOut));
        }
        if self
            .malformed
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |n| n.checked_sub(1),
            )
            .is_ok()
        {
            return Ok("refund:\nforged".into());
        }
        Ok(format!("refund:{intent_id}"))
    }
}
/// An approved refund queued for dispatch, as the outbox job sees it.
async fn queued_refund(h: &Harness) -> (Uuid, Uuid) {
    let s = h.service();
    let payment = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES ($1,$2,'test',$3,100,'PLN','succeeded')").bind(payment).bind(h.target).bind(format!("test:{payment}")).execute(&h.pool).await.unwrap();
    let refund = request(payment, Command::Refund);
    s.submit(context(&h.pool, h.actor).await, refund.clone())
        .await
        .unwrap();
    s.approve(context(&h.pool, h.second).await, refund.request_id)
        .await
        .unwrap();
    (refund.request_id, payment)
}

#[tokio::test]
async fn payment_queue_seeds_evidence_from_candidates() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let (_, payment) = queued_refund(&h).await;
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
         SELECT id,$1,'test',id::text,100,'PLN','succeeded'
         FROM (SELECT uuidv7() AS id FROM generate_series(1,1500)) payments")
        .bind(h.target)
        .execute(&h.pool)
        .await
        .unwrap();
    // Measure a populated history with current planner statistics.
    sqlx::query("ANALYZE payment_intents")
        .execute(&h.pool)
        .await
        .unwrap();
    let plan = |queue| {
        sqlx::query_scalar::<_, Value>(AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) {}",
            panels::payments::PAYMENTS,
        )))
        .bind(None::<Uuid>)
        .bind(None::<Uuid>)
        .bind(queue)
        .bind(None::<Uuid>)
        .bind(None::<Uuid>)
        .bind(None::<time::OffsetDateTime>)
        .bind("")
        .bind("")
        .fetch_one(&h.pool)
    };
    fn relation_work(plan: &Value, table: &str) -> (f64, f64) {
        let own = if plan["Relation Name"].as_str() == Some(table) {
            let loops = plan["Actual Loops"].as_f64().unwrap();
            let rows = [
                "Actual Rows",
                "Rows Removed by Filter",
                "Rows Removed by Index Recheck",
            ]
            .iter()
            .map(|key| plan[*key].as_f64().unwrap_or_default())
            .sum::<f64>();
            (loops, rows * loops)
        } else {
            (0.0, 0.0)
        };
        plan["Plans"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|child| relation_work(child, table))
            .fold(own, |(loops, rows), (child_loops, child_rows)| {
                (loops + child_loops, rows + child_rows)
            })
    }
    let empty = plan(true).await.unwrap();
    let empty = &empty[0]["Plan"];
    assert_eq!(empty["Actual Rows"].as_f64(), Some(0.0));
    assert_eq!(relation_work(empty, "payment_intents"), (0.0, 0.0));
    assert_eq!(relation_work(empty, "commerce_operations"), (0.0, 0.0));

    kill_refund_job(&h, payment).await;
    let sparse = plan(true).await.unwrap();
    let sparse = &sparse[0]["Plan"];
    assert_eq!(sparse["Actual Rows"].as_f64(), Some(1.0));
    assert_eq!(relation_work(sparse, "payment_intents"), (1.0, 1.0));
    let ordinary = plan(false).await.unwrap();
    assert_eq!(ordinary[0]["Plan"]["Actual Rows"].as_f64(), Some(26.0));
    h.close().await;
}

#[tokio::test]
async fn postgres_exhausted_browser_topup_requires_current_review_evidence() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let payment = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
        VALUES ($1,$2,'test',$1::text,250,'PLN','succeeded')")
        .bind(payment).bind(h.target).execute(&h.pool).await.unwrap();
    sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,intended_payment_intent_id)
        VALUES (uuidv7(),$1,'fixture',25,250,'PLN',$2)")
        .bind(h.target).bind(payment).execute(&h.pool).await.unwrap();
    let mut payload = oteryn_payments::TopUpJob {
        intent_id: payment,
        account_id: h.second,
        amount: 250,
        currency: "PLN".into(),
    };
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO outbox(kind,idempotency_key,payload,state,attempts,max_attempts)
         VALUES ('wallet.top_up',$1,$2,'dead',10,10) RETURNING id",
    )
    .bind(payment.to_string())
    .bind(serde_json::to_value(&payload).unwrap())
    .fetch_one(&h.pool)
    .await
    .unwrap();

    let path = "/admin/commerce/reconcile";
    let app = router(
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(h.actor, h.pool.clone()),
        Authority(h.pool.clone()),
        h.effects(),
        flags(),
    );
    let get = |query: String, cookie: Option<String>| {
        let mut request =
            HttpRequest::get(format!("{path}?lang=en&{query}")).header("host", "staff.test");
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        app.clone().oneshot(request.body(Body::empty()).unwrap())
    };
    let first = get(format!("id={payment}"), None).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let cookie = first.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let read = |query| async {
        let response = get(query, Some(cookie.clone())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        String::from_utf8(
            to_bytes(response.into_body(), 200000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    };
    let queue = || read("queue=true".into());
    let detail = || read(format!("id={payment}"));
    let hidden = |html: &str, name: &str| {
        html.split_once(&format!("name=\"{name}\" value=\""))
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .to_owned()
    };
    let post = |html: &str, request_id: Uuid| {
        let csrf = hidden(html, "_csrf");
        let version = hidden(html, "version");
        app.clone().oneshot(
            HttpRequest::post(path)
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&id={payment}&version={version}&request_id={request_id}&reason=evidence_reviewed"
                )))
                .unwrap(),
        )
    };

    let payment_text = payment.to_string();
    assert!(
        !queue().await.contains(&payment_text),
        "wrong payer must not flag the payment"
    );
    payload.account_id = h.target;
    sqlx::query("UPDATE outbox SET payload=$2 WHERE id=$1")
        .bind(job)
        .bind(serde_json::to_value(&payload).unwrap())
        .execute(&h.pool)
        .await
        .unwrap();
    assert!(
        queue().await.contains(&payment_text),
        "exhausted intended-only checkout must be flagged"
    );
    let before_retry = detail().await;
    let acknowledged = Uuid::now_v7();
    assert!(before_retry.contains("Stopped after retries"));
    assert!(before_retry.contains("<dd>10</dd>"));
    assert_eq!(
        post(&before_retry, acknowledged).await.unwrap().status(),
        StatusCode::SEE_OTHER
    );
    assert!(
        !queue().await.contains(&payment_text),
        "current review clears the flag"
    );

    sqlx::query("UPDATE outbox SET state='pending',max_attempts=11 WHERE id=$1")
        .bind(job)
        .execute(&h.pool)
        .await
        .unwrap();
    assert!(
        !queue().await.contains(&payment_text),
        "live retry leaves the queue"
    );
    assert_eq!(
        post(&before_retry, Uuid::now_v7()).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let retried = oteryn_db::outbox::claim(&h.pool, 1, 60).await.unwrap();
    assert_eq!(retried[0].id, job);
    assert!(
        oteryn_db::outbox::finish(&h.pool, &retried[0], Some("checkout unavailable"), false)
            .await
            .unwrap()
    );
    // A job that exhausted again must invalidate evidence even though its state is still dead.
    assert!(
        queue().await.contains(&payment_text),
        "new delivery generation requires review"
    );
    assert_eq!(
        post(&before_retry, Uuid::now_v7()).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(&before_retry, acknowledged).await.unwrap().status(),
        StatusCode::SEE_OTHER
    );
    assert!(
        queue().await.contains(&payment_text),
        "a replay does not review new evidence"
    );
    let before_credit = detail().await;

    let mut tx = h.pool.begin().await.unwrap();
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(h.target)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'top_up',$2,25)",
    )
    .bind(payment)
    .bind(h.target)
    .execute(&mut *tx)
    .await
    .unwrap();
    wallet::credit_in(&mut tx, payment, h.target, 25)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(
        !queue().await.contains(&payment_text),
        "credited checkout must leave the queue"
    );
    assert_eq!(
        post(&before_credit, Uuid::now_v7()).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(h.count("commerce_operations").await, 1);
    h.close().await;
}

async fn dispatched_audits(h: &Harness) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='commerce.refund.dispatched'")
        .fetch_one(&h.pool)
        .await
        .unwrap()
}
async fn refund_row(h: &Harness, operation: Uuid) -> (String, Option<Uuid>, Option<String>) {
    sqlx::query_as(
        "SELECT state,attempt_id,provider_reference FROM commerce_refunds WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&h.pool)
    .await
    .unwrap()
}
#[tokio::test]
async fn postgres_refund_dispatch_locks_payer_before_refund() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let (operation, payment) = queued_refund(&h).await;
    let adapter = h.effects().payments;
    let stub = RefundStub::default();
    let mut reconciliation = h.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(h.target)
        .execute(&mut *reconciliation)
        .await
        .unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reconciliation)
        .await
        .unwrap();
    let probe = async {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                )
                .bind(blocker)
                .fetch_one(&h.pool)
                .await
                .unwrap();
                if waiting {
                    break;
                }
            }
        })
        .await
        .expect("dispatch waits for the payer lock");
        let locked = sqlx::query(
            "SELECT operation_id FROM commerce_refunds WHERE operation_id=$1 FOR UPDATE NOWAIT",
        )
        .bind(operation)
        .fetch_optional(&mut *reconciliation)
        .await;
        reconciliation.rollback().await.unwrap();
        assert!(
            locked
                .expect("dispatch must not lock the refund before the payer")
                .is_some()
        );
    };
    let (delivered, ()) = tokio::join!(
        adapter.deliver_refund_with(&stub, &h.pool, operation),
        probe
    );
    delivered.unwrap();
    assert_eq!(stub.keys(), vec![payment]);
    assert_eq!(dispatched_audits(&h).await, 1);
    h.close().await;
}

/// Another session can lock the refund row with NOWAIT while the provider call
/// is in flight: the external call holds no row lock and no open transaction.
#[tokio::test]
async fn postgres_refund_provider_call_holds_no_refund_row_lock() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let (operation, payment) = queued_refund(&h).await;
    let adapter = h.effects().payments;
    let stub = RefundStub::holding();
    let probe = async {
        stub.entered.notified().await;
        let mut tx = h.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL lock_timeout='1s'")
            .execute(&mut *tx)
            .await
            .unwrap();
        let locked =
            sqlx::query("SELECT 1 FROM commerce_refunds WHERE operation_id=$1 FOR UPDATE NOWAIT")
                .bind(operation)
                .fetch_optional(&mut *tx)
                .await;
        tx.rollback().await.unwrap();
        stub.release.notify_one();
        locked
    };
    let (delivered, locked) = tokio::join!(
        adapter.deliver_refund_with(&stub, &h.pool, operation),
        probe
    );
    assert!(
        locked.unwrap().is_some(),
        "refund row was locked during the provider call"
    );
    delivered.unwrap();
    assert_eq!(stub.keys(), vec![payment]);
    assert_eq!(dispatched_audits(&h).await, 1);
    h.close().await;
}
/// While one attempt holds a fresh claim, a concurrent delivery is told to
/// retry later and the provider is called exactly once.
#[tokio::test]
async fn postgres_refund_fresh_claim_defers_concurrent_delivery() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let (operation, payment) = queued_refund(&h).await;
    let adapter = h.effects().payments;
    let stub = RefundStub::holding();
    let second = async {
        stub.entered.notified().await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            adapter.deliver_refund_with(&stub, &h.pool, operation),
        )
        .await;
        stub.release.notify_one();
        result
    };
    let (first, second) = tokio::join!(
        adapter.deliver_refund_with(&stub, &h.pool, operation),
        second
    );
    assert!(matches!(second, Ok(Err(Error::Unavailable))), "{second:?}");
    first.unwrap();
    assert_eq!(stub.keys(), vec![payment]);
    let (state, _, reference) = refund_row(&h, operation).await;
    assert_eq!(state, "done");
    assert_eq!(reference, Some(format!("refund:{payment}")));
    assert_eq!(dispatched_audits(&h).await, 1);
    h.close().await;
}
/// A claim older than the stale window is re-claimed under a new attempt id;
/// the provider sees the same idempotency key and the stale attempt's late
/// finalize writes nothing.
#[tokio::test]
async fn postgres_refund_stale_claim_is_reclaimed_with_same_key() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let (operation, payment) = queued_refund(&h).await;
    let adapter = h.effects().payments;
    let stale = RefundStub::holding();
    let fresh = RefundStub::default();
    let reclaim = async {
        stale.entered.notified().await;
        let (_, stale_attempt, _) = refund_row(&h, operation).await;
        sqlx::query("UPDATE commerce_refunds SET claimed_at=claimed_at - make_interval(secs => $2) - interval '1 second' WHERE operation_id=$1")
            .bind(operation)
            .bind(REFUND_CLAIM_STALE_AFTER.as_secs_f64())
            .execute(&h.pool)
            .await
            .unwrap();
        let result = adapter
            .deliver_refund_with(&fresh, &h.pool, operation)
            .await;
        let (state, attempt, reference) = refund_row(&h, operation).await;
        stale.release.notify_one();
        (result, stale_attempt, state, attempt, reference)
    };
    let (late, (reclaimed, stale_attempt, state, attempt, reference)) = tokio::join!(
        adapter.deliver_refund_with(&stale, &h.pool, operation),
        reclaim
    );
    reclaimed.unwrap();
    assert_eq!(state, "done");
    assert!(stale_attempt.is_some());
    assert_ne!(attempt, stale_attempt);
    assert_eq!(reference, Some(format!("refund:{payment}")));
    assert_eq!(dispatched_audits(&h).await, 1);
    late.unwrap();
    assert_eq!(stale.keys(), vec![payment]);
    assert_eq!(fresh.keys(), vec![payment]);
    let (state, final_attempt, reference) = refund_row(&h, operation).await;
    assert_eq!(
        (state.as_str(), final_attempt, reference),
        ("done", attempt, Some(format!("refund:{payment}")))
    );
    assert_eq!(dispatched_audits(&h).await, 1);
    h.close().await;
}
/// A provider error releases the claim back to pending so the outbox retry
/// can dispatch at once; the retry succeeds with one dispatch audit.
#[tokio::test]
async fn postgres_refund_provider_error_releases_claim_for_retry() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let (operation, payment) = queued_refund(&h).await;
    let adapter = h.effects().payments;
    let stub = RefundStub::default();
    stub.failures.store(1, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        adapter.deliver_refund_with(&stub, &h.pool, operation).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        refund_row(&h, operation).await,
        ("pending".into(), None, None)
    );
    assert_eq!(dispatched_audits(&h).await, 0);
    adapter
        .deliver_refund_with(&stub, &h.pool, operation)
        .await
        .unwrap();
    assert_eq!(stub.keys(), vec![payment, payment]);
    let (state, _, reference) = refund_row(&h, operation).await;
    assert_eq!(state, "done");
    assert_eq!(reference, Some(format!("refund:{payment}")));
    assert_eq!(dispatched_audits(&h).await, 1);
    h.close().await;
}
/// Runs a stale attempt and a re-claimed attempt at once and finishes the
/// stale one first, while the re-claimed attempt still holds the claim. The
/// stale attempt either records a reference or fails, by `stale_fails`.
async fn stale_attempt_finishes_under_a_live_reclaim(stale_fails: bool) {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let (operation, payment) = queued_refund(&h).await;
    let adapter = h.effects().payments;
    let stale = RefundStub::holding();
    if stale_fails {
        stale.failures.store(1, std::sync::atomic::Ordering::SeqCst);
    }
    let fresh = RefundStub::holding();
    let fresh_go = tokio::sync::Notify::new();
    let stale_done = tokio::sync::Notify::new();
    let stale_run = async {
        let result = adapter
            .deliver_refund_with(&stale, &h.pool, operation)
            .await;
        stale_done.notify_one();
        result
    };
    let fresh_run = async {
        fresh_go.notified().await;
        adapter
            .deliver_refund_with(&fresh, &h.pool, operation)
            .await
    };
    let driver = async {
        stale.entered.notified().await;
        let (_, stale_attempt, _) = refund_row(&h, operation).await;
        sqlx::query("UPDATE commerce_refunds SET claimed_at=claimed_at - make_interval(secs => $2) - interval '1 second' WHERE operation_id=$1")
            .bind(operation)
            .bind(REFUND_CLAIM_STALE_AFTER.as_secs_f64())
            .execute(&h.pool)
            .await
            .unwrap();
        fresh_go.notify_one();
        fresh.entered.notified().await;
        let (_, fresh_attempt, _) = refund_row(&h, operation).await;
        assert!(stale_attempt.is_some());
        assert_ne!(fresh_attempt, stale_attempt);
        stale.release.notify_one();
        stale_done.notified().await;
        // The stale attempt finished, but the re-claimed attempt still owns
        // the row: nothing was recorded and the claim was not released.
        assert_eq!(
            refund_row(&h, operation).await,
            ("refunding".into(), fresh_attempt, None)
        );
        assert_eq!(dispatched_audits(&h).await, 0);
        fresh.release.notify_one();
        fresh_attempt
    };
    let (late, settled, fresh_attempt) = tokio::join!(stale_run, fresh_run, driver);
    assert!(matches!(late, Err(Error::Unavailable)));
    settled.unwrap();
    assert_eq!(
        refund_row(&h, operation).await,
        (
            "done".into(),
            fresh_attempt,
            Some(format!("refund:{payment}"))
        )
    );
    assert_eq!(dispatched_audits(&h).await, 1);
    assert_eq!(stale.keys(), vec![payment]);
    assert_eq!(fresh.keys(), vec![payment]);
    h.close().await;
}
/// A stale attempt whose provider call succeeds after a re-claim cannot
/// record its reference over the live claim (fenced by attempt id).
#[tokio::test]
async fn postgres_refund_stale_finalize_cannot_overwrite_a_live_reclaim() {
    stale_attempt_finishes_under_a_live_reclaim(false).await;
}
/// A stale attempt whose provider call fails after a re-claim cannot
/// release the live claim back to pending (fenced by attempt id).
#[tokio::test]
async fn postgres_refund_stale_failure_cannot_release_a_live_reclaim() {
    stale_attempt_finishes_under_a_live_reclaim(true).await;
}
/// Only the last outbox attempt of an unsettled refund is reported for
/// operator reconciliation, with the row's state and attempt id.
#[tokio::test]
async fn postgres_refund_exhaustion_reports_only_the_last_unsettled_attempt() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let (operation, _) = queued_refund(&h).await;
    assert_eq!(
        effects::exhausted_refund(&h.pool, REFUND_MAX_ATTEMPTS - 1, operation).await,
        None
    );
    assert_eq!(
        effects::exhausted_refund(&h.pool, REFUND_MAX_ATTEMPTS, operation).await,
        Some(("pending".into(), None))
    );
    let attempt = Uuid::now_v7();
    sqlx::query("UPDATE commerce_refunds SET state='refunding',attempt_id=$2,claimed_at=now() WHERE operation_id=$1")
        .bind(operation)
        .bind(attempt)
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(
        effects::exhausted_refund(&h.pool, REFUND_MAX_ATTEMPTS, operation).await,
        Some(("refunding".into(), Some(attempt)))
    );
    let adapter = h.effects().payments;
    sqlx::query("UPDATE commerce_refunds SET claimed_at=claimed_at - make_interval(secs => $2) - interval '1 second' WHERE operation_id=$1")
        .bind(operation)
        .bind(REFUND_CLAIM_STALE_AFTER.as_secs_f64())
        .execute(&h.pool)
        .await
        .unwrap();
    adapter
        .deliver_refund_with(&RefundStub::default(), &h.pool, operation)
        .await
        .unwrap();
    assert_eq!(
        effects::exhausted_refund(&h.pool, REFUND_MAX_ATTEMPTS, operation).await,
        None
    );
    h.close().await;
}
/// A malformed provider reference is not recorded: the claim is released and
/// the retry records the well-formed one with a single dispatch audit.
#[tokio::test]
async fn postgres_refund_malformed_reference_releases_claim_for_retry() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let (operation, payment) = queued_refund(&h).await;
    let adapter = h.effects().payments;
    let stub = RefundStub::default();
    stub.malformed.store(1, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        adapter.deliver_refund_with(&stub, &h.pool, operation).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        refund_row(&h, operation).await,
        ("pending".into(), None, None)
    );
    assert_eq!(dispatched_audits(&h).await, 0);
    adapter
        .deliver_refund_with(&stub, &h.pool, operation)
        .await
        .unwrap();
    assert_eq!(stub.keys(), vec![payment, payment]);
    let (state, _, reference) = refund_row(&h, operation).await;
    assert_eq!(state, "done");
    assert_eq!(reference, Some(format!("refund:{payment}")));
    assert_eq!(dispatched_audits(&h).await, 1);
    h.close().await;
}
/// A recorded provider reference or a ledger-refunded intent settles the job
/// without calling the provider again.
#[tokio::test]
async fn postgres_refund_settled_rows_skip_the_provider() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let adapter = h.effects().payments;
    let (dispatched, payment) = queued_refund(&h).await;
    let stub = RefundStub::default();
    adapter
        .deliver_refund_with(&stub, &h.pool, dispatched)
        .await
        .unwrap();
    adapter
        .deliver_refund_with(&stub, &h.pool, dispatched)
        .await
        .unwrap();
    assert_eq!(stub.keys(), vec![payment]);
    assert_eq!(dispatched_audits(&h).await, 1);
    let (ledger, refunded) = queued_refund(&h).await;
    sqlx::query("UPDATE payment_intents SET state='refunded' WHERE id=$1")
        .bind(refunded)
        .execute(&h.pool)
        .await
        .unwrap();
    let untouched = RefundStub::default();
    for _ in 0..2 {
        adapter
            .deliver_refund_with(&untouched, &h.pool, ledger)
            .await
            .unwrap();
    }
    assert!(untouched.keys().is_empty());
    let (state, _, reference) = refund_row(&h, ledger).await;
    assert_eq!(state, "done");
    assert_eq!(reference.as_deref(), Some("verified-by-payment-ledger"));
    assert_eq!(dispatched_audits(&h).await, 2);
    h.close().await;
}
/// Marks the refund's `commerce.refund` job dead after its last attempt.
async fn kill_refund_job(h: &Harness, payment: Uuid) {
    let killed = sqlx::query("UPDATE outbox SET state='dead',attempts=max_attempts,leased_until=NULL WHERE kind='commerce.refund' AND idempotency_key=$1")
        .bind(payment.to_string())
        .execute(&h.pool)
        .await
        .expect("kill refund job")
        .rows_affected();
    assert_eq!(killed, 1);
}
#[tokio::test]
async fn postgres_legacy_refund_operator_leaves_durable_outcomes() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let (operation, refused) = queued_refund(&h).await;
    let provider = RefundStub {
        refuse: true,
        ..Default::default()
    };
    h.effects()
        .payments
        .deliver_refund_with(&provider, &h.pool, operation)
        .await
        .unwrap();
    let (_, charged_back) = queued_refund(&h).await;
    // A later chargeback preserves the older verified refund event.
    sqlx::query(
        "WITH intent AS (
            UPDATE payment_intents SET state='chargeback' WHERE id=$1 RETURNING id
         )
         INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state)
         SELECT uuidv7(),'test','refund:' || id::text,id,'refunded' FROM intent",
    )
    .bind(charged_back)
    .execute(&h.pool)
    .await
    .unwrap();
    for payment in [refused, charged_back] {
        kill_refund_job(&h, payment).await;
    }
    assert!(matches!(
        reconcile_dead_refunds(&h.pool, Uuid::nil(), false).await,
        Err(Error::Denied)
    ));
    for dry_run in [true, false] {
        assert!(
            reconcile_dead_refunds(&h.pool, h.actor, dry_run)
                .await
                .unwrap()
                .is_empty()
        );
    }
    for payment in [refused, charged_back] {
        assert_eq!(
            refund_job(&h, payment).await,
            ("dead".into(), REFUND_MAX_ATTEMPTS)
        );
    }
    assert_eq!(reconciled_audits(&h).await, 0);
    h.close().await;
}

/// Moves the row to `refunding` under an attempt claimed `age` seconds ago.
async fn claim_refund_row(h: &Harness, operation: Uuid, age: f64) -> Uuid {
    let attempt = Uuid::now_v7();
    sqlx::query("UPDATE commerce_refunds SET state='refunding',attempt_id=$2,claimed_at=now() - make_interval(secs => $3) WHERE operation_id=$1")
        .bind(operation)
        .bind(attempt)
        .bind(age)
        .execute(&h.pool)
        .await
        .expect("claim refund row");
    attempt
}
async fn refund_job(h: &Harness, payment: Uuid) -> (String, i32) {
    sqlx::query_as(
        "SELECT state,attempts FROM outbox WHERE kind='commerce.refund' AND idempotency_key=$1",
    )
    .bind(payment.to_string())
    .fetch_one(&h.pool)
    .await
    .expect("refund job")
}
async fn reconciled_audits(h: &Harness) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='commerce.refund.reconciled'")
        .fetch_one(&h.pool)
        .await
        .expect("reconciled audits")
}
/// Claims the revived job from the outbox and runs the delivery path on it.
async fn deliver_revived(h: &Harness, stub: &RefundStub, operation: Uuid) {
    let jobs = oteryn_db::outbox::claim(&h.pool, 10, 60)
        .await
        .expect("claim outbox");
    let job = jobs
        .iter()
        .find(|job| job.kind == "commerce.refund")
        .expect("revived job is claimable");
    assert_eq!(job.attempts, 1);
    assert_eq!(
        serde_json::from_str::<Value>(&job.payload).expect("payload"),
        json!({"operation":operation})
    );
    h.effects()
        .payments
        .deliver_refund_with(stub, &h.pool, operation)
        .await
        .expect("deliver revived refund");
    assert!(
        oteryn_db::outbox::finish(&h.pool, job, None, false)
            .await
            .expect("finish job")
    );
}
/// A dead job over a `pending` row is revived; delivery calls the provider
/// with the intent id and settles the row with one dispatch audit.
#[tokio::test]
async fn postgres_refund_reconcile_revives_dead_pending_row() {
    let _database_guard = oteryn_db::test_support::global_lock_guard()
        .await
        .expect("database guard");
    let Some(h) = Harness::new().await else {
        return;
    };
    let (operation, payment) = queued_refund(&h).await;
    kill_refund_job(&h, payment).await;
    let revived = reconcile_dead_refunds(&h.pool, h.actor, false)
        .await
        .expect("reconcile");
    assert_eq!(revived.len(), 1);
    assert_eq!(
        (
            revived[0].operation,
            revived[0].state.as_str(),
            revived[0].attempt
        ),
        (operation, "pending", None)
    );
    assert_eq!(refund_job(&h, payment).await, ("pending".into(), 0));
    assert_eq!(reconciled_audits(&h).await, 1);
    let stub = RefundStub::default();
    deliver_revived(&h, &stub, operation).await;
    assert_eq!(stub.keys(), vec![payment]);
    let (state, _, reference) = refund_row(&h, operation).await;
    assert_eq!(state, "done");
    assert_eq!(reference, Some(format!("refund:{payment}")));
    assert_eq!(dispatched_audits(&h).await, 1);
    assert_eq!(refund_job(&h, payment).await, ("done".into(), 1));
    h.close().await;
}
/// A dead job over a stale `refunding` claim is revived and settles; a fresh
/// claim is left alone with its job still dead.
#[tokio::test]
async fn postgres_refund_reconcile_revives_stale_refunding_row() {
    let _database_guard = oteryn_db::test_support::global_lock_guard()
        .await
        .expect("database guard");
    let Some(h) = Harness::new().await else {
        return;
    };
    let (fresh_op, fresh_pay) = queued_refund(&h).await;
    kill_refund_job(&h, fresh_pay).await;
    let fresh_attempt = claim_refund_row(&h, fresh_op, 0.0).await;
    let (operation, payment) = queued_refund(&h).await;
    kill_refund_job(&h, payment).await;
    let stale_attempt =
        claim_refund_row(&h, operation, REFUND_CLAIM_STALE_AFTER.as_secs_f64() + 1.0).await;
    let revived = reconcile_dead_refunds(&h.pool, h.actor, false)
        .await
        .expect("reconcile");
    assert_eq!(revived.len(), 1);
    assert_eq!(
        (
            revived[0].operation,
            revived[0].state.as_str(),
            revived[0].attempt
        ),
        (operation, "refunding", Some(stale_attempt))
    );
    assert_eq!(reconciled_audits(&h).await, 1);
    assert_eq!(refund_job(&h, fresh_pay).await.0, "dead");
    assert_eq!(
        refund_row(&h, fresh_op).await,
        ("refunding".into(), Some(fresh_attempt), None)
    );
    let stub = RefundStub::default();
    deliver_revived(&h, &stub, operation).await;
    assert_eq!(stub.keys(), vec![payment]);
    let (state, attempt, reference) = refund_row(&h, operation).await;
    assert_eq!(state, "done");
    assert_ne!(attempt, Some(stale_attempt));
    assert_eq!(reference, Some(format!("refund:{payment}")));
    assert_eq!(dispatched_audits(&h).await, 1);
    h.close().await;
}
/// A settled row, or one whose intent the ledger shows refunded, with a dead
/// job is neither revived nor audited and the provider is not called again.
#[tokio::test]
async fn postgres_refund_reconcile_leaves_settled_rows() {
    let _database_guard = oteryn_db::test_support::global_lock_guard()
        .await
        .expect("database guard");
    let Some(h) = Harness::new().await else {
        return;
    };
    let (operation, payment) = queued_refund(&h).await;
    let stub = RefundStub::default();
    h.effects()
        .payments
        .deliver_refund_with(&stub, &h.pool, operation)
        .await
        .expect("deliver");
    kill_refund_job(&h, payment).await;
    let before = refund_row(&h, operation).await;
    let revived = reconcile_dead_refunds(&h.pool, h.actor, false)
        .await
        .expect("reconcile");
    assert!(revived.is_empty());
    assert_eq!(refund_row(&h, operation).await, before);
    assert_eq!(refund_job(&h, payment).await.0, "dead");
    assert_eq!(reconciled_audits(&h).await, 0);
    assert_eq!(stub.keys(), vec![payment]);
    assert_eq!(dispatched_audits(&h).await, 1);
    let (ledger, refunded) = queued_refund(&h).await;
    kill_refund_job(&h, refunded).await;
    sqlx::query("UPDATE payment_intents SET state='refunded' WHERE id=$1")
        .bind(refunded)
        .execute(&h.pool)
        .await
        .expect("refund intent");
    let revived = reconcile_dead_refunds(&h.pool, h.actor, false)
        .await
        .expect("reconcile ledger-refunded");
    assert!(revived.is_empty());
    assert_eq!(refund_row(&h, ledger).await, ("pending".into(), None, None));
    assert_eq!(refund_job(&h, refunded).await.0, "dead");
    assert_eq!(reconciled_audits(&h).await, 0);
    h.close().await;
}
/// A dry run reports the dead refund and writes nothing; a non-staff actor
/// is refused.
#[tokio::test]
async fn postgres_refund_reconcile_dry_run_changes_nothing() {
    let _database_guard = oteryn_db::test_support::global_lock_guard()
        .await
        .expect("database guard");
    let Some(h) = Harness::new().await else {
        return;
    };
    let (operation, payment) = queued_refund(&h).await;
    kill_refund_job(&h, payment).await;
    let listed = reconcile_dead_refunds(&h.pool, h.actor, true)
        .await
        .expect("dry run");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].operation, operation);
    let (job_state, job_attempts) = refund_job(&h, payment).await;
    assert_eq!(job_state, "dead");
    assert_eq!(job_attempts, REFUND_MAX_ATTEMPTS);
    assert_eq!(reconciled_audits(&h).await, 0);
    assert_eq!(
        refund_row(&h, operation).await,
        ("pending".into(), None, None)
    );
    assert!(matches!(
        reconcile_dead_refunds(&h.pool, h.target, true).await,
        Err(Error::Denied)
    ));
    h.close().await;
}
/// A second run finds the revived job no longer dead and revives nothing.
#[tokio::test]
async fn postgres_refund_reconcile_is_idempotent() {
    let _database_guard = oteryn_db::test_support::global_lock_guard()
        .await
        .expect("database guard");
    let Some(h) = Harness::new().await else {
        return;
    };
    let (_, payment) = queued_refund(&h).await;
    kill_refund_job(&h, payment).await;
    let first = reconcile_dead_refunds(&h.pool, h.actor, false)
        .await
        .expect("first reconcile");
    let second = reconcile_dead_refunds(&h.pool, h.actor, false)
        .await
        .expect("second reconcile");
    assert_eq!((first.len(), second.len()), (1, 0));
    assert_eq!(reconciled_audits(&h).await, 1);
    assert_eq!(refund_job(&h, payment).await, ("pending".into(), 0));
    h.close().await;
}
#[tokio::test]
async fn postgres_staff_never_grant_premium_or_balance_to_themselves() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let service = h.service();
    let ctx = context(&h.pool, h.actor).await;
    let second = context(&h.pool, h.second).await;
    for command in [Command::Grant { days: 30 }, Command::Adjust { amount: 100 }] {
        assert!(matches!(
            service.submit(ctx, request(h.actor, command)).await,
            Err(Error::Denied)
        ));
    }
    // Nor does the approver approve a correction whose beneficiary they are.
    let req = request(h.second, Command::Adjust { amount: 100 });
    assert!(service.submit(ctx, req.clone()).await.unwrap().pending);
    assert!(matches!(
        service.approve(second, req.request_id).await,
        Err(Error::Denied)
    ));
    assert_eq!(h.count("premium_ledger").await, 0);
    assert_eq!(h.count("wallet_entries").await, 0);
    let denied: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='commerce.denied'")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(denied, 2);
    h.close().await;
}
async fn grant_entitlements(h: &Harness, request: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM premium_ledger WHERE request_id=$1 AND event_type='GRANT'",
    )
    .bind(request)
    .fetch_one(&h.pool)
    .await
    .unwrap()
}
#[tokio::test]
async fn postgres_grant_submit_is_pending_without_entitlement() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let service = h.service();
    let req = request(h.target, Command::Grant { days: 30 });
    let outcome = service
        .submit(context(&h.pool, h.actor).await, req.clone())
        .await
        .unwrap();
    assert!(outcome.pending);
    assert!(!outcome.replayed);
    assert_eq!(grant_entitlements(&h, req.request_id).await, 0);
    assert_eq!(h.count("premium_ledger").await, 0);
    assert_eq!(h.count("premium_authority").await, 0);
    h.close().await;
}
#[tokio::test]
async fn postgres_grant_proposer_cannot_approve_own_grant() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let service = h.service();
    let ctx = context(&h.pool, h.actor).await;
    let req = request(h.target, Command::Grant { days: 30 });
    assert!(service.submit(ctx, req.clone()).await.unwrap().pending);
    assert!(matches!(
        service.approve(ctx, req.request_id).await,
        Err(Error::Denied)
    ));
    assert_eq!(h.count("premium_ledger").await, 0);
    let open: bool =
        sqlx::query_scalar("SELECT result IS NULL FROM commerce_operations WHERE id=$1")
            .bind(req.request_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert!(open);
    h.close().await;
}
#[tokio::test]
async fn postgres_grant_second_staff_approval_records_reason_digest() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let service = h.service();
    let req = request(h.target, Command::Grant { days: 30 });
    assert!(
        service
            .submit(context(&h.pool, h.actor).await, req.clone())
            .await
            .unwrap()
            .pending
    );
    let outcome = service
        .approve(context(&h.pool, h.second).await, req.request_id)
        .await
        .unwrap();
    assert!(!outcome.pending);
    assert!(!outcome.replayed);
    assert_eq!(grant_entitlements(&h, req.request_id).await, 1);
    let (actor, days, digest): (Uuid, Option<i32>, Vec<u8>) = sqlx::query_as(
        "SELECT actor_id,duration_days,reason_sha256 FROM premium_ledger WHERE request_id=$1",
    )
    .bind(req.request_id)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(actor, h.actor);
    assert_eq!(days, Some(30));
    assert_eq!(digest, Sha256::digest(req.reason.as_bytes()).to_vec());
    let approved_by: Option<Uuid> =
        sqlx::query_scalar("SELECT approved_by FROM commerce_operations WHERE id=$1")
            .bind(req.request_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(approved_by, Some(h.second));
    h.close().await;
}
#[tokio::test]
async fn postgres_grant_approval_replay_is_idempotent() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let service = h.service();
    let approver = context(&h.pool, h.second).await;
    let req = request(h.target, Command::Grant { days: 7 });
    assert!(
        service
            .submit(context(&h.pool, h.actor).await, req.clone())
            .await
            .unwrap()
            .pending
    );
    assert!(
        !service
            .approve(approver, req.request_id)
            .await
            .unwrap()
            .replayed
    );
    let replay = service.approve(approver, req.request_id).await.unwrap();
    assert!(replay.replayed);
    assert!(!replay.pending);
    assert_eq!(grant_entitlements(&h, req.request_id).await, 1);
    assert_eq!(h.count("premium_ledger").await, 1);
    h.close().await;
}
#[tokio::test]
async fn postgres_grant_to_value_ineligible_account_refused_at_submit() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    sqlx::query(
        "UPDATE accounts SET email_change_blocked_until=now()+interval '1 day' WHERE id=$1",
    )
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();
    let req = request(h.target, Command::Grant { days: 30 });
    assert!(matches!(
        h.service()
            .submit(context(&h.pool, h.actor).await, req.clone())
            .await,
        Err(Error::Denied)
    ));
    assert_eq!(h.count("commerce_operations").await, 0);
    assert_eq!(h.count("premium_ledger").await, 0);
    let denied: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='commerce.denied' AND request_id=$1",
    )
    .bind(req.request_id)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(denied, 1);
    h.close().await;
}
async fn denied_audits(h: &Harness, request: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='commerce.denied' AND request_id=$1",
    )
    .bind(request)
    .fetch_one(&h.pool)
    .await
    .unwrap()
}
#[tokio::test]
async fn postgres_grant_replay_after_target_turns_ineligible_reports_recorded_state() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let service = h.service();
    let req = request(h.target, Command::Grant { days: 30 });
    assert!(
        service
            .submit(context(&h.pool, h.actor).await, req.clone())
            .await
            .unwrap()
            .pending
    );
    sqlx::query(
        "UPDATE accounts SET email_change_blocked_until=now()+interval '1 day' WHERE id=$1",
    )
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();
    for _ in 0..2 {
        let replay = service
            .submit(context(&h.pool, h.actor).await, req.clone())
            .await
            .unwrap();
        assert!(replay.replayed);
        assert!(replay.pending);
    }
    assert_eq!(denied_audits(&h, req.request_id).await, 0);
    assert_eq!(h.count("commerce_operations").await, 1);
    assert_eq!(h.count("premium_ledger").await, 0);
    h.close().await;
}
#[tokio::test]
async fn postgres_grant_approval_audit_failure_rolls_back_entitlement() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let service = h.service();
    let approver = context(&h.pool, h.second).await;
    let req = request(h.target, Command::Grant { days: 30 });
    assert!(
        service
            .submit(context(&h.pool, h.actor).await, req.clone())
            .await
            .unwrap()
            .pending
    );
    sqlx::raw_sql("CREATE FUNCTION refuse_grant_approval_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.action='commerce.approved' THEN RAISE EXCEPTION 'audit unavailable'; END IF; RETURN NEW; END $$; CREATE TRIGGER refuse_grant_approval_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION refuse_grant_approval_audit();").execute(&h.pool).await.unwrap();
    assert!(matches!(
        service.approve(approver, req.request_id).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(h.count("premium_ledger").await, 0);
    assert_eq!(h.count("premium_audit").await, 0);
    let (open, approved_by): (bool, Option<Uuid>) =
        sqlx::query_as("SELECT result IS NULL,approved_by FROM commerce_operations WHERE id=$1")
            .bind(req.request_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert!(open);
    assert_eq!(approved_by, None);
    sqlx::raw_sql("DROP TRIGGER refuse_grant_approval_audit ON audit_log; DROP FUNCTION refuse_grant_approval_audit();").execute(&h.pool).await.unwrap();
    let outcome = service.approve(approver, req.request_id).await.unwrap();
    assert!(!outcome.replayed);
    assert_eq!(grant_entitlements(&h, req.request_id).await, 1);
    h.close().await;
}
#[test]
fn reason_digest_decodes_only_a_full_hex_sha256() {
    let hash = hex::encode(Sha256::digest(b"Reviewed support request"));
    assert_eq!(
        effects::reason_digest(&hash).ok(),
        Some(<[u8; 32]>::from(Sha256::digest(
            b"Reviewed support request"
        )))
    );
    for bad in [
        String::new(),
        hash[..62].to_owned(),
        format!("{hash}00"),
        format!("+{}", &hash[1..]),
        format!("{}g", &hash[..63]),
        format!("{}é", &hash[..62]),
    ] {
        assert!(
            matches!(effects::reason_digest(&bad), Err(Error::Invalid)),
            "{bad}"
        );
    }
}

async fn login(app: axum::Router) -> (String, String) {
    let response = app
        .oneshot(
            HttpRequest::get("/admin/commerce")
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    (cookie, csrf)
}

fn localized_post(path: &str, cookie: &str, lang: &str, form: String) -> HttpRequest<Body> {
    HttpRequest::post(path)
        .header("host", "staff.test")
        .header("origin", "https://staff.test")
        .header("cookie", cookie)
        .header("accept-language", lang)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap()
}

async fn localized_page(app: &axum::Router, path: &str, cookie: &str, lang: &str) -> String {
    let response = app
        .clone()
        .oneshot(
            HttpRequest::get(path)
                .header("host", "staff.test")
                .header("cookie", cookie)
                .header("accept-language", lang)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    String::from_utf8(
        to_bytes(response.into_body(), 200_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

#[tokio::test]
async fn postgres_cancelled_proposals_report_recorded_result_in_both_locales() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let (coin_intent, _) = paid_coin_purchase(&h).await.unwrap();
    let legacy_intent = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
         VALUES ($1,$2,'test',$1::uuid::text,100,'PLN','succeeded')",
    )
    .bind(legacy_intent)
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();
    // Legacy refunds of test-provider intents require a browser checkout binding.
    sqlx::query(
        "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id)
         VALUES($1,$2,'fixture',100,100,'PLN',$1)",
    )
    .bind(legacy_intent)
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();

    // Legacy refunds use the payment ledger fixture; the rest use the configured domain.
    let app_for = |actor, flags, legacy: bool| {
        if legacy {
            return commerce_app(&h, actor, h.effects(), flags);
        }
        let mut effects = domain_effects(
            h.pool.clone(),
            flags,
            Some(h.effects().payments),
            oteryn_store::purchase::Settings::default(),
        );
        effects.payments.coin_refunds =
            Some(native_refund_dispatch(&h).expect("coin refund fixture must be enabled"));
        commerce_app(&h, actor, effects, flags)
    };
    let (proposer_cookie, proposer_csrf) = login(app_for(h.actor, flags(), false)).await;
    let (reviewer_cookie, reviewer_csrf) = login(app_for(h.second, flags(), false)).await;

    for (action, target, amount, off_flags) in [
        (
            "grant",
            h.target,
            "&days=7",
            Flags {
                premium: false,
                ..flags()
            },
        ),
        (
            "adjust",
            h.target,
            "&amount=10",
            Flags {
                wallet: false,
                ..flags()
            },
        ),
        (
            "refund",
            legacy_intent,
            "",
            Flags {
                refunds: false,
                ..flags()
            },
        ),
        (
            "refund-coins",
            coin_intent,
            "&amount=10",
            Flags {
                refunds: false,
                ..flags()
            },
        ),
    ] {
        let id = Uuid::now_v7();
        let path = format!("/admin/commerce/{action}");
        let cancel = format!("/admin/commerce/cancellations/{id}");
        let legacy_refund = action == "refund";
        let app = |actor, flags| app_for(actor, flags, legacy_refund);
        let proposer = app(h.actor, flags());
        let reviewer = app(h.second, flags());
        let reason = if legacy_refund {
            "refund_requested"
        } else {
            "Reviewed+support+request"
        };
        let form = |csrf: &str, reason: &str| {
            format!("_csrf={csrf}&request_id={id}&target={target}&reason={reason}{amount}")
        };
        let submit = async |app: &axum::Router, lang, csrf, reason| {
            app.clone()
                .oneshot(localized_post(
                    &path,
                    &proposer_cookie,
                    lang,
                    form(csrf, reason),
                ))
                .await
                .unwrap()
        };
        for _ in 0..2 {
            let response = submit(&proposer, "en", &proposer_csrf, reason).await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER, "{action}");
            assert_eq!(response.headers()["location"], "/admin/commerce");
        }

        let off = app(h.actor, off_flags);
        for lang in ["en", "pl"] {
            let html = localized_page(&off, "/admin/commerce", &proposer_cookie, lang).await;
            assert!(!html.contains(&format!("action=\"{path}\"")));
            assert!(!html.contains(&id.to_string()));
            assert!(html.contains(if action == "grant" {
                "action=\"/admin/commerce/adjust\""
            } else {
                "action=\"/admin/commerce/grant\""
            }));
        }
        let html = localized_page(&reviewer, "/admin/commerce", &reviewer_cookie, "en").await;
        assert!(html.contains(&cancel));
        let withdrawn = if action.starts_with("refund") {
            "refund_withdrawn"
        } else {
            "value_withdrawn"
        };
        let response = reviewer
            .clone()
            .oneshot(localized_post(
                &cancel,
                &reviewer_cookie,
                "en",
                format!("_csrf={reviewer_csrf}&reason={withdrawn}"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);

        // A new router handles the retry using the original form and the stored result.
        let restarted = app(h.actor, flags());
        for (lang, message) in [
            (
                "en",
                "This request was cancelled and can no longer be approved.",
            ),
            (
                "pl",
                "Wniosek został anulowany i nie można go już zatwierdzić.",
            ),
        ] {
            assert_eq!(
                submit(&off, lang, &proposer_csrf, reason).await.status(),
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                submit(&restarted, lang, "bad", reason).await.status(),
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                submit(&restarted, lang, &proposer_csrf, "short")
                    .await
                    .status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
            let response = submit(
                &restarted,
                lang,
                &proposer_csrf,
                "A+different+support+request",
            )
            .await;
            // Legacy refunds accept only their reason code, so free text is invalid.
            let changed = if legacy_refund {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::CONFLICT
            };
            assert_eq!(response.status(), changed);
            let body = to_bytes(response.into_body(), 10_000).await.unwrap();
            assert!(!std::str::from_utf8(&body).unwrap().contains(message));

            let response = submit(&restarted, lang, &proposer_csrf, reason).await;
            assert_eq!(
                response.status(),
                StatusCode::CONFLICT,
                "{action} in {lang}"
            );
            assert!(!response.headers().contains_key("location"));
            let body = to_bytes(response.into_body(), 10_000).await.unwrap();
            let html = std::str::from_utf8(&body).unwrap();
            assert!(html.contains(&format!("<html lang=\"{lang}\">")));
            assert!(html.contains(message));
            assert!(html.contains("href=\"/admin/commerce\""));
            let queue = localized_page(&restarted, "/admin/commerce", &proposer_cookie, lang).await;
            assert!(!queue.contains(&id.to_string()));
        }
        let response = reviewer
            .clone()
            .oneshot(localized_post(
                &path,
                &reviewer_cookie,
                "en",
                form(&reviewer_csrf, reason),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = to_bytes(response.into_body(), 10_000).await.unwrap();
        assert!(
            !std::str::from_utf8(&body)
                .unwrap()
                .contains("was cancelled")
        );

        let saved: (Uuid, Value) =
            sqlx::query_as("SELECT approved_by,result FROM commerce_operations WHERE id=$1")
                .bind(id)
                .fetch_one(&h.pool)
                .await
                .unwrap();
        assert_eq!(saved, (h.second, json!({"status":"cancelled"})));
        let actions: Vec<String> =
            sqlx::query_scalar("SELECT action FROM audit_log WHERE request_id=$1 ORDER BY action")
                .bind(id)
                .fetch_all(&h.pool)
                .await
                .unwrap();
        assert_eq!(actions, ["commerce.cancelled", "commerce.requested"]);
        assert_eq!(grant_entitlements(&h, id).await, 0);
    }
    assert_eq!(h.count("commerce_operations").await, 4);
    assert_eq!(h.count("wallet_operations").await, 1); // The fixture credit only.
    assert_eq!(h.count("commerce_refunds").await, 0);
    assert_eq!(h.count("outbox").await, 0);
    h.close().await;
}

fn commerce_app(
    h: &Harness,
    actor: Uuid,
    effects: impl Effects + 'static,
    flags: Flags,
) -> axum::Router {
    router(
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(actor, h.pool.clone()),
        Authority(h.pool.clone()),
        effects,
        flags,
    )
}

async fn commerce_get(app: &axum::Router, path: &str, status: StatusCode) -> String {
    let response = app
        .clone()
        .oneshot(
            HttpRequest::get(path)
                .header("host", "staff.test")
                .header("accept-language", "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), status);
    String::from_utf8(
        to_bytes(response.into_body(), 200_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

async fn commerce_post(app: &axum::Router, path: &str, cookie: &str, body: String) -> StatusCode {
    app.clone()
        .oneshot(
            HttpRequest::post(path)
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn cancelled_refund_cannot_be_replayed_as_approved() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let payment = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES ($1,$2,'test',$1::uuid::text,250,'PLN','succeeded')")
        .bind(payment).bind(h.target).execute(&h.pool).await.unwrap();
    let refund = h
        .service()
        .submit(
            context(&h.pool, h.actor).await,
            request(payment, Command::Refund),
        )
        .await
        .unwrap();
    let app = commerce_app(&h, h.second, h.effects(), flags());
    let (cookie, csrf) = login(app.clone()).await;
    let cancel = format!("/admin/commerce/cancellations/{}", refund.id);
    let approve = format!("/admin/commerce/approvals/{}", refund.id);
    for _ in 0..2 {
        assert_eq!(
            commerce_post(
                &app,
                &cancel,
                &cookie,
                format!("_csrf={csrf}&reason=refund_withdrawn")
            )
            .await,
            StatusCode::SEE_OTHER
        );
    }
    assert_eq!(
        commerce_post(
            &app,
            &approve,
            &cookie,
            format!("_csrf={csrf}&reason=refund_verified")
        )
        .await,
        StatusCode::CONFLICT
    );
    assert_eq!(h.count("commerce_refunds").await, 0);
    assert_eq!(h.count("outbox").await, 0);
    h.close().await;
}

#[tokio::test]
async fn payments_off_disables_staff_evidence_links_and_direct_lookups() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES($1,$2,'test',$1::uuid::text,499,'PLN','refunded')")
        .bind(id).bind(h.target).execute(&h.pool).await.unwrap();
    let enabled = commerce_app(&h, h.actor, h.effects(), flags());
    let disabled = commerce_app(
        &h,
        h.actor,
        h.effects(),
        Flags {
            payments: false,
            ..flags()
        },
    );
    let lookup = format!("/admin/commerce?intent={id}&event=evt_fixture");
    let html = commerce_get(&enabled, &lookup, StatusCode::OK).await;
    assert!(html.contains("<dd>4.99 PLN</dd>"));
    assert!(html.contains(r##"href="#payment-qualification""##));
    assert!(html.contains(r#"href="/admin/commerce/operation-status""#));
    let html = commerce_get(&disabled, "/admin/commerce", StatusCode::OK).await;
    assert!(!html.contains("payment-qualification"));
    assert!(!html.contains("operation-status"));
    commerce_get(&disabled, &lookup, StatusCode::NOT_FOUND).await;
    commerce_get(
        &disabled,
        "/admin/commerce?event=evt_fixture",
        StatusCode::NOT_FOUND,
    )
    .await;
    commerce_get(
        &disabled,
        "/admin/commerce/operation-status",
        StatusCode::NOT_FOUND,
    )
    .await;
    h.close().await;
}

#[tokio::test]
async fn staff_can_review_stripe_without_the_test_adapter() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES($1,$2,'stripe','cs_fixture',499,'PLN','succeeded')")
        .bind(id).bind(h.target).execute(&h.pool).await.unwrap();
    let app = commerce_app(
        &h,
        h.actor,
        domain_effects(
            h.pool.clone(),
            flags(),
            None,
            oteryn_store::purchase::Settings::default(),
        ),
        flags(),
    );
    let (cookie, csrf) = login(app.clone()).await;
    let reason = "reason=evidence_reviewed";
    let path = "/admin/commerce/reconcile";
    assert_eq!(
        commerce_post(
            &app,
            path,
            &cookie,
            format!(
                "_csrf={csrf}&request_id={}&id={}&version={}&{reason}",
                Uuid::now_v7(),
                Uuid::now_v7(),
                "0".repeat(64)
            )
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let operation = Uuid::now_v7();
    let page = commerce_get(&app, &format!("{path}?id={id}"), StatusCode::OK).await;
    let version = page
        .split_once("name=\"version\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let form = format!("_csrf={csrf}&request_id={operation}&id={id}&version={version}&{reason}");
    assert_eq!(
        commerce_post(&app, path, &cookie, form).await,
        StatusCode::SEE_OTHER
    );
    let (state, result): (String, Value) = sqlx::query_as(
        "SELECT i.state,o.result FROM commerce_operations o JOIN payment_intents i ON i.id=o.target_id WHERE o.id=$1"
    ).bind(operation).fetch_one(&h.pool).await.unwrap();
    assert_eq!(state, "succeeded");
    assert_eq!(
        json!({"resolution_code":result["resolution_code"],"state":result["state"],"intent":result["intent"]}),
        json!({"resolution_code":"reviewed_no_payment_state_change","state":"succeeded","intent":id})
    );
    assert_eq!(result["review_version"], version);
    assert!(result["intent_updated_at"].is_string());
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(h.target)
        .execute(&h.pool)
        .await
        .unwrap();
    let fresh = Uuid::now_v7();
    assert_eq!(
        commerce_post(
            &app,
            path,
            &cookie,
            format!("_csrf={csrf}&request_id={fresh}&id={id}&version={version}&{reason}")
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(h.count("commerce_operations").await, 1);
    assert_eq!(h.count("outbox").await, 0);
    h.close().await;
}

#[tokio::test]
async fn postgres_catalog_displays_browser_checkout_availability() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let catalog = oteryn_store::catalog::Catalog::parse(
        br#"{"contract_version":1,"offers":[{"offer_key":"premium-time","currency":"COINS","unit_price":"25","max_quantity":1,"purchasable":true,"units":[{"product_id":"oteryn.premium_time","product_version":"1","unit_kind":"PREMIUM_TIME","grant_key":"premium_time","grant_revision":"1","quantity":5}]}]}"#,
    )
    .unwrap();
    assert!(catalog.offers()[0].available());
    let mut tx = h.pool.begin().await.unwrap();
    assert!(
        oteryn_store::catalog::insert_revision(&mut tx, &catalog, h.actor)
            .await
            .unwrap()
    );
    tx.commit().await.unwrap();
    sqlx::query("UPDATE store_active_catalog SET catalog_revision=$1 WHERE id=1")
        .bind(catalog.revision())
        .execute(&h.pool)
        .await
        .unwrap();
    let request = |path: &str| {
        HttpRequest::get(path)
            .header("host", "staff.test")
            .body(Body::empty())
            .unwrap()
    };
    let app_for = |actor, override_setting: Option<(&str, Option<&str>)>| {
        let routes = panels::catalog::staging(h.pool.clone(), |key| {
            if let Some((name, value)) = override_setting
                && key == name
            {
                return value.map(str::to_owned);
            }
            match key {
                "OTERYN_SHOP_ENABLED"
                | "OTERYN_PREMIUM_ENABLED"
                | "OTERYN_LCFA_ENABLED"
                | "PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED"
                | "PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED" => Some("true".into()),
                "OTERYN_ENV" => Some("testing".into()),
                "OTERYN_LCFA_SOURCE_AUTHORITY" => Some("roster.game.test".into()),
                "PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS" => {
                    Some(r#"["PREMIUM_TIME"]"#.into())
                }
                "PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY" => Some("testing.game".into()),
                "PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY" => {
                    Some("store.game.test".into())
                }
                _ => None,
            }
        });
        crate::web::guarded(
            routes.layer(axum::Extension(oteryn_ui::Chrome::default())),
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            rbac::Permission::ImportStoreCatalog,
        )
    };
    let path = "/admin/store-catalog?lang=en";
    for override_setting in [
        Some(("OTERYN_SHOP_ENABLED", None)),
        Some(("PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED", None)),
        Some(("PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED", None)),
        Some(("PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY", None)),
        Some(("OTERYN_PREMIUM_ENABLED", Some("false"))),
        Some((
            "PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS",
            Some(r#"["ITEM"]"#),
        )),
        Some(("PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS", Some("[]"))),
        Some(("OTERYN_LCFA_ENABLED", Some("false"))),
        Some(("OTERYN_LCFA_SOURCE_AUTHORITY", None)),
        Some(("OTERYN_LCFA_SOURCE_AUTHORITY", Some(""))),
        None,
    ] {
        let response = app_for(h.actor, override_setting)
            .oneshot(request(path))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            to_bytes(response.into_body(), 200_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("<p>Catalog purchase flag · Available for purchase</p>"));
        let expected = if override_setting.is_none() {
            "<p>Browser Store checkout · Available for purchase</p>"
        } else {
            "<p>Browser Store checkout · Unavailable for purchase</p>"
        };
        assert!(html.contains(expected), "{override_setting:?}: {html}");
    }
    let mut sessions = Vec::new();
    for account in [h.actor, h.target] {
        let (proof, cookie) = crate::test_staff::proof_with_cookie(&h.pool, account)
            .await
            .unwrap();
        let token: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(proof.session_hash.as_slice())
                .fetch_one(&h.pool)
                .await
                .unwrap();
        sessions.push((cookie, token));
    }
    let fields = format!(
        "current={}&offer=premium-time&new_offer=premium-week&price=45&reason=new_offer",
        catalog.revision()
    );
    for (index, account, valid_csrf, body, expected) in [
        (1, h.target, true, fields.clone(), StatusCode::FORBIDDEN),
        (0, h.actor, false, fields.clone(), StatusCode::FORBIDDEN),
        (
            0,
            h.actor,
            true,
            fields.replace("new_offer=premium-week", "new_offer=INVALID"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            0,
            h.actor,
            true,
            fields.replace("new_offer=premium-week", "new_offer=premium-time"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            0,
            h.actor,
            true,
            fields.replace("price=45", "price=0"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            0,
            h.actor,
            true,
            fields.replace("reason=new_offer", "reason="),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            0,
            h.actor,
            true,
            fields.replace(catalog.revision(), &"a".repeat(64)),
            StatusCode::CONFLICT,
        ),
        (0, h.actor, true, fields.clone(), StatusCode::SEE_OTHER),
        (0, h.actor, true, fields, StatusCode::SEE_OTHER),
    ] {
        let (cookie, token) = &sessions[index];
        let token = if valid_csrf { token } else { "bad" };
        let response = app_for(account, None)
            .oneshot(
                HttpRequest::post(path)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={token}&{body}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{body}");
    }
    let audit: Vec<(String, serde_json::Value, serde_json::Value)> = sqlx::query_as(
        "SELECT staff_reason,before,after FROM audit_log WHERE action='store.catalog.offer.staged' AND actor=$1"
    )
    .bind(h.actor)
    .fetch_all(&h.pool)
    .await
    .unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0, "new_offer");
    assert_eq!(
        audit[0].1,
        serde_json::json!({"revision": catalog.revision(), "offer": null})
    );
    assert_eq!(audit[0].2["offer"], "premium-week");
    assert_eq!(audit[0].2["unit_price"], 45);
    assert_eq!(h.count("store_offers").await, 1);
    let forbidden = app_for(h.target, None)
        .oneshot(request(path))
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    let bad_query = app_for(h.actor, None)
        .oneshot(request("/admin/store-catalog?lang=en&unknown=1"))
        .await
        .unwrap();
    assert_eq!(bad_query.status(), StatusCode::BAD_REQUEST);
    h.close().await;
}

#[tokio::test]
async fn commerce_review_owner_cannot_cancel_refund() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let payment = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES ($1,$2,'test',$3,250,'PLN','succeeded')")
        .bind(payment).bind(h.second).bind(payment.to_string()).execute(&h.pool).await.unwrap();
    let refund = h
        .service()
        .submit(
            context(&h.pool, h.actor).await,
            request(payment, Command::Refund),
        )
        .await
        .unwrap();
    let app = router(
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(h.second, h.pool.clone()),
        Authority(h.pool.clone()),
        h.effects(),
        flags(),
    );
    let id = refund.id;
    let (cookie, csrf) = login(app.clone()).await;
    let response = app
        .oneshot(
            HttpRequest::post(format!("/admin/commerce/cancellations/{id}"))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&reason=refund_withdrawn")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    h.close().await;
}

#[tokio::test]
async fn postgres_refund_forms_require_a_configured_provider() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let payment = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES ($1,$2,'test',$3,250,'PLN','succeeded')")
        .bind(payment).bind(h.target).bind(payment.to_string()).execute(&h.pool).await.unwrap();
    // A request queued while the sandbox adapter was configured.
    let refund = h
        .service()
        .submit(
            context(&h.pool, h.actor).await,
            request(payment, Command::Refund),
        )
        .await
        .unwrap();
    let app_for = |flags| {
        crate::web::guarded(
            http::configured_routes(
                h.pool.clone(),
                flags,
                None,
                oteryn_store::purchase::Settings::default(),
            ),
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(h.second, h.pool.clone()),
            Authority(h.pool.clone()),
            rbac::Permission::Access,
        )
    };
    let app = app_for(flags());
    let id = refund.id;
    for (lang, notice, approve) in [
        (
            "en",
            "No compatible refund provider is configured.",
            "Approve as a second staff member",
        ),
        (
            "pl",
            "Nie skonfigurowano zgodnego operatora zwrotów.",
            "Zatwierdź jako druga osoba z zespołu",
        ),
    ] {
        let html = localized_page(
            &app,
            "/admin/commerce",
            &format!("portal_language={lang}"),
            lang,
        )
        .await;
        assert!(html.contains("action=\"/admin/commerce/adjust\""));
        assert!(!html.contains("action=\"/admin/commerce/refund\""));
        assert!(!html.contains("action=\"/admin/commerce/refund-coins\""));
        assert_eq!(
            html.matches(notice).count(),
            2,
            "page and pending request notices"
        );
        assert!(html.contains(&format!(
            "formaction=\"/admin/commerce/cancellations/{id}\""
        )));
        assert!(!html.contains(&format!(">{approve}</button>")));
    }
    let legacy = commerce_app(&h, h.second, h.effects(), flags());
    let legacy_page = commerce_get(&legacy, "/admin/commerce?lang=en", StatusCode::OK).await;
    assert!(legacy_page.contains("action=\"/admin/commerce/refund\""));
    assert!(!legacy_page.contains("action=\"/admin/commerce/refund-coins\""));
    assert!(
        legacy_page
            .contains("The current payment provider cannot refund a selected number of coins.")
    );
    assert!(legacy_page.contains(">Approve as a second staff member</button>"));
    for (account, visible) in [(h.target, true), (h.actor, false)] {
        let history = commerce_get(
            &legacy,
            &format!("/admin/commerce/reconcile?account={account}&lang=en"),
            StatusCode::OK,
        )
        .await;
        assert_eq!(history.contains(&refund.id.to_string()), visible);
    }
    commerce_get(
        &legacy,
        "/admin/commerce/reconcile?account=invalid",
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    let reviews: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO commerce_operations(id, actor_id, target_id, command, reason_sha256, requires_approval, result)
         SELECT gen_random_uuid(), $1, $2, jsonb_build_object('kind','reconcile'), repeat('0',64), false,
                jsonb_build_object('resolution_code','reviewed_no_payment_state_change')
         FROM generate_series(1,26) RETURNING id",
    ).bind(h.second).bind(payment).fetch_all(&h.pool).await.unwrap();
    let recent = commerce_get(
        &legacy,
        &format!("/admin/commerce/reconcile?account={}&lang=en", h.target),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        reviews
            .iter()
            .filter(|id| recent.contains(&id.to_string()))
            .count(),
        25
    );
    assert!(!recent.contains(&refund.id.to_string()));
    let disabled = Flags {
        refunds: false,
        ..flags()
    };
    let html = commerce_get(
        &app_for(disabled),
        "/admin/commerce?lang=en",
        StatusCode::OK,
    )
    .await;
    assert!(!html.contains("No compatible refund provider is configured."));
    assert!(!html.contains(&id.to_string()));

    let (cookie, csrf) = login(app.clone()).await;
    assert_eq!(
        commerce_post(
            &app,
            &format!("/admin/commerce/cancellations/{id}"),
            &cookie,
            format!("_csrf={csrf}&reason=refund_withdrawn"),
        )
        .await,
        StatusCode::SEE_OTHER
    );
    let result: Value = sqlx::query_scalar("SELECT result FROM commerce_operations WHERE id=$1")
        .bind(id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(result["status"], "cancelled");
    assert_eq!(h.count("outbox").await, 0);
    h.close().await;
}

#[tokio::test]
async fn commerce_review_displays_refund_amount() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let actor = context(&h.pool, h.actor).await;
    for currency in ["PLN", "JPY", "KWD"] {
        let payment = Uuid::now_v7();
        sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES ($1,$2,'test',$3,250,$4,'succeeded')")
            .bind(payment).bind(h.target).bind(payment.to_string()).bind(currency)
            .execute(&h.pool).await.unwrap();
        h.service()
            .submit(actor, request(payment, Command::Refund))
            .await
            .unwrap();
    }
    let app = router(
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(h.second, h.pool.clone()),
        Authority(h.pool.clone()),
        h.effects(),
        flags(),
    );
    for (language, label) in [("en", "Refund amount"), ("pl", "Kwota zwrotu")] {
        let response = app
            .clone()
            .oneshot(
                HttpRequest::get("/admin/commerce")
                    .header("host", "staff.test")
                    .header("accept-language", language)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            to_bytes(response.into_body(), 200000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        for reason in ["refund_requested", "refund_verified", "refund_withdrawn"] {
            assert!(html.contains(&format!(r#"<option value="{reason}">"#)));
        }
        for amount in ["2.50 PLN", "250 JPY", "0.250 KWD"] {
            assert!(
                html.contains(&format!("<p>{label}: {amount}</p>")),
                "missing {label}: {amount}"
            );
        }
    }
}

#[tokio::test]
async fn credited_topup_blocks_refund() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let (operation, payment) = queued_refund(&h).await;
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(h.target)
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'top_up',$2,100)",
    )
    .bind(payment)
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();
    let adapter = h.effects().payments;
    let stub = RefundStub::default();
    assert!(
        matches!(
            adapter.deliver_refund_with(&stub, &h.pool, operation).await,
            Err(Error::Conflict)
        ),
        "worker accepted credited intent"
    );
    assert!(stub.keys().is_empty());
    let mut tx = h.pool.begin().await.unwrap();
    let mut refund = request(payment, Command::Refund);
    refund.request_id = operation;
    assert!(matches!(
        adapter.inspect(&mut tx, &refund).await,
        Err(Error::Conflict)
    ));
    // Remove the prior queue entry so uniqueness cannot mask an ineligible approval.
    sqlx::query("DELETE FROM commerce_refunds WHERE operation_id=$1")
        .bind(operation)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(matches!(
        adapter.apply(&mut tx, &refund).await,
        Err(Error::Conflict)
    ));
    tx.rollback().await.unwrap();
    h.close().await;
}

#[tokio::test]
async fn provider_refusal_is_terminal() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    // A new fallback job must not inherit a staff-granted lifetime ceiling.
    for (attempts, max_attempts, fresh_budget) in [(0, 5, 5), (103, 103, 100)] {
        let Some(h) = Harness::new().await else {
            return;
        };
        let (operation, payment) = queued_refund(&h).await;
        let adapter = h.effects().payments;
        sqlx::query(
            "INSERT INTO outbox(kind,payload,idempotency_key,state,attempts,max_attempts)
                 VALUES('wallet.top_up',jsonb_build_object('intent_id',$1::uuid),$2,'dead',$3,$4)",
        )
        .bind(payment)
        .bind(payment.to_string())
        .bind(attempts)
        .bind(max_attempts)
        .execute(&h.pool)
        .await
        .unwrap();
        let provider = RefundStub {
            refuse: true,
            ..Default::default()
        };
        adapter
            .deliver_refund_with(&provider, &h.pool, operation)
            .await
            .unwrap();
        adapter
            .deliver_refund_with(&provider, &h.pool, operation)
            .await
            .unwrap();
        assert_eq!(
            provider.keys(),
            vec![payment],
            "terminal refusal was retried"
        );
        let outcome: Option<String> = sqlx::query_scalar(
            "SELECT result->>'refund_outcome' FROM commerce_operations WHERE id=$1",
        )
        .bind(operation)
        .fetch_one(&h.pool)
        .await
        .unwrap();
        assert_eq!(outcome.as_deref(), Some("refused"));
        let retries: Vec<(i32, i32)> = sqlx::query_as(
            "SELECT attempts,max_attempts FROM outbox
         WHERE kind='wallet.top_up' AND state='pending' AND payload->>'intent_id'=$1",
        )
        .bind(payment.to_string())
        .fetch_all(&h.pool)
        .await
        .unwrap();
        assert_eq!(retries, [(0, fresh_budget)]);
        h.close().await;
    }
}

#[tokio::test]
async fn postgres_unbound_checkout_review_records_order_evidence() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let order = Uuid::now_v7();
    // Stripe recovery flagged this order before creating the reserved intent.
    sqlx::query(
        "WITH quote AS (
            INSERT INTO coin_purchase_quotes
                (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
            VALUES (uuidv7(),$2,uuidv7(),500,499,'PLN',2,'testing',now())
            RETURNING id,package_id
        )
        INSERT INTO coin_purchase_orders
            (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,
             environment,payment_intent_id,state,code,review_required,stripe_checkout_started_at)
        SELECT $1,$2,uuidv7(),id,package_id,500,499,'PLN',2,'testing',$1,
               'processing','COIN_ORDER_REVIEW_REQUIRED',true,now()-interval '23 hours' FROM quote",
    )
    .bind(order)
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO stripe_checkouts(order_id) VALUES ($1)")
        .bind(order)
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO stripe_checkout_requests
            (order_id,environment,merchant,request_key,minor_units,currency,request_body,status)
         VALUES ($1,'testing','fixture',$1,499,'PLN','private provider request','review')",
    )
    .bind(order)
    .execute(&h.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO audit_log(action,target,before,after,request_id)
         VALUES ('stripe.payment_review',$1,'null',jsonb_build_object('reason','provider_key_expiring'),uuidv7())",
    )
    .bind(order.to_string())
    .execute(&h.pool)
    .await
    .unwrap();

    let app_for = |actor, flags| {
        router(
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            h.effects(),
            flags,
        )
    };
    let app = app_for(h.actor, flags());
    let path = "/admin/commerce/reconcile";
    let queue = format!("{path}?lang=en&queue=true&account={}", h.target);
    let detail = format!("{path}?lang=en&order={order}");
    let get = |uri: &str| {
        HttpRequest::get(uri)
            .header("host", "staff.test")
            .body(Body::empty())
            .unwrap()
    };
    let html = async |response: axum::response::Response| {
        assert_eq!(response.status(), StatusCode::OK);
        String::from_utf8(
            to_bytes(response.into_body(), 200000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    };
    let queue_html = html(app.clone().oneshot(get(&queue)).await.unwrap()).await;
    assert!(
        queue_html.contains(&format!("order={order}")),
        "the flagged order must be discoverable in the payer's review queue"
    );
    let response = app.clone().oneshot(get(&detail)).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let body = html(response).await;
    for evidence in [
        "Checkout without a payment intent",
        "COIN_ORDER_REVIEW_REQUIRED",
        "provider_key_expiring",
        "4.99 PLN",
        "500 COINS",
    ] {
        assert!(body.contains(evidence), "missing {evidence}");
    }
    assert!(!body.contains("private provider request"));
    assert!(!body.contains("Full refund"));
    let field = |body: &str, name| {
        body.split_once(&format!("name=\"{name}\" value=\""))
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .to_owned()
    };
    let token = field(&body, "_csrf");
    let old_version = field(&body, "version");
    let review = Uuid::now_v7();
    let post = |subject: &str, csrf: &str, version: &str| {
        HttpRequest::post(format!("{path}?lang=en"))
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&request_id={review}&reason=evidence_reviewed&version={version}&{subject}"
            )))
            .unwrap()
    };
    let subject = format!("order={order}");
    sqlx::query("UPDATE coin_purchase_orders SET revision=revision+1 WHERE id=$1")
        .bind(order)
        .execute(&h.pool)
        .await
        .unwrap();
    let response = app
        .clone()
        .oneshot(
            HttpRequest::get(&detail)
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let version = field(&html(response).await, "version");
    for (input, csrf, submitted, status) in [
        (
            subject.clone(),
            "bad",
            version.as_str(),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("id={order}&{subject}"),
            token.as_str(),
            version.as_str(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            subject.clone(),
            token.as_str(),
            "bogus",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            subject.clone(),
            token.as_str(),
            old_version.as_str(),
            StatusCode::CONFLICT,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(post(&input, csrf, submitted))
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    assert_eq!(h.count("commerce_operations").await, 0);

    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(post(&subject, &token, &version))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], detail);
    }
    let operation: (Uuid, String) = sqlx::query_as(
        "SELECT target_id,result->>'review_version' FROM commerce_operations WHERE id=$1",
    )
    .bind(review)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(operation.0, order);
    assert_eq!(operation.1, version);
    assert_eq!(h.count("commerce_operations").await, 1);
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log
         WHERE action='commerce.checkout.reviewed' AND actor=$1 AND target=$2 AND request_id=$3",
    )
    .bind(h.actor)
    .bind(order.to_string())
    .bind(review)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(audits, 1);
    assert_eq!(h.count("payment_intents").await, 0);
    assert_eq!(h.count("outbox").await, 0);
    let state: (String, bool, i64, Option<String>) = sqlx::query_as(
        "SELECT state,review_required,revision,checkout_url FROM coin_purchase_orders WHERE id=$1",
    )
    .bind(order)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(state, ("processing".into(), true, 2, None));
    let queue_html = html(app.clone().oneshot(get(&queue)).await.unwrap()).await;
    assert!(!queue_html.contains(&format!("order={order}")));
    let detail_html = html(app.clone().oneshot(get(&detail)).await.unwrap()).await;
    assert!(detail_html.contains("Last review recorded"));

    // A conflicting payment can occupy the reserved UUID without binding the
    // checkout. Put both subjects on the page boundary with the same timestamp.
    sqlx::query(
        "INSERT INTO payment_intents (id,account_id,provider,provider_reference,amount,currency,state,created_at)
         SELECT $1,$2,'test',$1::text,100,'PLN','succeeded',created_at FROM coin_purchase_orders WHERE id=$1
         UNION ALL
         SELECT fixture.id,$2,'test',fixture.id::text,100,'PLN','succeeded',o.created_at+interval '1 second'
         FROM coin_purchase_orders o CROSS JOIN (SELECT uuidv7() AS id FROM generate_series(1,24)) fixture
         WHERE o.id=$1",
    )
    .bind(order)
    .bind(h.second)
    .execute(&h.pool)
    .await
    .unwrap();
    let first_page = html(app.clone().oneshot(get(path)).await.unwrap()).await;
    assert!(first_page.contains(&format!("before_order={order}")));
    assert!(first_page.contains(&format!("amp;order={order}")));
    assert!(!first_page.contains(&format!("amp;id={order}")));
    let older = format!("{path}?lang=en&queue=false&before_order={order}");
    let second_page = html(app.clone().oneshot(get(&older)).await.unwrap()).await;
    assert!(second_page.contains(&format!("amp;id={order}")));
    assert!(!second_page.contains(&format!("amp;order={order}")));

    sqlx::query("UPDATE coin_purchase_orders SET revision=revision+1 WHERE id=$1")
        .bind(order)
        .execute(&h.pool)
        .await
        .unwrap();
    let queue_html = html(app.clone().oneshot(get(&queue)).await.unwrap()).await;
    assert!(queue_html.contains(&format!("order={order}")));

    let retried = app
        .clone()
        .oneshot(post(&subject, &token, &version))
        .await
        .unwrap();
    assert_eq!(retried.status(), StatusCode::SEE_OTHER);
    assert_eq!(retried.headers()["location"], detail);
    assert_eq!(h.count("commerce_operations").await, 1);
    let still_queued = html(app.clone().oneshot(get(&queue)).await.unwrap()).await;
    assert!(still_queued.contains(&format!("order={order}")));

    // Once a real intent is bound, the checkout can only be reviewed through
    // the payment subject.
    sqlx::query(
        "UPDATE payment_intents SET provider='stripe',provider_reference='cs_fixture',
            account_id=$2,amount=499,state='pending' WHERE id=$1",
    )
    .bind(order)
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE stripe_checkouts SET session_id='cs_fixture' WHERE order_id=$1")
        .bind(order)
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE stripe_checkout_requests SET status='bound' WHERE order_id=$1")
        .bind(order)
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(
        app.clone().oneshot(get(&detail)).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.clone()
            .oneshot(post(&subject, &token, &version))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let queue_html = html(app.oneshot(get(&queue)).await.unwrap()).await;
    assert!(queue_html.contains(&format!("amp;id={order}")));

    let unprivileged = app_for(h.target, flags());
    assert_eq!(
        unprivileged.oneshot(get(&detail)).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let disabled = app_for(
        h.actor,
        Flags {
            payments: false,
            ..flags()
        },
    );
    // The generic POST-only commerce route still matches this path.
    assert_eq!(
        disabled.oneshot(get(&detail)).await.unwrap().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    h.close().await;
}

#[tokio::test]
async fn postgres_payment_intent_command_requires_review_adapter() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PORTAL_TEST_DATABASE_URL");
    let actor = context(&h.pool, h.actor).await;
    let intent = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
         VALUES ($1,$2,'test',$3,100,'PLN','chargeback')",
    )
    .bind(intent)
    .bind(h.target)
    .bind(intent.to_string())
    .execute(&h.pool)
    .await
    .unwrap();
    let configured = Commerce::new(
        h.pool.clone(),
        Authority(h.pool.clone()),
        domain_effects(
            h.pool.clone(),
            flags(),
            None,
            oteryn_store::purchase::Settings::default(),
        ),
        flags(),
    );
    assert!(matches!(
        configured
            .submit(actor, request(intent, Command::Reconcile))
            .await,
        Err(Error::Disabled)
    ));
    assert_eq!(h.count("commerce_operations").await, 0);
    assert!(matches!(
        h.service()
            .submit(actor, request(Uuid::nil(), Command::Reconcile))
            .await,
        Err(Error::Invalid)
    ));
    assert!(
        h.service()
            .submit(actor, request(intent, Command::Reconcile))
            .await
            .is_ok()
    );
    assert_eq!(h.count("commerce_operations").await, 1);
    h.close().await;
}

#[tokio::test]
async fn reconcile_loads_charged_back_intent() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let app = router(
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(h.actor, h.pool.clone()),
        Authority(h.pool.clone()),
        h.effects(),
        flags(),
    );
    let response = app
        .clone()
        .oneshot(
            HttpRequest::get("/admin/commerce")
                .header("host", "staff.test")
                .header("accept-language", "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!html.contains("action=\"/admin/commerce/reconcile\""));
    let (_, link) = html
        .split_once("href=\"/admin/commerce/reconcile?")
        .unwrap();
    let review_url = format!(
        "/admin/commerce/reconcile?{}",
        link.split_once('"').unwrap().0
    );
    assert_eq!(review_url, "/admin/commerce/reconcile?lang=en");
    let token = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let payment = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES ($1,$2,'test',$3,100,'PLN','chargeback')").bind(payment).bind(h.target).bind(payment.to_string()).execute(&h.pool).await.unwrap();
    let legacy_review = || async {
        h.service()
            .submit(
                context(&h.pool, h.actor).await,
                request(payment, Command::Reconcile),
            )
            .await
            .unwrap();
    };
    legacy_review().await;
    let op = Uuid::now_v7();
    let list = app
        .clone()
        .oneshot(
            HttpRequest::get(review_url.as_str())
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let list =
        String::from_utf8(to_bytes(list.into_body(), 200000).await.unwrap().to_vec()).unwrap();
    assert!(list.contains(&format!("href=\"?lang=en&amp;id={payment}\"")));
    let load_detail = || async {
        let response = app
            .clone()
            .oneshot(
                HttpRequest::get(format!("{review_url}&id={payment}"))
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        String::from_utf8(
            to_bytes(response.into_body(), 200000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    };
    let detail = load_detail().await;
    assert!(
        detail.contains("No reconciliation review recorded."),
        "a legacy annotation cannot attest to current evidence"
    );
    assert!(!detail.contains("Last review recorded"));
    let version = detail
        .split_once("name=\"version\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let post = |fields: String| {
        HttpRequest::post("/admin/commerce/reconcile")
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={token}&request_id={op}&reason=evidence_reviewed&{fields}"
            )))
            .unwrap()
    };
    assert_eq!(
        app.clone()
            .oneshot(post(format!("target={payment}")))
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "legacy target-only reconciliation cannot record a review"
    );
    let response = app
        .clone()
        .oneshot(post(format!("id={payment}&version={version}")))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "chargeback reconciliation"
    );
    let state: String =
        sqlx::query_scalar("SELECT result->>'state' FROM commerce_operations WHERE id=$1")
            .bind(op)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(state, "chargeback");
    let reviewed = load_detail().await;
    assert!(reviewed.contains("Last review recorded"));
    assert!(!reviewed.contains("No reconciliation review recorded."));
    legacy_review().await;
    assert!(load_detail().await.contains("Last review recorded"));

    sqlx::query(
        "UPDATE payment_intents SET updated_at=updated_at + interval '1 second' WHERE id=$1",
    )
    .bind(payment)
    .execute(&h.pool)
    .await
    .unwrap();
    let stale = load_detail().await;
    assert!(stale.contains("No reconciliation review recorded."));
    assert!(!stale.contains("Last review recorded"));
    assert_eq!(
        app.clone()
            .oneshot(post(format!("id={payment}&version={version}")))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT,
        "a stale evidence version cannot record or replay a review"
    );
    h.close().await;
}

fn reconciliation_review_app(h: &Harness) -> axum::Router {
    crate::web::guarded(
        panels::payments::routes(h.pool.clone()),
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(h.actor, h.pool.clone()),
        Authority(h.pool.clone()),
        rbac::Permission::ReconcilePayments,
    )
}

async fn payment_review_detail(app: &axum::Router, payment: Uuid) -> (String, String) {
    let response = app
        .clone()
        .oneshot(
            HttpRequest::get(format!("/admin/payment-review?lang=en&id={payment}"))
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 200_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    (html, cookie)
}

#[tokio::test]
async fn postgres_payment_review_shows_spent_browser_topup_debt() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    // Persist two reversed top-ups for the same payer. The reviewed one had been partly spent.
    let payment: Uuid = sqlx::query_scalar(
        "WITH wallet AS (
             INSERT INTO wallet_accounts(account_id) VALUES($1) RETURNING account_id
         ), intents AS (
             INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             SELECT uuidv7(),account_id,'test',ref,100,'PLN','chargeback'
             FROM wallet CROSS JOIN (VALUES ('reviewed'),('other')) AS refs(ref)
             RETURNING id,account_id,provider_reference
         ), topups AS (
             INSERT INTO wallet_operations(id,kind,account_id,amount)
             SELECT id,'top_up',account_id,100 FROM intents RETURNING id,account_id
         ), receipts AS (
             INSERT INTO invoices(id,intent_id,account_id,amount,currency)
             SELECT uuidv7(),id,account_id,100,'PLN' FROM topups RETURNING id,intent_id,account_id
         ), events AS (
             INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state)
             SELECT uuidv7(),'test',provider_reference,id,'chargeback' FROM intents
             RETURNING id,intent_id,provider_event_id
         ), reversals AS (
             INSERT INTO browser_topup_reversals(id,intent_id,receipt_id,payer,coins,debited)
             SELECT e.id,e.intent_id,r.id,r.account_id,100,
                    CASE WHEN e.provider_event_id='reviewed' THEN 60 ELSE 30 END FROM events e
             JOIN receipts r ON r.intent_id=e.intent_id
         ) SELECT id FROM intents WHERE provider_reference='reviewed'",
    )
    .bind(h.target)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    let (html, _) = payment_review_detail(&reconciliation_review_app(&h), payment).await;
    assert!(
        html.contains("<dd>40 COINS</dd>"),
        "missing reviewed top-up debt"
    );
    h.close().await;
}

async fn repay_review_debt(h: &Harness, coins: i64) {
    let mut tx = h.pool.begin().await.unwrap();
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(h.target)
        .execute(&mut *tx)
        .await
        .unwrap();
    let credit = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'reward',$2,$3)",
    )
    .bind(credit)
    .bind(h.target)
    .bind(coins)
    .execute(&mut *tx)
    .await
    .unwrap();
    wallet::credit_in(&mut tx, credit, h.target, coins)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn seed_native_payment_review(h: &Harness, first_coins: i64) -> (Uuid, Uuid) {
    sqlx::query_as(
        "WITH wallet AS (
             INSERT INTO wallet_accounts(account_id) VALUES($1)
         ), intent AS (
             INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             VALUES(uuidv7(),$1,'stripe','pi_review',100,'PLN','succeeded') RETURNING id
         ), receipt AS (
             INSERT INTO invoices(id,intent_id,account_id,amount,currency)
             SELECT uuidv7(),id,$1,100,'PLN' FROM intent RETURNING id,intent_id
         ), quote AS (
             INSERT INTO coin_purchase_quotes
                 (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
             VALUES(uuidv7(),$1,uuidv7(),100,100,'PLN',2,'testing',now()) RETURNING id,package_id
         ), purchase AS (
             INSERT INTO coin_purchase_orders
                 (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,
                  environment,payment_intent_id,state,code,receipt_id,review_required)
             SELECT uuidv7(),$1,uuidv7(),q.id,q.package_id,100,100,'PLN',2,'testing',r.intent_id,
                    'paid','COIN_ORDER_REVERSAL_REVIEW',r.id,true FROM quote q CROSS JOIN receipt r
             RETURNING id,payment_intent_id
         ), first AS (
             INSERT INTO coin_purchase_reversals
                 (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome,partial,created_at)
             SELECT uuidv7(),id,$1,'refund','stripe','evt_first',$2,0,'held',true,now()-interval '1 day'
             FROM purchase RETURNING id,order_id
         ), hold AS (
             INSERT INTO coin_purchase_holds(account_id,order_id,reason)
             SELECT $1,id,'reversal_insufficient_balance' FROM purchase
         ), event AS (
             INSERT INTO stripe_events(event_id,body_sha256,outcome)
             VALUES('evt_first',sha256('first'::bytea),'applied') RETURNING event_id
         ), journal AS (
             INSERT INTO coin_capture_reversals
                 (id,order_id,event_id,payer,phase,minor_units,coins,allocated,debited,dispute_debit_proven)
             SELECT id,order_id,event_id,$1,'refund',$2,$2,0,0,false FROM first CROSS JOIN event
         ) SELECT payment_intent_id,id FROM purchase",
    )
    .bind(h.target)
    .bind(first_coins)
    .fetch_one(&h.pool)
    .await
    .unwrap()
}

async fn add_review_capture_reversal(h: &Harness, order: Uuid, minor_units: i64, coins: i64) {
    sqlx::query(
        "WITH event AS (
             INSERT INTO stripe_events(event_id,body_sha256,outcome)
             VALUES('evt_extra',sha256('extra'::bytea),'applied') RETURNING event_id
         ) INSERT INTO coin_capture_reversals
             (id,order_id,event_id,payer,phase,minor_units,coins,allocated,debited,dispute_debit_proven)
         SELECT uuidv7(),$1,event_id,$2,'refund',$3,$4,0,0,false FROM event",
    )
    .bind(order)
    .bind(h.target)
    .bind(minor_units)
    .bind(coins)
    .execute(&h.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn postgres_payment_review_preserves_legacy_digest_until_evidence_changes() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let (payment, order) = seed_native_payment_review(&h, 25).await;
    // Hash the fixture as the release before multi-reversal debt did, with its
    // nullable scalar debt slot and the native order evidence tail.
    let legacy_version = || {
        sqlx::query_scalar::<_, String>(
            "SELECT encode(sha256(convert_to(jsonb_build_array(
                p.id,p.account_id,p.provider,p.currency,p.amount,p.state,
                extract(epoch FROM p.updated_at),o.id,o.revision,o.exponent,o.review_required,o.code,
                r.id,r.kind,r.outcome,d.owed,h.hold_id,h.order_id,NULL,
                false,false,false,false,NULL,NULL,NULL,NULL,NULL,
                NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,
                NULL,NULL,NULL,NULL
             )::text,'UTF8')),'hex')
             FROM payment_intents p
             JOIN coin_purchase_orders o ON o.payment_intent_id=p.id
             JOIN coin_purchase_reversals r ON r.order_id=o.id
             JOIN coin_purchase_holds h ON h.account_id=p.account_id
             LEFT JOIN coin_outstanding_debts d ON d.reversal_id=r.id
             WHERE p.id=$1",
        )
        .bind(payment)
        .fetch_one(&h.pool)
    };
    let version = legacy_version().await.unwrap();
    let recorded_request = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,requires_approval,result)
         VALUES($1,$2,$3,'{\"kind\":\"reconcile\"}',encode(sha256('evidence_reviewed'::bytea),'hex'),false,
                jsonb_build_object('resolution_code','reviewed_no_payment_state_change',
                                   'state','succeeded','intent',$3::uuid,'review_version',$4::text))",
    )
    .bind(recorded_request)
    .bind(h.actor)
    .bind(payment)
    .bind(&version)
    .execute(&h.pool)
    .await
    .unwrap();

    let panel = reconciliation_review_app(&h);
    let legacy = payment_review_app(&h);
    let get = async |app: &axum::Router, url: String| {
        app.clone()
            .oneshot(
                HttpRequest::get(url)
                    .header("host", "staff.test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    };
    let html = async |response: axum::response::Response| {
        assert_eq!(response.status(), StatusCode::OK);
        String::from_utf8(
            to_bytes(response.into_body(), 200_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    };
    let post = async |app: &axum::Router,
                      path: &str,
                      request_id: Uuid,
                      version: &str,
                      csrf: &str,
                      cookie: &str| {
        app.clone()
            .oneshot(
                HttpRequest::post(path)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={csrf}&id={payment}&request_id={request_id}&version={version}&reason=evidence_reviewed")))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    };
    let queues = [
        (
            &panel,
            "/admin/payment-review",
            "en",
            "Last review recorded",
            "Flagged for review.",
        ),
        (
            &legacy,
            "/admin/commerce/reconcile",
            "pl",
            "Ostatnia zapisana weryfikacja",
            "Oznaczono do weryfikacji.",
        ),
    ];
    let field = |html: &str, name| {
        html.split_once(&format!("name=\"{name}\" value=\""))
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .to_owned()
    };
    for (app, path, lang, recorded, flagged) in queues {
        let queue = html(get(app, format!("{path}?lang={lang}&queue=true")).await).await;
        let list = html(get(app, format!("{path}?lang={lang}")).await).await;
        assert!(list.contains(&format!("?lang={lang}&amp;id={payment}")));
        let response = get(app, format!("{path}?lang={lang}&id={payment}")).await;
        let cookie = response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let detail = html(response).await;
        let csrf = field(&detail, "_csrf");
        let retry = post(
            app,
            &format!("{path}?lang={lang}"),
            recorded_request,
            &version,
            &csrf,
            &cookie,
        )
        .await;
        assert_eq!(
            (queue.contains(&payment.to_string()), retry),
            (false, StatusCode::SEE_OTHER),
            "unchanged legacy review must stay out of the queue and acknowledge its retry",
        );
        assert!(detail.contains(&format!("<html lang=\"{lang}\">")));
        assert!(detail.contains("<dd>25 COINS</dd>"));
        assert!(detail.contains(recorded));
        assert!(!detail.contains(flagged));
    }
    assert_eq!(h.count("commerce_operations").await, 1);

    let (detail, cookie) = payment_review_detail(&panel, payment).await;
    let csrf = field(&detail, "_csrf");
    let path = "/admin/payment-review?lang=en";
    assert_eq!(
        post(&panel, path, recorded_request, "invalid", &csrf, &cookie).await,
        StatusCode::UNPROCESSABLE_ENTITY,
    );
    assert_eq!(
        post(&panel, path, recorded_request, &version, "invalid", &cookie).await,
        StatusCode::FORBIDDEN,
    );
    repay_review_debt(&h, 25).await;
    assert_eq!(
        post(&panel, path, recorded_request, &version, &csrf, &cookie).await,
        StatusCode::CONFLICT,
    );
    let (detail, cookie) = payment_review_detail(&panel, payment).await;
    assert!(detail.contains("Flagged for review."));
    assert!(detail.contains("<dd>0 COINS</dd>"));
    let zero_version = field(&detail, "version");
    let csrf = field(&detail, "_csrf");
    let zero_review = Uuid::now_v7();
    assert_eq!(
        post(&panel, path, zero_review, &zero_version, &csrf, &cookie).await,
        StatusCode::SEE_OTHER,
    );
    // A repaid single reversal still hashes its ledger evidence in the legacy shape.
    let recorded: String = sqlx::query_scalar(
        "SELECT COALESCE(result->>'evidence_version',result->>'review_version')
         FROM commerce_operations WHERE id=$1",
    )
    .bind(zero_review)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(recorded, legacy_version().await.unwrap());
    for (app, path, lang, _, _) in queues {
        let queue = html(get(app, format!("{path}?lang={lang}&queue=true")).await).await;
        assert!(!queue.contains(&payment.to_string()));
    }
    add_review_capture_reversal(&h, order, 1, 0).await;

    for (app, path, lang, _, _) in queues {
        let queue = html(get(app, format!("{path}?lang={lang}&queue=true")).await).await;
        assert!(queue.contains(&payment.to_string()));
    }
    // A retry of the recorded request acknowledges it without a new review.
    assert_eq!(
        post(&panel, path, zero_review, &zero_version, &csrf, &cookie).await,
        StatusCode::SEE_OTHER,
    );
    let (detail, _) = payment_review_detail(&panel, payment).await;
    assert!(detail.contains("<dd>0 COINS</dd>"));
    assert!(detail.contains("Flagged for review."));
    assert_ne!(field(&detail, "version"), zero_version);
    let (reviews, audits): (i64, i64) = sqlx::query_as(
        "SELECT
             (SELECT count(*) FROM commerce_operations WHERE target_id=$1),
             (SELECT count(*) FROM audit_log WHERE action='commerce.payment.reviewed')",
    )
    .bind(payment)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!((reviews, audits), (2, 1));
    h.close().await;
}

// Hash the fixture as earlier releases did: the scalar debt slot of the
// single-reversal build or the aggregate slot of the multi-reversal build.
async fn historical_review_version(pool: &PgPool, payment: Uuid, aggregate: bool) -> String {
    sqlx::query_scalar(
        "SELECT encode(sha256(convert_to(jsonb_build_array(
            p.id,p.account_id,p.provider,p.currency,p.amount,p.state,
            extract(epoch FROM p.updated_at),o.id,o.revision,o.exponent,o.review_required,o.code,
            r.id,r.kind,r.outcome,
            CASE WHEN $2 THEN jsonb_build_array(COALESCE(d.owed,0),
                jsonb_build_array(jsonb_build_array(r.id,COALESCE(d.owed,0))))
                ELSE to_jsonb(d.owed) END,
            h.hold_id,h.order_id,NULL,
            false,false,false,false,NULL,NULL,NULL,NULL,NULL,
            NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,
            NULL,NULL,NULL,NULL
         )::text,'UTF8')),'hex')
         FROM payment_intents p
         JOIN coin_purchase_orders o ON o.payment_intent_id=p.id
         JOIN coin_purchase_reversals r ON r.order_id=o.id
         JOIN coin_purchase_holds h ON h.account_id=p.account_id
         LEFT JOIN coin_outstanding_debts d ON d.reversal_id=r.id
         WHERE p.id=$1",
    )
    .bind(payment)
    .bind(aggregate)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn postgres_payment_review_accepts_both_single_reversal_digests() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    for aggregate in [false, true] {
        let h = Harness::new().await.expect("PostgreSQL required");
        let (payment, _) = seed_native_payment_review(&h, 25).await;
        let panel = reconciliation_review_app(&h);
        let legacy = payment_review_app(&h);
        let version = historical_review_version(&h.pool, payment, aggregate).await;
        // A restored review row written by an earlier build has only its digest.
        let recorded_request = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,requires_approval,result)
             VALUES($1,$2,$3,'{\"kind\":\"reconcile\"}',encode(sha256('evidence_reviewed'::bytea),'hex'),false,
                    jsonb_build_object('resolution_code','reviewed_no_payment_state_change',
                                       'state','succeeded','intent',$3::uuid,'review_version',$4::text))",
        )
        .bind(recorded_request)
        .bind(h.actor)
        .bind(payment)
        .bind(&version)
        .execute(&h.pool)
        .await
        .unwrap();

        let queue = payment_review_html(payment_review_get(&legacy, "queue=true").await).await;
        assert!(
            !queue.contains(&payment.to_string()),
            "an unchanged review from an earlier build reopened (aggregate={aggregate})"
        );
        let (detail, cookie) = payment_review_detail(&panel, payment).await;
        assert!(detail.contains("<dd>25 COINS</dd>"));
        assert!(detail.contains("Last review recorded"));
        assert!(!detail.contains("Flagged for review."));
        let field = |name: &str| {
            detail
                .split_once(&format!("name=\"{name}\" value=\""))
                .unwrap()
                .1
                .split('"')
                .next()
                .unwrap()
                .to_owned()
        };
        let csrf = field("_csrf");
        let form = field("version");
        let path = "/admin/payment-review?lang=en";
        let body = |request: Uuid, version: &str| {
            format!(
                "_csrf={csrf}&id={payment}&request_id={request}&version={version}&reason=evidence_reviewed"
            )
        };
        assert_eq!(
            commerce_post(&panel, path, &cookie, body(recorded_request, &version)).await,
            StatusCode::SEE_OTHER,
            "a retry of the recorded review is acknowledged (aggregate={aggregate})"
        );
        assert_eq!(h.count("commerce_operations").await, 1);

        let review = Uuid::now_v7();
        assert_eq!(
            commerce_post(&panel, path, &cookie, body(review, &form)).await,
            StatusCode::SEE_OTHER
        );
        let evidence: String = sqlx::query_scalar(
            "SELECT COALESCE(result->>'evidence_version',result->>'review_version')
             FROM commerce_operations WHERE id=$1",
        )
        .bind(review)
        .fetch_one(&h.pool)
        .await
        .unwrap();
        assert_eq!(
            evidence,
            historical_review_version(&h.pool, payment, false).await,
            "new reviews keep the single-reversal digest readable by the earlier build"
        );

        repay_review_debt(&h, 25).await;
        let queue = payment_review_html(payment_review_get(&legacy, "queue=true").await).await;
        assert!(queue.contains(&payment.to_string()));
        assert_eq!(
            commerce_post(&panel, path, &cookie, body(Uuid::now_v7(), &form)).await,
            StatusCode::CONFLICT
        );
        let audits: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE action='commerce.payment.reviewed'",
        )
        .fetch_one(&h.pool)
        .await
        .unwrap();
        assert_eq!((h.count("commerce_operations").await, audits), (2, 1));
        h.close().await;
    }
}

#[tokio::test]
async fn postgres_payment_review_sums_capture_debt_and_conflicts_after_repayment() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let payment: Uuid = sqlx::query_scalar(
        "WITH wallet AS (
             INSERT INTO wallet_accounts(account_id) VALUES($1)
         ), intent AS (
             INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             VALUES(uuidv7(),$1,'stripe','pi_review',100,'PLN','succeeded') RETURNING id
         ), receipt AS (
             INSERT INTO invoices(id,intent_id,account_id,amount,currency)
             SELECT uuidv7(),id,$1,100,'PLN' FROM intent RETURNING id,intent_id
         ), quote AS (
             INSERT INTO coin_purchase_quotes
                 (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
             VALUES(uuidv7(),$1,uuidv7(),100,100,'PLN',2,'testing',now()) RETURNING id,package_id
         ), purchase AS (
             INSERT INTO coin_purchase_orders
                 (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,
                  environment,payment_intent_id,state,code,receipt_id,review_required)
             SELECT uuidv7(),$1,uuidv7(),q.id,q.package_id,100,100,'PLN',2,'testing',r.intent_id,
                    'paid','COIN_ORDER_REVERSAL_REVIEW',r.id,true FROM quote q CROSS JOIN receipt r RETURNING id
         ), first AS (
             INSERT INTO coin_purchase_reversals
                 (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome,partial,created_at)
             SELECT uuidv7(),id,$1,'refund','stripe','evt_first',20,0,'held',true,now()-interval '1 day'
             FROM purchase RETURNING id,order_id
         ), hold AS (
             INSERT INTO coin_purchase_holds(account_id,order_id,reason)
             SELECT $1,id,'reversal_insufficient_balance' FROM purchase
         ), events AS (
             INSERT INTO stripe_events(event_id,body_sha256,outcome)
             VALUES ('evt_first',sha256('first'::bytea),'applied'),('evt_later',sha256('later'::bytea),'applied')
             RETURNING event_id
         ), journal AS (
             INSERT INTO coin_capture_reversals
                 (id,order_id,event_id,payer,phase,minor_units,coins,allocated,debited,dispute_debit_proven)
             SELECT CASE WHEN event_id='evt_first' THEN first.id ELSE uuidv7() END,order_id,event_id,$1,
                    'refund',CASE WHEN event_id='evt_first' THEN 20 ELSE 50 END,
                    CASE WHEN event_id='evt_first' THEN 20 ELSE 30 END,0,0,false FROM first CROSS JOIN events
         ) SELECT id FROM intent",
    )
    .bind(h.target)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    let app = reconciliation_review_app(&h);
    let (before, _) = payment_review_detail(&app, payment).await;

    repay_review_debt(&h, 20).await;
    let (html, cookie) = payment_review_detail(&app, payment).await;
    let field = |html: &str, name| {
        html.split_once(&format!("name=\"{name}\" value=\""))
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .to_owned()
    };
    let post = |request_id: &str, version: &str, csrf: &str, cookie: &str| {
        app.clone().oneshot(
            HttpRequest::post("/admin/payment-review")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&id={payment}&request_id={request_id}&version={version}&reason=evidence_reviewed")))
                .unwrap(),
        )
    };
    let csrf = field(&html, "_csrf");
    let request_id = field(&html, "request_id");
    assert_eq!(
        post(&request_id, "invalid", &csrf, &cookie)
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Only the increment's balance changes. The intent, order, first reversal and hold stay the same.
    repay_review_debt(&h, 5).await;
    let stale = post(&request_id, &field(&html, "version"), &csrf, &cookie)
        .await
        .unwrap()
        .status();
    assert_eq!(
        (
            before.contains("<dd>50 COINS</dd>"),
            html.contains("<dd>30 COINS</dd>"),
            stale
        ),
        (true, true, StatusCode::CONFLICT),
        "combined debt, debt after first repayment, and stale submission status"
    );
    assert_eq!(h.count("commerce_operations").await, 0);

    let (html, cookie) = payment_review_detail(&app, payment).await;
    assert!(html.contains("<dd>25 COINS</dd>"));
    let response = post(
        &field(&html, "request_id"),
        &field(&html, "version"),
        &field(&html, "_csrf"),
        &cookie,
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(h.count("commerce_operations").await, 1);
    h.close().await;
}

#[tokio::test]
async fn postgres_premium_status_lookup_requires_premium_permission() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let app = router(
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(h.actor, h.pool.clone()),
        Authority(h.pool.clone()),
        h.effects(),
        flags(),
    );
    let lookup = |account: String| {
        app.clone().oneshot(
            HttpRequest::get(format!("/admin/commerce?premium_account={account}"))
                .header("host", "staff.test")
                .header("accept-language", "en")
                .body(Body::empty())
                .unwrap(),
        )
    };
    let response = lookup(h.target.to_string()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let bytes = to_bytes(response.into_body(), 200_000).await.unwrap();
    let html = std::str::from_utf8(&bytes).unwrap();
    assert!(html.contains("Platform Premium status"));
    assert!(html.contains("No premium"));
    assert!(html.contains("Temporarily unavailable"));
    let entitlement = h
        .effects()
        .premium
        .mutate(
            &premium::Operator {
                actor: h.actor,
                confirmed_mfa: true,
                permission: "products.premium.manage".to_owned(),
            },
            &premium::Mutation {
                account: h.target,
                request: Uuid::now_v7(),
                change: premium::Change::Grant(7),
                reason: "Qualification for the Premium status view".to_owned(),
            },
        )
        .await
        .unwrap();
    let response = lookup(h.target.to_string()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 200_000).await.unwrap();
    let html = std::str::from_utf8(&bytes).unwrap();
    let expiry = time::OffsetDateTime::from_unix_timestamp(entitlement.until)
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    assert!(html.contains(&format!("datetime=\"{expiry}\"")));
    assert!(html.contains("Entitlement revision</dt><dd>1</dd>"));
    assert_eq!(
        lookup("invalid".into()).await.unwrap().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        lookup(Uuid::now_v7().to_string()).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );

    sqlx::query("DELETE FROM role_permissions WHERE permission='products.premium.manage' AND role_id IN (SELECT role_id FROM account_roles WHERE account_id=$1)")
        .bind(h.actor).execute(&h.pool).await.unwrap();
    assert_eq!(
        lookup(h.target.to_string()).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(h.count("premium_ledger").await, 1);
    h.close().await;
}

#[tokio::test]
async fn payment_qualification_requires_reconciliation_permission_and_valid_ids() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let id = Uuid::now_v7();
    let event = format!("refund-{id}");
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES($1,$2,'test',$3,499,'PLN','refunded')")
        .bind(id).bind(h.target).bind(id.to_string()).execute(&h.pool).await.unwrap();
    sqlx::query("INSERT INTO payment_provider_webhook_events(event_id,body_sha256,event_type,outcome) VALUES($1,$2,'refund','unknown_order')")
        .bind(&event).bind(vec![0_u8; 32]).execute(&h.pool).await.unwrap();

    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(h.second)
        .execute(&h.pool)
        .await
        .unwrap();
    let role = Uuid::now_v7();
    sqlx::query("INSERT INTO roles(id,key) VALUES($1,'commerce_reader_test')")
        .bind(role)
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.access'),($1,'marketplace.manage')")
        .bind(role).execute(&h.pool).await.unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(h.second)
        .bind(role)
        .execute(&h.pool)
        .await
        .unwrap();

    for (actor, payments, query, expected) in [
        (
            h.actor,
            true,
            format!("intent={id}&event={event}"),
            StatusCode::OK,
        ),
        (
            h.actor,
            true,
            "intent=bad".to_string(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            h.actor,
            true,
            "event=bad%20id".to_string(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            h.second,
            true,
            format!("intent={id}"),
            StatusCode::FORBIDDEN,
        ),
        (h.second, true, String::new(), StatusCode::OK),
        (
            h.actor,
            false,
            format!("intent={id}&event={event}"),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let app = router(
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            h.effects(),
            Flags {
                payments,
                ..flags()
            },
        );
        let response = app
            .oneshot(
                HttpRequest::get(format!("/admin/commerce?{query}"))
                    .header("host", "staff.test")
                    .header("accept-language", "en")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        let html = String::from_utf8(
            to_bytes(response.into_body(), 200_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert_eq!(
            html.contains("href=\"/admin/commerce/reconcile?lang=en\""),
            actor == h.actor && payments && expected == StatusCode::OK
        );
        if actor == h.actor && expected == StatusCode::OK {
            assert!(html.contains("<dd>Refunded</dd>"));
            assert!(html.contains("<dd>4.99 PLN</dd>"));
            assert!(html.contains("<dd>Unknown order</dd>"));
        } else {
            assert!(!html.contains("4.99 PLN"));
            assert!(!html.contains("name=\"event\""));
        }
    }
    h.close().await;
}

#[tokio::test]
async fn payment_qualification_loads_browser_reversals_and_merchant_scoped_stripe_events() {
    const CHILD: &str = "OTERYN_TEST_QUALIFICATION_STRIPE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let dir = std::env::temp_dir().join(format!("stripe-qualification-{}", Uuid::now_v7()));
        std::fs::create_dir(&dir).unwrap();
        let key = dir.join("key");
        let webhook = dir.join("webhook");
        std::fs::write(&key, "sk_live_qualification_fixture").unwrap();
        std::fs::write(&webhook, "whsec_qualification_fixture").unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "commerce::tests::payment_qualification_loads_browser_reversals_and_merchant_scoped_stripe_events", "--nocapture"])
            .env(CHILD, "1")
            .env("OTERYN_ENV", "production")
            .env("OTERYN_STRIPE_ENABLED", "true")
            .env("OTERYN_STRIPE_MERCHANT_ACCOUNT", "acct_qualification")
            .env("OTERYN_STRIPE_SECRET_KEY_FILE", key)
            .env("OTERYN_STRIPE_WEBHOOK_SECRET_FILE", webhook)
            .env("OTERYN_PUBLIC_ORIGIN", "https://staff.test")
            .env("PORTAL_COIN_PACKAGES", r#"[{"id":"01934f10-7c02-7001-805b-3b1122334402","title":"100 coins","coins":100,"price":{"minor_units":499,"currency":"PLN","exponent":2},"valid_for_seconds":120}]"#)
            .status();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(result.unwrap().success());
        return;
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let browser = Uuid::now_v7();
    let stripe = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES($1,$3,'test',$1::uuid::text,499,'PLN','refunded'),
                       ($2,$3,'stripe','cs_qualification',499,'PLN','succeeded')")
        .bind(browser).bind(stripe).bind(h.target).execute(&h.pool).await.unwrap();
    sqlx::query(
        "WITH wallet AS (
            INSERT INTO wallet_accounts(account_id) VALUES($2)
         ), credit AS (
            INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'top_up',$2,100)
         ), event AS (
            INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state)
            VALUES(uuidv7(),'test','test_browser_refund',$1,'refunded') RETURNING id
         ), receipt AS (
            INSERT INTO invoices(id,intent_id,account_id,amount,currency)
            VALUES(uuidv7(),$1,$2,499,'PLN') RETURNING id
         )
         INSERT INTO browser_topup_reversals(id,intent_id,receipt_id,payer,coins,debited)
         SELECT event.id,$1,receipt.id,$2,100,85 FROM event,receipt",
    )
    .bind(browser)
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();

    sqlx::query(
        "WITH quote AS (
            INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
            VALUES(uuidv7(),$2,uuidv7(),100,499,'PLN',2,'stripe:production',now()) RETURNING id,package_id
         ), purchase AS (
            INSERT INTO coin_purchase_orders
                (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,
                 environment,payment_intent_id,state,code)
            SELECT uuidv7(),$2,uuidv7(),id,package_id,100,499,'PLN',2,'stripe:production',$1,
                   'processing','COIN_ORDER_PROCESSING' FROM quote RETURNING id
         ), checkout AS (
            INSERT INTO stripe_checkouts(order_id,session_id,payment_intent)
            SELECT id,'cs_qualification','pi_qualification' FROM purchase RETURNING order_id
         )
         INSERT INTO stripe_checkout_requests(order_id,environment,merchant,request_key,minor_units,currency,request_body,status)
         SELECT order_id,'stripe:production','acct_qualification',uuidv7(),499,'PLN','{}','bound' FROM checkout",
    ).bind(stripe).bind(h.target).execute(&h.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO stripe_verified_events(environment,merchant,event_id,kind,body_sha256,effect,outcome)
         VALUES ('stripe:production','acct_qualification','evt_refund','charge.refunded',$1,$2,'applied'),
                ('stripe:production','acct_qualification','evt_dispute','charge.dispute.closed',$1,$2,'review'),
                ('stripe:production','acct_foreign','evt_refund','charge.refunded',$1,$2,'rejected'),
                ('stripe:testing','acct_qualification','evt_wrong_mode','charge.refunded',$1,$2,'applied')",
    ).bind(vec![0_u8; 32]).bind(json!({"payment_intent":"pi_qualification"}))
        .execute(&h.pool).await.unwrap();

    let app = commerce_app(&h, h.actor, h.effects(), flags());
    let lookup = format!("/admin/commerce?intent={browser}&event=evt_refund");
    let html = commerce_get(&app, &lookup, StatusCode::OK).await;
    assert!(html.contains("<dt>Coin reversal</dt><dd>Held for review</dd>"));
    assert!(html.contains("<dt>Coins debited</dt><dd>85</dd>"));
    assert!(html.contains("<dt>Live provider</dt><dd>Configured for Stripe</dd>"));
    assert!(html.contains("<dt>Provider</dt><dd>Stripe</dd>"));
    assert!(html.contains("<dt>Recorded outcome</dt><dd>Applied</dd>"));
    assert!(html.contains(&format!("<dt>Payment intent ID</dt><dd>{stripe}</dd>")));
    assert!(!html.contains("<dt>Recorded outcome</dt><dd>Refused</dd>"));

    let html = commerce_get(&app, "/admin/commerce?event=evt_dispute", StatusCode::OK).await;
    assert!(html.contains("<dt>Event type</dt><dd>Dispute</dd>"));
    assert!(html.contains("<dt>Recorded outcome</dt><dd>Needs review</dd>"));
    let html = commerce_get(&app, "/admin/commerce?event=evt_wrong_mode", StatusCode::OK).await;
    assert!(html.contains("No verified event with this ID."));
    h.close().await;
}

#[tokio::test]
async fn postgres_coin_operation_lookup_permissions_and_input() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(h) = Harness::new().await else {
        return;
    };
    let ledger = wallet::Ledger::new(
        h.pool.clone(),
        wallet::WalletFlags { enabled: true },
        wallet::wire::DatabasePolicy,
        wallet::wire::DatabasePolicy,
        Authority(h.pool.clone()),
    );
    h.effects()
        .wallet
        .adjust(
            Uuid::now_v7(),
            h.target,
            20,
            h.actor,
            "Qualification funding",
        )
        .await
        .unwrap();
    let operation = Uuid::now_v7();
    for replay in [false, true] {
        assert_eq!(
            ledger
                .transfer(operation, h.target, h.second, 7)
                .await
                .unwrap()
                .replayed,
            replay
        );
    }
    let reservation = Uuid::now_v7();
    let trade = Uuid::now_v7();
    ledger
        .reserve_offer(reservation, h.target, 10, 4)
        .await
        .unwrap();
    for replay in [false, true] {
        assert_eq!(
            ledger
                .settle(trade, reservation, h.second, 6)
                .await
                .unwrap()
                .replayed,
            replay
        );
    }
    sqlx::query(
        "INSERT INTO account_roles(account_id, role_id)
         SELECT $1, id FROM roles WHERE key = 'moderator'",
    )
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();
    for (actor, query, status, expected) in [
        (
            h.actor,
            format!("source=wallet&id={operation}"),
            StatusCode::OK,
            "Coin transfer",
        ),
        (
            h.actor,
            format!("source=wallet&id={trade}"),
            StatusCode::OK,
            "Coin market settlement",
        ),
        (
            h.actor,
            format!("source=wallet&id={reservation}"),
            StatusCode::OK,
            "Coin market reservation",
        ),
        (
            h.actor,
            format!("source=wallet&id={}", Uuid::now_v7()),
            StatusCode::OK,
            "No committed Platform record",
        ),
        (
            h.actor,
            format!("source=store&id={operation}"),
            StatusCode::OK,
            "No committed Platform record",
        ),
        (
            h.actor,
            "source=wallet&id=invalid".into(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid input",
        ),
        (
            h.target,
            format!("source=wallet&id={operation}"),
            StatusCode::FORBIDDEN,
            "",
        ),
    ] {
        let response = router(
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            h.effects(),
            flags(),
        )
        .oneshot(
            HttpRequest::get(format!("/admin/commerce/operation-status?{query}"))
                .header("host", "staff.test")
                .header("accept-language", "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), status);
        let html = String::from_utf8(
            to_bytes(response.into_body(), 200_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        if status == StatusCode::FORBIDDEN {
            assert!(!html.contains(&operation.to_string()));
        } else {
            assert!(html.contains(expected));
        }
        if query.ends_with(&trade.to_string()) {
            assert!(html.contains("Game gold settlement"));
            assert!(html.contains("Commerce is temporarily unavailable."));
            assert!(html.contains("<dd>4</dd>"));
        }
    }
    h.close().await;
}

#[tokio::test]
async fn wallet_actions_require_permission_and_csrf_and_write_audit()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new().await.ok_or("PostgreSQL required")?;
    let wallet = wallet::Ledger::new(
        h.pool.clone(),
        wallet::WalletFlags { enabled: true },
        wallet::wire::DatabasePolicy,
        wallet::wire::DatabasePolicy,
        Authority(h.pool.clone()),
    );
    let recipient = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
        VALUES ($1,'recipient@example.test','fixture','active',now(),'en')",
    )
    .bind(recipient)
    .execute(&h.pool)
    .await?;
    wallet
        .adjust(Uuid::now_v7(), h.target, 100, h.actor, "Fixture funds")
        .await?;
    let transfer = Uuid::now_v7();
    wallet.transfer(transfer, h.target, recipient, 25).await?;
    let self_transfer = Uuid::now_v7();
    wallet
        .adjust(Uuid::now_v7(), h.actor, 10, h.actor, "Fixture funds")
        .await?;
    wallet.transfer(self_transfer, h.actor, h.second, 5).await?;
    let recovered_at: time::OffsetDateTime = sqlx::query_scalar(
        "INSERT INTO account_recovery_key_events(account_id,kind) VALUES ($1,'used') RETURNING created_at",
    )
    .bind(h.target)
    .fetch_one(&h.pool)
    .await?;

    sqlx::query(
        "INSERT INTO audit_log (actor,action,target,before,after,request_id)
         VALUES ($1,'wallet.outgoing_lifted',$2,'null',
                 jsonb_build_object('reason','Earlier wallet review'),$3)",
    )
    .bind(h.actor)
    .bind(h.target.to_string())
    .bind(Uuid::now_v7())
    .execute(&h.pool)
    .await?;

    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(h.second)
        .execute(&h.pool)
        .await?;
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES ('commerce_view_fixture') RETURNING id")
            .fetch_one(&h.pool)
            .await?;
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission)
        VALUES ($1,'admin.access'),($1,'products.premium.manage')",
    )
    .bind(role)
    .execute(&h.pool)
    .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(h.second)
        .bind(role)
        .execute(&h.pool)
        .await?;

    let app_for = |actor| {
        crate::web::guarded(
            http::configured_routes(
                h.pool.clone(),
                flags(),
                None,
                oteryn_store::purchase::Settings::default(),
            ),
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            rbac::Permission::Access,
        )
    };
    let app = app_for(h.actor);
    let limited = app_for(h.second);
    let (cookie, _) = login(app.clone()).await;
    let (limited_cookie, limited_csrf) = login(limited.clone()).await;
    let url = format!("/admin/commerce/wallet?account={}", h.target);
    let get_wallet = async |router: &axum::Router, session_cookie: &str, url: &str| {
        router
            .clone()
            .oneshot(
                HttpRequest::get(url)
                    .header("host", "staff.test")
                    .header("accept-language", "en")
                    .header("cookie", session_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    };
    let response = get_wallet(&app, &cookie, &url).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 200000).await?.to_vec())?;
    assert!(html.contains("Account wallet"));
    assert!(html.contains(&h.target.to_string()));
    assert!(html.contains("<dd>75</dd>"));
    assert!(html.contains("Recovery hold"));
    assert!(html.contains("Outgoing freeze and recovery hold lifted together (legacy)"));
    assert!(html.contains("Earlier wallet review"));
    assert!(html.contains("<dd>Active</dd>"));
    let deadline = (recovered_at + time::Duration::hours(24))
        .format(&time::format_description::well_known::Rfc3339)?;
    assert!(html.contains(&format!("<time datetime=\"{deadline}\">")));
    let self_url = format!("/admin/commerce/wallet?account={}", h.actor);
    let self_page = get_wallet(&app, &cookie, &self_url).await;
    assert_eq!(self_page.status(), StatusCode::OK);
    let self_html = String::from_utf8(to_bytes(self_page.into_body(), 200000).await?.to_vec())?;
    assert!(!self_html.contains("method=\"post\""));
    assert_eq!(
        get_wallet(&limited, &limited_cookie, &url).await.status(),
        StatusCode::FORBIDDEN,
    );
    for (route, target, argument, audit_action) in [
        (
            "freeze-outgoing",
            h.target,
            "&reason_code=review",
            "wallet.outgoing_frozen",
        ),
        (
            "lift-recovery-hold",
            h.target,
            "",
            "wallet.recovery_hold_lifted",
        ),
        (
            "unfreeze-outgoing",
            h.target,
            "",
            "wallet.outgoing_unfrozen",
        ),
        ("reverse-transfer", transfer, "", "wallet.transfer_reversed"),
    ] {
        let action_html = html
            .split_once(&format!("action=\"/admin/commerce/{route}\">"))
            .and_then(|(_, form)| form.split_once("</form>"))
            .map(|(form, _)| form)
            .ok_or("Missing wallet action form")?;
        let field = |name: &str| {
            action_html
                .split_once(&format!("name=\"{name}\" value=\""))
                .and_then(|(_, value)| value.split_once('"'))
                .map(|(value, _)| value)
                .ok_or("Missing wallet form field")
        };
        let request = Uuid::parse_str(field("request_id")?)?;
        let form_account = Uuid::parse_str(field("wallet_account")?)?;
        assert_eq!(form_account, h.target);
        if route != "reverse-transfer" {
            assert_eq!(Uuid::parse_str(field("target")?)?, target);
        }
        let submit =
            async |router: &axum::Router,
                   session_cookie: &str,
                   token: &str,
                   target: Uuid,
                   reason: &str,
                   scope: Option<Uuid>|
                   -> Result<axum::response::Response, Box<dyn std::error::Error>> {
                let scope = scope.map_or_else(String::new, |id| format!("&wallet_account={id}"));
                Ok(router
                .clone()
                .oneshot(
                    HttpRequest::post(format!("/admin/commerce/{route}"))
                        .header("host", "staff.test")
                        .header("origin", "https://staff.test")
                        .header("cookie", session_cookie)
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(format!(
                            "request_id={request}&target={target}&reason={reason}{argument}{token}{scope}"
                        )))?,
                )
                .await?)
            };
        let valid_token = format!("&_csrf={}", field("_csrf")?);
        let limited_token = format!("&_csrf={limited_csrf}");
        let self_target = if route == "reverse-transfer" {
            self_transfer
        } else {
            h.actor
        };
        assert_eq!(
            submit(
                &app,
                &cookie,
                &valid_token,
                self_target,
                "Reviewed+wallet+request",
                Some(h.actor),
            )
            .await?
            .status(),
            StatusCode::FORBIDDEN,
            "{route} self-target"
        );
        assert_eq!(
            submit(&app, &cookie, &valid_token, target, "", Some(form_account))
                .await?
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{route} missing reason"
        );
        assert_eq!(
            submit(
                &app,
                &cookie,
                &valid_token,
                target,
                "Reviewed+wallet+request",
                Some(h.second),
            )
            .await?
            .status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{route} mismatched account"
        );
        for (router, session_cookie, token, scope, status) in [
            (
                &limited,
                &limited_cookie,
                limited_token.as_str(),
                Some(form_account),
                StatusCode::FORBIDDEN,
            ),
            (&app, &cookie, "", Some(form_account), StatusCode::FORBIDDEN),
            (
                &app,
                &cookie,
                valid_token.as_str(),
                Some(form_account),
                StatusCode::SEE_OTHER,
            ),
            (
                &app,
                &cookie,
                valid_token.as_str(),
                None,
                StatusCode::SEE_OTHER,
            ),
        ] {
            let response = submit(
                router,
                session_cookie,
                token,
                target,
                "Reviewed+wallet+request",
                scope,
            )
            .await?;
            assert_eq!(response.status(), status, "{route}");
            if status == StatusCode::SEE_OTHER {
                assert_eq!(
                    response.headers()["location"],
                    if scope.is_some() {
                        url.as_str()
                    } else {
                        "/admin/commerce"
                    }
                );
            }
        }
        let expected_reason = if route == "reverse-transfer" {
            let service = h.service();
            let maker = context(&h.pool, h.actor).await;
            let checker = context(&h.pool, h.second).await;
            assert_eq!(h.count("wallet_transfer_reversals").await, 0);
            assert_eq!(wallet.balance(h.target).await?.available, 74);
            assert!(matches!(
                service.approve(maker, request).await,
                Err(Error::Denied)
            ));
            assert!(matches!(
                service.approve(checker, request).await,
                Err(Error::Denied)
            ));

            sqlx::query(
                "INSERT INTO role_permissions(role_id,permission) VALUES ($1,'marketplace.manage')",
            )
            .bind(role)
            .execute(&h.pool)
            .await?;
            sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
                .bind(recipient)
                .bind(role)
                .execute(&h.pool)
                .await?;
            let recipient_context = context(&h.pool, recipient).await;
            service
                .authorize(recipient_context, &Command::ReverseTransfer)
                .await?;
            assert!(matches!(
                service.approve(recipient_context, request).await,
                Err(Error::Denied)
            ));

            let queue = get_wallet(&limited, &limited_cookie, "/admin/commerce").await;
            assert_eq!(queue.status(), StatusCode::OK);
            let queue = String::from_utf8(to_bytes(queue.into_body(), 200000).await?.to_vec())?;
            assert!(queue.contains(&format!("action=\"/admin/commerce/approvals/{request}\"")));
            assert!(queue.contains(&format!("value=\"{transfer}\"")));

            let approved = limited
                .clone()
                .oneshot(
                    HttpRequest::post(format!("/admin/commerce/approvals/{request}"))
                        .header("host", "staff.test")
                        .header("origin", "https://staff.test")
                        .header("cookie", &limited_cookie)
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(format!(
                            "_csrf={limited_csrf}&reason=value_verified"
                        )))?,
                )
                .await?;
            assert_eq!(approved.status(), StatusCode::SEE_OTHER);
            assert!(service.approve(checker, request).await?.replayed);
            assert_eq!(h.count("wallet_transfer_reversals").await, 1);
            "Staff-approved commerce reversal"
        } else {
            "Reviewed wallet request"
        };
        let audit: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT COALESCE(after->>'reason',after->>'freeze_note') FROM audit_log
             WHERE request_id=$1 AND actor=$2 AND action=$3 AND target=$4",
        )
        .bind(request)
        .bind(h.actor)
        .bind(audit_action)
        .bind(target.to_string())
        .fetch_all(&h.pool)
        .await?;
        assert_eq!(audit, [Some(expected_reason.into())], "{route}");
        if matches!(route, "freeze-outgoing" | "lift-recovery-hold") {
            assert!(matches!(
                wallet
                    .transfer(Uuid::now_v7(), h.target, recipient, 1)
                    .await,
                Err(wallet::Error::Refused(wallet::Refusal::OutgoingFrozen))
            ));
        }
        if route == "lift-recovery-hold" {
            let response = get_wallet(&app, &cookie, &url).await;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 200000).await?.to_vec())?;
            assert!(html.contains("Outgoing freeze</dt>\n    <dd>Active</dd>"));
            assert!(html.contains("Recovery hold</dt>\n    <dd>Inactive</dd>"));
            assert!(!html.contains("Recovery hold deadline"));
        }
        if route == "unfreeze-outgoing" {
            wallet
                .transfer(Uuid::now_v7(), h.target, recipient, 1)
                .await?;
        }
    }
    assert_eq!(wallet.balance(h.target).await?.available, 99);
    assert_eq!(wallet.balance(recipient).await?.available, 1);

    wallet.reserve(Uuid::now_v7(), h.target, 5).await?;
    let purchased_at = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
    let mut tx = h.pool.begin().await?;
    for (method_code, quantity) in [("card", 9_i64), ("blik", 11)] {
        let purchase_id = Uuid::now_v7();
        sqlx::query(
            "WITH credit AS (
                 INSERT INTO wallet_operations(id,kind,account_id,amount)
                 VALUES ($2,'top_up',$1,$3) RETURNING id,account_id,amount
             ), entry AS (
                 INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
                 SELECT uuidv7(),id,account_id,amount,0 FROM credit
             )
             INSERT INTO wallet_purchase_lots (
                 purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,
                 sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
             SELECT id,account_id,id,'test-provider',id::text,$4,true,$5,
                    $5::timestamptz+interval '720 hours',30,'fixture',amount,amount FROM credit",
        )
        .bind(h.target)
        .bind(purchase_id)
        .bind(quantity)
        .bind(method_code)
        .bind(purchased_at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    let response = get_wallet(&app, &cookie, &url).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 200000).await?.to_vec())?;
    assert!(html.contains("<dt>Transferable</dt><dd>94</dd>"));
    assert!(html.contains("<dt>Pending</dt><dd>20</dd>"));
    assert!(html.contains("<dt>Reserved</dt><dd>5</dd>"));
    let maturity_date = (purchased_at + time::Duration::days(30)).date();
    assert_eq!(
        html.matches(&format!("<h3><time datetime=\"{maturity_date}\">"))
            .count(),
        1
    );
    assert!(html.contains("9 · test-provider / card"));
    assert!(html.contains("11 · test-provider / blik"));
    for action in [
        "Outgoing coins frozen",
        "Recovery hold lifted",
        "Outgoing coins unfrozen",
        "Coin transfer reversed",
    ] {
        assert!(html.contains(&format!("<h3>{action}</h3>")), "{action}");
    }
    assert_eq!(html.matches(">Reviewed wallet request</dd>").count(), 3);
    assert!(html.contains(">Staff-approved commerce reversal</dd>"));
    assert!(html.contains(&transfer.to_string()));

    let recovery_event = async || -> Result<String, sqlx::Error> {
        sqlx::query_scalar(
            "INSERT INTO account_recovery_key_events(account_id,kind)
             VALUES ($1,'used') RETURNING 'recovery-key:' || id",
        )
        .bind(h.target)
        .fetch_one(&h.pool)
        .await
    };
    let reviewed = recovery_event().await?;
    let page = get_wallet(&app, &cookie, &url).await;
    assert_eq!(page.status(), StatusCode::OK);
    let page = String::from_utf8(to_bytes(page.into_body(), 200000).await?.to_vec())?;
    let form = page
        .split_once("action=\"/admin/commerce/lift-recovery-hold\">")
        .and_then(|(_, rest)| rest.split_once("</form>"))
        .ok_or("Missing lift form")?
        .0;
    let field = |name: &str| {
        form.split_once(&format!("name=\"{name}\" value=\""))
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(value, _)| value)
            .ok_or("Missing lift form field")
    };
    let later = recovery_event().await?;
    let response = app.clone().oneshot(
        HttpRequest::post("/admin/commerce/lift-recovery-hold")
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "request_id={}&_csrf={}&target={}&wallet_account={}&reason=Reviewed+wallet+request",
                field("request_id")?, field("_csrf")?, h.target, h.target
            )))?
    ).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let lifted: Vec<String> = sqlx::query_scalar(
        "SELECT event_key FROM wallet_lifted_credential_events
         WHERE account_id=$1 AND event_key=ANY($2)",
    )
    .bind(h.target)
    .bind([reviewed.clone(), later])
    .fetch_all(&h.pool)
    .await?;
    assert_eq!(lifted, [reviewed]);
    assert!(matches!(
        wallet
            .transfer(Uuid::now_v7(), h.target, recipient, 1)
            .await,
        Err(wallet::Error::Refused(
            wallet::Refusal::SensitiveHold { .. }
        ))
    ));
    h.close().await;
    Ok(())
}

#[tokio::test]
async fn wallet_transfer_uses_completed_recovery_events() -> Result<(), Box<dyn std::error::Error>>
{
    use oteryn_identity::{breach, mfa::Mfa, password, recovery_key, reset};
    use totp_rs::Builder;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new().await.ok_or("PostgreSQL required")?;
    let ledger = wallet::Ledger::new(
        h.pool.clone(),
        wallet::WalletFlags { enabled: true },
        wallet::wire::DatabasePolicy,
        wallet::wire::DatabasePolicy,
        Authority(h.pool.clone()),
    );
    let original_password = "local original passphrase";
    let reset_password = "local reset passphrase";
    let restored_password = "local restored passphrase";
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(h.target)
        .bind(password::hash(original_password)?)
        .execute(&h.pool)
        .await?;
    for candidate in [reset_password, restored_password] {
        let digest = breach::sha1_hex(candidate);
        sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact)
            VALUES($1,ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
            .bind(&digest[..5]).execute(&h.pool).await?;
    }
    ledger
        .adjust(Uuid::now_v7(), h.target, 50, h.actor, "Fixture funds")
        .await?;

    let mfa = Mfa::new(h.pool.clone(), [7; 32]);
    let secret = [8; 20];
    assert!(
        mfa.enroll_with_secret(h.target, original_password, secret)
            .await?
            .is_some()
    );
    let totp = Builder::new().with_secret(secret).build()?;
    assert!(
        mfa.confirm(
            h.target,
            original_password,
            &totp.generate_current().to_string()
        )
        .await?
        .is_some()
    );
    ledger
        .transfer(Uuid::now_v7(), h.target, h.second, 1)
        .await?;

    let mut keys = recovery_key::RecoveryKeys::new(h.pool.clone());
    keys.enabled = recovery_key::Enabled(true);
    let mut key = keys.generate(h.target, original_password).await?;
    keys.confirm(h.target, original_password, &key).await?;
    ledger
        .transfer(Uuid::now_v7(), h.target, h.second, 1)
        .await?;

    let ticket: Uuid = sqlx::query_scalar(
        "INSERT INTO tickets(account_id,request_key,category,subject)
        VALUES($1,uuidv7(),'account','Account review') RETURNING id",
    )
    .bind(h.target)
    .fetch_one(&h.pool)
    .await?;
    let evidence: Uuid = sqlx::query_scalar(
        "INSERT INTO support_mfa_reset_evidence(ticket_id,account_id,verified_by)
        VALUES($1,$2,$3) RETURNING id",
    )
    .bind(ticket)
    .bind(h.target)
    .bind(h.actor)
    .fetch_one(&h.pool)
    .await?;
    let mut tx = h.pool.begin().await?;
    assert!(oteryn_identity::mfa::staff_reset(&mut tx, h.target, evidence).await?);
    tx.commit().await?;

    for stage in ["staff MFA reset", "email password reset", "recovery key"] {
        if stage == "email password reset" {
            let token = "ab".repeat(32);
            sqlx::query(
                "INSERT INTO account_password_resets(account_id,token_hash,expires_at)
                VALUES($1,$2,now()+interval '1 hour')",
            )
            .bind(h.target)
            .bind(oteryn_identity::verify::token_hash(&token))
            .execute(&h.pool)
            .await?;
            assert_eq!(
                reset::complete(
                    &h.pool,
                    reset::Input {
                        email: "player@example.test".into(),
                        token,
                        password: reset_password.into(),
                        password_confirmation: reset_password.into(),
                    }
                )
                .await?,
                reset::Completion::Completed
            );
        }
        if stage == "recovery key" {
            // The password reset revoked the earlier key, so the owner creates
            // a new one before using it.
            key = keys.generate(h.target, reset_password).await?;
            keys.confirm(h.target, reset_password, &key).await?;
            assert_eq!(
                keys.recover(
                    "player@example.test",
                    &key,
                    restored_password,
                    restored_password
                )
                .await?,
                h.target
            );
        }
        let result = ledger.transfer(Uuid::now_v7(), h.target, h.second, 1).await;
        assert!(
            matches!(
                result,
                Err(wallet::Error::Refused(
                    wallet::Refusal::SensitiveHold { .. }
                ))
            ),
            "{stage}: {result:?}"
        );
        let mut tx = h.pool.begin().await?;
        let reviewed = wallet::recovery_events_in(&mut tx, h.target).await?;
        wallet::lift_recovery_hold_in(
            &mut tx,
            Uuid::now_v7(),
            h.target,
            h.actor,
            "Account review completed",
            &reviewed,
        )
        .await?;
        tx.commit().await?;
        ledger
            .transfer(Uuid::now_v7(), h.target, h.second, 1)
            .await?;
    }
    assert!(
        mfa.enroll_with_secret(h.target, restored_password, secret)
            .await?
            .is_some()
    );
    assert!(
        mfa.confirm(
            h.target,
            restored_password,
            &totp.generate_current().to_string()
        )
        .await?
        .is_some()
    );
    let key = keys.generate(h.target, restored_password).await?;
    keys.confirm(h.target, restored_password, &key).await?;
    assert!(
        mfa.disable_with_recovery_key("player@example.test", &key)
            .await?
    );
    let result = ledger.transfer(Uuid::now_v7(), h.target, h.second, 1).await;
    assert!(matches!(
        result,
        Err(wallet::Error::Refused(
            wallet::Refusal::SensitiveHold { .. }
        ))
    ));
    let mut tx = h.pool.begin().await?;
    let reviewed = wallet::recovery_events_in(&mut tx, h.target).await?;
    wallet::lift_recovery_hold_in(
        &mut tx,
        Uuid::now_v7(),
        h.target,
        h.actor,
        "Account review completed",
        &reviewed,
    )
    .await?;
    tx.commit().await?;

    // The confirmed request is due: SMTP accepted the old-address notice a
    // full cancellation window ago. Identity applies the address and records
    // the timestamp in the same transaction.
    sqlx::query(
        "WITH change AS (
           INSERT INTO account_email_changes
           (account_id,kind,old_email,new_email,confirmation_hash,revert_hash,immediate,
            confirmed_at,apply_after,expires_at,revert_until,created_at)
            VALUES ($1,'primary','player@example.test','updated@example.test',
                    sha256(uuid_send(uuidv7())),sha256(uuid_send(uuidv7())),false,
                    now(),now(),now()+interval '1 day',now()+interval '2 days',
                    now()-interval '169 hours')
            RETURNING id,old_email)
         INSERT INTO account_email_change_mail(change_id,recipient,subject,body,delivered_at)
         SELECT id,old_email,'Email change requested','',now()-interval '169 hours' FROM change",
    )
    .bind(h.target)
    .execute(&h.pool)
    .await?;
    let email = oteryn_identity::email_change::Service {
        pool: h.pool.clone(),
        enabled: true,
        security: Arc::new(oteryn_identity::email_change::TransactionalSecurity(mfa)),
        origin: "https://example.test".into(),
    };
    assert_eq!(email.apply_due().await?, 1);
    let result = ledger.transfer(Uuid::now_v7(), h.target, h.second, 1).await;
    assert!(matches!(
        result,
        Err(wallet::Error::Refused(
            wallet::Refusal::SensitiveHold { .. }
        ))
    ));
    h.close().await;
    Ok(())
}

#[tokio::test]
async fn pg_reconciliation_requeues_exhausted_browser_topup()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new().await.ok_or("PostgreSQL required")?;
    let intent = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES($1,$2,'test','top-up-recovery',149,'EUR','pending')")
        .bind(intent).bind(h.target).execute(&h.pool).await?;
    let checkout: Uuid = sqlx::query_scalar(
        "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,intended_payment_intent_id)
         VALUES(uuidv7(),$1,'test',25,149,'EUR',$2) RETURNING operation_id",
    ).bind(h.target).bind(intent).fetch_one(&h.pool).await?;
    struct PlayerAccounts;
    impl oteryn_payments::AccountReader for PlayerAccounts {
        async fn state(
            &self,
            _: Uuid,
        ) -> Result<oteryn_payments::AccountState, oteryn_payments::Error> {
            Ok(oteryn_payments::AccountState::Active)
        }

        async fn state_in(
            &self,
            _: &mut PgConnection,
            account: Uuid,
        ) -> Result<oteryn_payments::AccountState, oteryn_payments::Error> {
            self.state(account).await
        }
    }

    let provider = oteryn_payments::TestProvider::new(&[7; 32])?;
    let payments = oteryn_payments::Payments::new(
        h.pool.clone(),
        provider.clone(),
        PlayerAccounts,
        oteryn_payments::PaymentFlags { enabled: true },
    );
    let mut event = oteryn_payments::PaymentEvent {
        event_id: Uuid::now_v7().to_string(),
        intent_id: intent,
        provider_reference: "top-up-recovery".into(),
        amount: oteryn_payments::Amount {
            minor_units: 149,
            currency: "EUR".into(),
        },
        state: oteryn_payments::IntentState::Succeeded,
    };
    let paid = serde_json::to_vec(&event)?;
    assert_eq!(
        payments.webhook(&paid, &provider.sign(&paid)?).await?,
        oteryn_payments::WebhookOutcome::Applied
    );
    sqlx::query(
        "UPDATE outbox SET max_attempts=1 WHERE kind='wallet.top_up' AND idempotency_key=$1",
    )
    .bind(intent.to_string())
    .execute(&h.pool)
    .await?;
    let [job] = oteryn_db::outbox::claim(&h.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "expected one top-up job")?;
    assert!(oteryn_db::outbox::finish(&h.pool, &job, Some("delivery unavailable"), false).await?);
    assert!(oteryn_db::outbox::claim(&h.pool, 1, 60).await?.is_empty());

    let make_app = |actor, flags| {
        router(
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            h.effects(),
            flags,
        )
    };
    let get = |path: &str| {
        HttpRequest::get(path)
            .header("host", "staff.test")
            .header("accept-language", "en")
            .body(Body::empty())
            .unwrap()
    };
    let staff = make_app(h.actor, flags());
    let review = "/admin/commerce/reconciliation";
    let action = format!("{review}/{intent}/retry-top-up");
    let response = staff.clone().oneshot(get(review)).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(
        html.contains(&action),
        "staff review omitted an exhausted browser top-up"
    );
    assert!(html.contains(&checkout.to_string()));
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let post_with_note = |cookie: &str, csrf: &str, job_id: Uuid, attempts: i32, note: &str| {
        HttpRequest::post(&action)
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&checkout={checkout}&job={job_id}&attempts={attempts}&note={note}"
            )))
            .unwrap()
    };
    let post = |cookie: &str, csrf: &str, job_id, attempts| {
        post_with_note(cookie, csrf, job_id, attempts, "Verified+payment+delivery")
    };
    let retry = |job_id, attempts| staff.clone().oneshot(post(&cookie, csrf, job_id, attempts));
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(h.second)
        .execute(&h.pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'")
        .bind(h.second).execute(&h.pool).await?;
    let moderator = make_app(h.second, flags());
    let (moderator_cookie, moderator_csrf) = login(moderator.clone()).await;
    assert_eq!(
        moderator
            .oneshot(post(&moderator_cookie, &moderator_csrf, job.id, 1))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let disabled = make_app(
        h.actor,
        Flags {
            wallet: false,
            ..flags()
        },
    );
    let response = disabled.clone().oneshot(get(review)).await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(!html.contains(&action));
    assert_eq!(
        disabled
            .oneshot(post(&cookie, csrf, job.id, 1))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        staff
            .clone()
            .oneshot(post(&cookie, "bad", job.id, 1))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        retry(Uuid::now_v7(), 1).await?.status(),
        StatusCode::CONFLICT
    );

    sqlx::query("UPDATE store_web_topups SET minor_units=150 WHERE operation_id=$1")
        .bind(checkout)
        .execute(&h.pool)
        .await?;
    assert_eq!(retry(job.id, 1).await?.status(), StatusCode::CONFLICT);
    sqlx::query("UPDATE store_web_topups SET minor_units=149 WHERE operation_id=$1")
        .bind(checkout)
        .execute(&h.pool)
        .await?;
    sqlx::query("UPDATE outbox SET payload=jsonb_set(payload,'{amount}','150') WHERE id=$1")
        .bind(job.id)
        .execute(&h.pool)
        .await?;
    assert_eq!(retry(job.id, 1).await?.status(), StatusCode::CONFLICT);
    sqlx::query("UPDATE outbox SET payload=$2::jsonb WHERE id=$1")
        .bind(job.id)
        .bind(&job.payload)
        .execute(&h.pool)
        .await?;

    let refund = Uuid::now_v7();
    sqlx::query("INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,requires_approval,approved_by,result)
                 VALUES($1,$2,$3,'{\"kind\":\"refund\"}',repeat('0',64),true,$4,'{\"queued\":true}')")
        .bind(refund).bind(h.actor).bind(intent).bind(h.second).execute(&h.pool).await?;
    sqlx::query(
        "INSERT INTO commerce_refunds(operation_id,intent_id,account_id,amount,currency,provider)
                 VALUES($1,$2,$3,149,'EUR','test')",
    )
    .bind(refund)
    .bind(intent)
    .bind(h.target)
    .execute(&h.pool)
    .await?;
    assert_eq!(retry(job.id, 1).await?.status(), StatusCode::CONFLICT);
    // The provider definitively refused this refund, so its approval no longer fences delivery.
    sqlx::query(
        "UPDATE commerce_operations SET result='{\"refund_outcome\":\"refused\"}' WHERE id=$1",
    )
    .bind(refund)
    .execute(&h.pool)
    .await?;

    sqlx::raw_sql("CREATE FUNCTION reject_requeue_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN IF NEW.action='wallet.top_up.requeued' THEN RAISE EXCEPTION 'retry audit unavailable'; END IF;
        RETURN NEW; END $$;
        CREATE TRIGGER reject_requeue_receipt BEFORE INSERT ON audit_log
        FOR EACH ROW EXECUTE FUNCTION reject_requeue_receipt()").execute(&h.pool).await?;
    assert_eq!(
        retry(job.id, 1).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let rolled_back: (String, i32) =
        sqlx::query_as("SELECT state,max_attempts FROM outbox WHERE id=$1")
            .bind(job.id)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(rolled_back, ("dead".into(), 1));
    sqlx::query("DROP TRIGGER reject_requeue_receipt ON audit_log")
        .execute(&h.pool)
        .await?;
    let (repeat_cookie, repeat_csrf) = login(staff.clone()).await;
    let (first, repeat) = tokio::join!(
        retry(job.id, 1),
        staff
            .clone()
            .oneshot(post(&repeat_cookie, &repeat_csrf, job.id, 1)),
    );
    // The exact resubmission acknowledges the accepted retry; another note does not.
    assert_eq!(first?.status(), StatusCode::SEE_OTHER);
    assert_eq!(repeat?.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        staff
            .clone()
            .oneshot(post_with_note(
                &cookie,
                csrf,
                job.id,
                1,
                "A+different+review"
            ))
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(retry(job.id, 1).await?.status(), StatusCode::SEE_OTHER);
    let (state, attempts, max_attempts, key, payload, linked): (String, i32, i32, String, String, Option<Uuid>) =
        sqlx::query_as("SELECT o.state,o.attempts,o.max_attempts,o.idempotency_key,o.payload::text,t.payment_intent_id
                        FROM outbox o CROSS JOIN store_web_topups t WHERE o.id=$1 AND t.operation_id=$2")
            .bind(job.id).bind(checkout).fetch_one(&h.pool).await?;
    assert_eq!(
        (state.as_str(), attempts, max_attempts, key, payload, linked),
        (
            "pending",
            1,
            4,
            intent.to_string(),
            job.payload.clone(),
            None
        )
    );
    let [retried] = oteryn_db::outbox::claim(&h.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "expected the original job to become claimable")?;
    assert_eq!((retried.id, retried.attempts), (job.id, 2));
    let restarted = make_app(h.actor, flags());
    let (fresh_cookie, fresh_csrf) = login(restarted.clone()).await;
    assert_eq!(
        restarted
            .oneshot(post(&fresh_cookie, &fresh_csrf, job.id, 1))
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    assert!(!oteryn_db::outbox::finish(&h.pool, &job, None, false).await?);
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='wallet.top_up.requeued' AND actor=$1 AND target=$2
         AND after->>'job'=$3 AND length(after->>'note_sha256')=64",
    ).bind(h.actor).bind(intent.to_string()).bind(job.id.to_string()).fetch_one(&h.pool).await?;
    assert_eq!(audit, 1);
    assert_eq!(
        payments.webhook(&paid, &provider.sign(&paid)?).await?,
        oteryn_payments::WebhookOutcome::Replay
    );

    // Let the granted budget exhaust. The old generation remains a receipt
    // for the original submission and cannot grant a new budget.
    let mut running = retried;
    for attempt in 2..=4 {
        assert_eq!(running.attempts, attempt);
        assert!(
            oteryn_db::outbox::finish(&h.pool, &running, Some("delivery unavailable"), false)
                .await?
        );
        if attempt < 4 {
            sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
                .bind(job.id)
                .execute(&h.pool)
                .await?;
            [running] = oteryn_db::outbox::claim(&h.pool, 1, 60)
                .await?
                .try_into()
                .map_err(|_| "expected the next retry")?;
        }
    }
    assert_eq!(
        staff
            .clone()
            .oneshot(post_with_note(
                &cookie,
                csrf,
                job.id,
                1,
                "A+different+review"
            ))
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(retry(job.id, 1).await?.status(), StatusCode::SEE_OTHER);
    let budget: i32 = sqlx::query_scalar("SELECT max_attempts FROM outbox WHERE id=$1")
        .bind(job.id)
        .fetch_one(&h.pool)
        .await?;
    assert_eq!(budget, 4);
    event.event_id = Uuid::now_v7().to_string();
    event.state = oteryn_payments::IntentState::Refunded;
    let refunded = serde_json::to_vec(&event)?;
    assert_eq!(
        payments
            .webhook(&refunded, &provider.sign(&refunded)?)
            .await?,
        oteryn_payments::WebhookOutcome::Applied
    );
    assert_eq!(retry(job.id, 4).await?.status(), StatusCode::CONFLICT);
    let response = staff.clone().oneshot(get(review)).await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(!html.contains(&action));
    assert!(oteryn_db::outbox::claim(&h.pool, 1, 60).await?.is_empty());
    h.close().await;
    Ok(())
}

#[tokio::test]
async fn pg_reconciliation_requeues_replacement_topup_after_refund_refusal()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new().await.ok_or("PostgreSQL required")?;
    let staff = router(
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(h.actor, h.pool.clone()),
        Authority(h.pool.clone()),
        h.effects(),
        flags(),
    );
    for capacity_refund in [false, true] {
        let (mut operation, intent) = if capacity_refund {
            let intent = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES($1,$2,'test','capacity-refusal',100,'PLN','succeeded')",
            )
            .bind(intent)
            .bind(h.target)
            .execute(&h.pool)
            .await?;
            (Uuid::nil(), intent)
        } else {
            queued_refund(&h).await
        };
        sqlx::query(
            "INSERT INTO invoices(id,intent_id,account_id,amount,currency)
             VALUES(uuidv7(),$1,$2,100,'PLN')",
        )
        .bind(intent)
        .bind(h.target)
        .execute(&h.pool)
        .await?;
        let checkout: Uuid = sqlx::query_scalar(
            "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id)
             VALUES(uuidv7(),$1,'test',25,100,'PLN',$2) RETURNING operation_id",
        )
        .bind(h.target)
        .bind(intent)
        .fetch_one(&h.pool)
        .await?;
        let original: Uuid = sqlx::query_scalar(
            "INSERT INTO outbox(kind,payload,idempotency_key,state,attempts,max_attempts)
             VALUES('wallet.top_up',jsonb_build_object('intent_id',$1::uuid,'account_id',$2::uuid,
                    'amount',100,'currency','PLN'),$1::uuid::text,$3,1,1) RETURNING id",
        )
        .bind(intent)
        .bind(h.target)
        .bind(if capacity_refund { "done" } else { "dead" })
        .fetch_one(&h.pool)
        .await?;
        if capacity_refund {
            let mut tx = h.pool.begin().await?;
            effects::queue_topup_capacity_refund_in(&mut tx, intent).await?;
            operation =
                sqlx::query_scalar("SELECT operation_id FROM commerce_refunds WHERE intent_id=$1")
                    .bind(intent)
                    .fetch_one(&mut *tx)
                    .await?;
            tx.commit().await?;
        }
        let provider = RefundStub {
            refuse: true,
            ..Default::default()
        };
        h.effects()
            .payments
            .deliver_refund_with(&provider, &h.pool, operation)
            .await?;
        assert_eq!(provider.keys(), vec![intent]);

        let replacement: Uuid = sqlx::query_scalar(
            "UPDATE outbox SET state='dead',attempts=max_attempts
             WHERE kind='wallet.top_up' AND idempotency_key=$1 RETURNING id",
        )
        .bind(format!("refund-refused:{operation}"))
        .fetch_one(&h.pool)
        .await?;
        let (candidates, _) = topup_recovery::list(&h.pool, h.actor, None).await?;
        assert_eq!(
            candidates
                .iter()
                .filter(|row| row.intent == intent)
                .map(|row| row.job)
                .collect::<Vec<_>>(),
            vec![replacement],
        );
        let (cookie, csrf) = login(staff.clone()).await;
        let reply = staff.clone().oneshot(
            HttpRequest::post(format!("/admin/commerce/reconciliation/{intent}/retry-top-up"))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&checkout={checkout}&job={replacement}&attempts=1&note=Verified+refund+refusal"
                )))?,
        ).await?;
        assert_eq!(reply.status(), StatusCode::SEE_OTHER);
        let state = |job| {
            sqlx::query_scalar::<_, String>("SELECT state FROM outbox WHERE id=$1")
                .bind(job)
                .fetch_one(&h.pool)
        };
        assert_eq!(state(replacement).await?, "pending");
        assert_eq!(
            state(original).await?,
            if capacity_refund { "done" } else { "dead" }
        );
        let (candidates, _) = topup_recovery::list(&h.pool, h.actor, None).await?;
        assert!(candidates.iter().all(|row| row.intent != intent));
    }
    h.close().await;
    Ok(())
}

#[tokio::test]
async fn pg_reconciliation_recovers_browser_topup_at_attempt_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::with_migration(8, Some(20261203101000))
        .await
        .ok_or("PostgreSQL required")?;
    let intent = Uuid::now_v7();
    sqlx::query(
        "WITH paid AS (
            INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
            VALUES($1,$2,'test','top-up-at-limit',149,'EUR','succeeded')
            RETURNING id,account_id,amount,currency
        )
        INSERT INTO invoices(id,intent_id,account_id,amount,currency)
        SELECT uuidv7(),id,account_id,amount,currency FROM paid",
    )
    .bind(intent)
    .bind(h.target)
    .execute(&h.pool)
    .await?;
    let checkout: Uuid = sqlx::query_scalar(
        "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id)
         VALUES(uuidv7(),$1,'legacy',25,149,'EUR',$2) RETURNING operation_id",
    )
    .bind(h.target)
    .bind(intent)
    .fetch_one(&h.pool)
    .await?;
    sqlx::query(
        "INSERT INTO outbox(kind,payload,idempotency_key,attempts,max_attempts)
         VALUES('wallet.top_up',jsonb_build_object('intent_id',$1::uuid,'account_id',$2::uuid,
             'amount',149,'currency','EUR'),$1::text,99,100)",
    )
    .bind(intent)
    .bind(h.target)
    .execute(&h.pool)
    .await?;
    let [expired] = oteryn_db::test_support::claim_pre_mail_accounting(&h.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "expected the original job's final claim")?;
    assert_eq!(expired.attempts, 100);
    sqlx::query("UPDATE outbox SET leased_until=now() WHERE id=$1")
        .bind(expired.id)
        .execute(&h.pool)
        .await?;
    assert!(
        oteryn_db::test_support::claim_pre_mail_accounting(&h.pool, 1, 60)
            .await?
            .is_empty()
    );
    oteryn_db::migrate(&h.pool).await?;

    let make_app = |wallet, payments| {
        router(
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(h.actor, h.pool.clone()),
            Authority(h.pool.clone()),
            h.effects(),
            Flags {
                wallet,
                payments,
                refunds: false,
                ..flags()
            },
        )
    };
    let review = "/admin/commerce/reconciliation";
    let action = format!("{review}/{intent}/retry-top-up");
    let detail = format!("/admin/commerce?intent={intent}#payment-qualification");
    let get = |path: &str, locale: &str| {
        HttpRequest::get(path)
            .header("host", "staff.test")
            .header("accept-language", locale)
            .body(Body::empty())
            .unwrap()
    };
    let staff = make_app(true, true);
    for (locale, retry, detail_state) in [
        ("en", "Retry wallet delivery", "Stopped after retries"),
        (
            "pl",
            "Ponów dostarczenie do portfela",
            "Zatrzymano po ponowieniach",
        ),
    ] {
        let response = staff.clone().oneshot(get(review, locale)).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(
            html.contains(&action),
            "retry form missing at attempt 100 ({locale})"
        );
        assert!(html.contains(r#"name="attempts" value="100""#));
        assert!(html.contains(retry));
        assert!(html.contains(&detail), "qualification detail link missing");
        let response = staff
            .clone()
            .oneshot(get(&format!("/admin/commerce?intent={intent}"), locale))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains(detail_state));
        assert!(html.contains(&format!(r#"href="{review}""#)));
    }

    let (cookie, csrf) = login(staff.clone()).await;
    let post = |attempts: &str, csrf: &str| {
        HttpRequest::post(&action)
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&checkout={checkout}&job={}&attempts={attempts}&note=Verified+payment+delivery",
                expired.id
            )))
            .unwrap()
    };
    for (wallet, payments) in [(false, true), (true, false)] {
        let disabled = make_app(wallet, payments);
        let response = disabled
            .clone()
            .oneshot(get(if payments { review } else { "/admin/commerce" }, "en"))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(!html.contains("exhausted-top-ups"));
        if !payments {
            assert!(!html.contains(review));
        }
        assert_eq!(
            disabled.oneshot(post("100", &csrf)).await?.status(),
            StatusCode::NOT_FOUND
        );
    }
    for (attempts, token, status) in [
        ("100", "bad", StatusCode::FORBIDDEN),
        ("99", csrf.as_str(), StatusCode::CONFLICT),
        (
            "2147483648",
            csrf.as_str(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            staff.clone().oneshot(post(attempts, token)).await?.status(),
            status
        );
    }

    let response = staff.clone().oneshot(post("100", &csrf)).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["location"], review);
    // The exact resubmission acknowledges the accepted retry without a new budget.
    assert_eq!(
        staff.clone().oneshot(post("100", &csrf)).await?.status(),
        StatusCode::SEE_OTHER
    );
    let result: (String, i32, i32, String, String) = sqlx::query_as(
        "SELECT state,attempts,max_attempts,idempotency_key,payload::text FROM outbox WHERE id=$1",
    )
    .bind(expired.id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(
        result,
        (
            "pending".into(),
            100,
            103,
            intent.to_string(),
            expired.payload.clone()
        )
    );

    let [retried] = oteryn_db::outbox::claim(&h.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "expected the recovered job to be claimable")?;
    assert_eq!((retried.id, retried.attempts), (expired.id, 101));
    assert!(!oteryn_db::outbox::renew(&h.pool, &expired, 60).await?);
    assert!(!oteryn_db::outbox::finish(&h.pool, &expired, None, false).await?);
    assert!(oteryn_db::outbox::finish(&h.pool, &retried, None, false).await?);
    let response = staff.clone().oneshot(get(review, "pl")).await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(!html.contains(&action));
    let response = staff
        .oneshot(get(&format!("/admin/commerce?intent={intent}"), "en"))
        .await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("<dt>Wallet delivery job</dt><dd>Completed</dd>"));
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='wallet.top_up.requeued'
           AND actor=$1 AND target=$2 AND before->>'attempts'='100' AND after->>'max_attempts'='103'",
    )
    .bind(h.actor)
    .bind(intent.to_string())
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(audits, 1);
    h.close().await;
    Ok(())
}

#[tokio::test]
async fn pg_payment_reconciliation_view_requires_rbac_and_csrf_and_audits_resolution() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PORTAL_TEST_DATABASE_URL");
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(h.second)
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'")
        .bind(h.second)
        .execute(&h.pool)
        .await
        .unwrap();

    let id: Uuid = sqlx::query_scalar(
        "WITH run AS (
            INSERT INTO payment_reconciliation_runs(environment,merchant,window_start,window_end)
            VALUES ('stripe:testing','acct_fixture', now() - interval '1 day', now()) RETURNING id
         ) INSERT INTO payment_reconciliation_discrepancies
            (first_run_id,environment,merchant,kind,reference,reason,provider_evidence,evidence_sha256)
         SELECT id,'stripe:testing','acct_fixture','charge','ch_fixture','missing_local',
             '{\"fact\":{\"amount\":499,\"currency\":\"PLN\"}}'::jsonb,repeat('a',64)
         FROM run RETURNING id",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();

    let make_app = |actor, flags| {
        router(
            h.pool.clone(),
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Session(actor, h.pool.clone()),
            Authority(h.pool.clone()),
            h.effects(),
            flags,
        )
    };
    let url = "/admin/commerce/reconciliation";
    let get = || {
        HttpRequest::get(url)
            .header("host", "staff.test")
            .header("accept-language", "en")
            .body(Body::empty())
            .unwrap()
    };
    let staff = make_app(h.actor, flags());
    assert_eq!(
        make_app(
            h.actor,
            Flags {
                payments: false,
                ..flags()
            }
        )
        .oneshot(get())
        .await
        .unwrap()
        .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    let moderator = make_app(h.second, flags());
    assert_eq!(
        moderator.clone().oneshot(get()).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let response = staff.clone().oneshot(get()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 100_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("ch_fixture"));
    assert!(html.contains("Missing local record"));
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let post = |cookie: &str, csrf: &str, note: &str| {
        HttpRequest::post(format!("{url}/{id}/resolve"))
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={csrf}&note={note}")))
            .unwrap()
    };

    // Use a valid session and CSRF from another Commerce page, then check that
    // the route still requires payments.reconcile.
    let response = moderator
        .clone()
        .oneshot(
            HttpRequest::get("/admin/commerce")
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mod_cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let mod_html = String::from_utf8(
        to_bytes(response.into_body(), 100_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let mod_csrf = mod_html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let note = "Confirmed+outside+the+portal";
    assert_eq!(
        moderator
            .oneshot(post(&mod_cookie, mod_csrf, note))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    for (token, note, status) in [
        ("wrong", note, StatusCode::FORBIDDEN),
        (csrf, "short", StatusCode::UNPROCESSABLE_ENTITY),
        (csrf, note, StatusCode::SEE_OTHER),
        (csrf, note, StatusCode::SEE_OTHER),
        (csrf, "Edited+resolution+note", StatusCode::CONFLICT),
    ] {
        assert_eq!(
            staff
                .clone()
                .oneshot(post(&cookie, token, note))
                .await
                .unwrap()
                .status(),
            status
        );
    }

    let (actor, stored, audit_count): (Uuid, String, i64) = sqlx::query_as(
        "SELECT resolved_by,resolution_note,
         (SELECT count(*) FROM audit_log WHERE action='commerce.payment_reconciliation.resolved'
          AND actor=d.resolved_by AND target=d.id::text
          AND length(after->>'note_sha256')=64)
         FROM payment_reconciliation_discrepancies d WHERE id=$1 AND resolved_at IS NOT NULL",
    )
    .bind(id)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(
        (actor, stored.as_str(), audit_count),
        (h.actor, "Confirmed outside the portal", 1)
    );
    let page = staff.oneshot(get()).await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let html =
        String::from_utf8(to_bytes(page.into_body(), 100_000).await.unwrap().to_vec()).unwrap();
    assert!(html.contains("No open discrepancies."));
    assert!(!html.contains("ch_fixture"));
    h.close().await;
}

#[tokio::test]
async fn postgres_configured_commerce_refunds_verified_uncredited_sandbox_orders() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL is required");
    let commerce = |receiver: bool| {
        let mut effects = domain_effects(
            h.pool.clone(),
            flags(),
            Some(h.effects().payments),
            oteryn_store::purchase::Settings::default(),
        );
        effects.payments =
            ConfiguredPayments::new(h.pool.clone(), Some(h.effects().payments), |key| {
                Some(
                    match key {
                        "OTERYN_PAYMENTS_ENABLED"
                        | "OTERYN_REFUNDS_ENABLED"
                        | "PORTAL_COIN_PURCHASES_ENABLED" => "true",
                        "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED" if receiver => "true",
                        "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET" if receiver => {
                            "sandbox-signing-secret-test-fixture"
                        }
                        "OTERYN_ENV" => "testing",
                        "OTERYN_PUBLIC_ORIGIN" => "https://example.test",
                        _ => return None,
                    }
                    .to_owned(),
                )
            });
        Commerce::new(h.pool.clone(), Authority(h.pool.clone()), effects, flags())
    };
    let enabled = commerce(true);
    let disabled = commerce(false);
    let payment = Uuid::now_v7();
    // Durable state left by verified sandbox success when the Wallet ceiling
    // prevents the credit, including the original provider event.
    sqlx::query(
        "WITH intent AS (
             INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             VALUES ($1,$2,'test','test:' || $1::uuid::text,100,'PLN','succeeded') RETURNING id
         ), verified AS (
             INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state)
             SELECT uuidv7(),'test','coin-checkout:' || id || ':paid',id,'succeeded' FROM intent
         ), quote AS (
             INSERT INTO coin_purchase_quotes
                 (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
             VALUES (uuidv7(),$2,uuidv7(),100,100,'PLN',2,'testing',now()) RETURNING id,package_id
         )
         INSERT INTO coin_purchase_orders
             (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,
              environment,payment_intent_id,state,code,review_required,sandbox_captured_at)
         SELECT uuidv7(),$2,uuidv7(),id,package_id,100,100,'PLN',2,'testing',$1,
                'processing','COIN_ORDER_PROCESSING',true,now() FROM quote",
    )
    .bind(payment)
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();
    let proposer = context(&h.pool, h.actor).await;
    let approver = context(&h.pool, h.second).await;
    let unbound = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES($1,$2,'test','test:' || $1::uuid::text,100,'PLN','succeeded')")
        .bind(unbound).bind(h.target).execute(&h.pool).await.unwrap();
    assert!(matches!(
        enabled
            .submit(proposer, request(unbound, Command::Refund))
            .await,
        Err(Error::Conflict)
    ));
    // Pre-existing proposals still need a usable settlement route at approval.
    let old = h
        .service()
        .submit(proposer, request(unbound, Command::Refund))
        .await
        .unwrap();
    assert!(matches!(
        enabled.approve(approver, old.id).await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        disabled
            .submit(proposer, request(payment, Command::Refund))
            .await,
        Err(Error::Unavailable)
    ));
    assert!(
        enabled
            .submit(
                proposer,
                request(payment, Command::RefundCoins { coins: 50 })
            )
            .await
            .is_err()
    );

    let refund = request(payment, Command::Refund);
    assert!(
        enabled
            .submit(proposer, refund.clone())
            .await
            .unwrap()
            .pending
    );
    assert!(matches!(
        disabled.approve(approver, refund.request_id).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(h.count("outbox").await, 0);
    assert_eq!(h.count("commerce_refunds").await, 0);
    assert!(
        !enabled
            .approve(approver, refund.request_id)
            .await
            .unwrap()
            .pending
    );
    assert!(
        enabled
            .approve(approver, refund.request_id)
            .await
            .unwrap()
            .replayed
    );
    assert_eq!(h.count("commerce_refunds").await, 1);
    let mut tx = h.pool.begin().await.unwrap();
    assert!(
        oteryn_payments::approved_refund_in(&mut tx, payment)
            .await
            .unwrap()
    );
    tx.commit().await.unwrap();
    let jobs = oteryn_db::outbox::claim(&h.pool, 10, 60).await.unwrap();
    let [job] = jobs.as_slice() else {
        panic!("expected one refund job");
    };
    assert_eq!(job.kind, "commerce.refund");
    let delivery = RefundDelivery {
        pool: h.pool.clone(),
        adapter: h.effects().payments,
    };
    delivery.run(job).await.unwrap();
    delivery.run(job).await.unwrap();
    let (state, _, reference) = refund_row(&h, refund.request_id).await;
    assert_eq!(state, "done");
    assert!(reference.is_some());
    assert_eq!(h.count("wallet_operations").await, 0);
    assert_eq!(h.count("coin_purchase_reversals").await, 0);
    h.close().await;
}

fn native_refund_dispatch(h: &Harness) -> Option<oteryn_payments::refund_policy::Dispatch> {
    let settings = |key: &str| match key {
        "OTERYN_PAYMENTS_ENABLED" | "OTERYN_REFUNDS_ENABLED" | "PORTAL_COIN_PURCHASES_ENABLED" => {
            Some("true".into())
        }
        "OTERYN_ENV" => Some("testing".into()),
        "OTERYN_PUBLIC_ORIGIN" => Some("https://staff.test".into()),
        _ => None,
    };
    oteryn_payments::refund_policy::Dispatch::configured(h.pool.clone(), settings)
}

#[tokio::test]
async fn postgres_staff_refund_review_version_tracks_the_exact_purchase_job()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new().await.ok_or("PostgreSQL required")?;
    let (intent, order) = paid_coin_purchase(&h).await?;
    let dispatch = native_refund_dispatch(&h).ok_or("coin refund fixture must be enabled")?;
    let mut effects = domain_effects(
        h.pool.clone(),
        flags(),
        None,
        oteryn_store::purchase::Settings::default(),
    );
    effects.payments.coin_refunds = Some(dispatch.clone());
    let service = Commerce::new(h.pool.clone(), Authority(h.pool.clone()), effects, flags());
    let ledger = h.effects().wallet.with_coin_maturity(true);
    ledger
        .adjust(Uuid::now_v7(), h.target, -60, h.actor, "fixture spend")
        .await?;
    ledger
        .adjust(
            Uuid::now_v7(),
            h.target,
            500,
            h.actor,
            "unrelated fixture funds",
        )
        .await?;

    let review_url = "/admin/commerce/reconcile?lang=en";
    let get_review = || {
        HttpRequest::get(format!("{review_url}&id={intent}"))
            .header("host", "staff.test")
            .body(Body::empty())
    };
    let panel = router(
        h.pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(h.actor, h.pool.clone()),
        Authority(h.pool.clone()),
        h.effects(),
        flags(),
    );
    let disabled = panel.clone().oneshot(get_review()?).await?;
    assert_eq!(disabled.status(), StatusCode::OK);
    let disabled = to_bytes(disabled.into_body(), 100_000).await?;
    let disabled = std::str::from_utf8(&disabled)?;
    assert!(disabled.contains("Staff refunds unavailable"));
    assert!(!disabled.contains("Reconciliation and refund actions"));
    let panel = panel.layer(axum::Extension(dispatch.clone()));
    let read_review = |panel: axum::Router| async move {
        let response = panel.oneshot(get_review()?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()["set-cookie"]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing session cookie")?
            .to_owned();
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        Ok::<_, Box<dyn std::error::Error>>((cookie, html))
    };
    let (_, eligible) = read_review(panel.clone()).await?;
    assert!(eligible.contains("Eligible for review by two staff members"));
    assert!(eligible.contains("Reconciliation and refund actions"));

    let first = context(&h.pool, h.actor).await;
    let second = context(&h.pool, h.second).await;
    assert!(matches!(
        service
            .submit(first, request(intent, Command::RefundCoins { coins: 41 }))
            .await,
        Err(Error::RefundPolicy(
            oteryn_payments::refund_policy::Refusal::ExceedsUnspent { available: 40 }
        ))
    ));
    let older = request(intent, Command::RefundCoins { coins: 10 });
    assert!(service.submit(first, older.clone()).await?.pending);
    let requested = request(intent, Command::RefundCoins { coins: 40 });
    assert!(service.submit(first, requested.clone()).await?.pending);
    let (cookie, pending) = read_review(panel.clone()).await?;
    assert!(pending.contains("Awaiting second reviewer"));
    let read_field = |html: &str, name| {
        html.split(&format!("name=\"{name}\" value=\""))
            .nth(1)
            .and_then(|value| value.split('"').next())
            .map(str::to_owned)
            .ok_or("missing review form field")
    };
    let version = read_field(&pending, "version")?;
    let csrf = read_field(&pending, "_csrf")?;
    // A decision from a transaction started before the latest request can
    // commit later while retaining an earlier updated_at.
    sqlx::query(
        "UPDATE commerce_operations SET result='{\"status\":\"cancelled\"}', approved_by=$2,
                updated_at=(SELECT updated_at - interval '1 microsecond'
                            FROM commerce_operations WHERE id=$3)
         WHERE id=$1",
    )
    .bind(older.request_id)
    .bind(h.second)
    .bind(requested.request_id)
    .execute(&h.pool)
    .await?;
    let post_review = |cookie: &str, csrf: &str, version: &str| {
        HttpRequest::post(review_url)
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&id={intent}&request_id={}&version={version}&reason=evidence_reviewed",
                Uuid::now_v7()
            )))
    };
    assert_eq!(
        panel
            .clone()
            .oneshot(post_review(&cookie, &csrf, &version)?)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    let (cookie, pending) = read_review(panel.clone()).await?;
    assert!(pending.contains("Awaiting second reviewer"));
    let version = read_field(&pending, "version")?;
    let csrf = read_field(&pending, "_csrf")?;
    for (token, status) in [
        ("bad", StatusCode::FORBIDDEN),
        (&csrf, StatusCode::SEE_OTHER),
    ] {
        assert_eq!(
            panel
                .clone()
                .oneshot(post_review(&cookie, token, &version)?)
                .await?
                .status(),
            status
        );
    }
    assert!(matches!(
        service.approve(first, requested.request_id).await,
        Err(Error::Denied)
    ));
    assert_eq!(h.count("outbox").await, 0);
    assert!(!service.approve(second, requested.request_id).await?.pending);
    assert!(
        service
            .approve(second, requested.request_id)
            .await?
            .replayed
    );
    let (_, queued) = read_review(panel.clone()).await?;
    assert!(queued.contains("Queued for provider"));
    let queued_version = read_field(&queued, "version")?;
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM outbox WHERE kind='payments.coin_refund' AND idempotency_key=$1",
    )
    .bind(order.to_string())
    .fetch_one(&h.pool)
    .await?;
    sqlx::query(
        "INSERT INTO outbox(kind,idempotency_key,state,payload)
         VALUES('payments.coin_refund',$1,'dead',$2)",
    )
    .bind(intent.to_string())
    .bind(&payload)
    .execute(&h.pool)
    .await?;
    let (_, queued) = read_review(panel.clone()).await?;
    assert_eq!(read_field(&queued, "version")?, queued_version);
    sqlx::query(
        "UPDATE outbox SET payload=jsonb_set(payload,'{coins}','39')
         WHERE kind='payments.coin_refund' AND idempotency_key=$1",
    )
    .bind(order.to_string())
    .execute(&h.pool)
    .await?;
    let (_, changed) = read_review(panel.clone()).await?;
    assert_ne!(read_field(&changed, "version")?, queued_version);
    sqlx::query(
        "UPDATE outbox SET payload=$2 WHERE kind='payments.coin_refund' AND idempotency_key=$1",
    )
    .bind(order.to_string())
    .bind(&payload)
    .execute(&h.pool)
    .await?;
    let jobs = oteryn_db::outbox::claim(&h.pool, 10, 60).await?;
    assert_eq!(jobs.len(), 1);
    let key: String = sqlx::query_scalar("SELECT idempotency_key FROM outbox WHERE id=$1")
        .bind(jobs[0].id)
        .fetch_one(&h.pool)
        .await?;
    assert_eq!(key, order.to_string());
    let (_, claimed) = read_review(panel).await?;
    assert_ne!(read_field(&claimed, "version")?, queued_version);
    dispatch.deliver(&jobs[0]).await?;
    dispatch.deliver(&jobs[0]).await?;
    let (remaining, code, audits, amount): (i64, String, i64, i64) = sqlx::query_as(
        "SELECT l.remaining,o.code,
                (SELECT count(*) FROM audit_log WHERE action='coin_purchase.refund_dispatched'),
                (SELECT (after->'amount'->>'minor_units')::bigint FROM audit_log
                 WHERE action='coin_purchase.refund_dispatched' AND request_id=$2)
         FROM coin_purchase_orders o JOIN wallet_purchase_lots l ON l.purchase_id=o.id WHERE o.id=$1",
    ).bind(order).bind(requested.request_id).fetch_one(&h.pool).await?;
    assert_eq!(
        (remaining, code.as_str(), audits, amount),
        (0, "COIN_ORDER_PARTIALLY_REFUNDED", 1, 199)
    );
    assert_eq!(ledger.balance(h.target).await?.available, 500);
    let app = payment_review_app(&h);
    for state in ["done", "running", "dead"] {
        // A worker can commit the payout and then crash before acknowledging its final lease.
        sqlx::query(
            "UPDATE outbox SET state=$2, attempts=max_attempts,
             leased_until=CASE WHEN $2='running' THEN now()-interval '1 second' END WHERE id=$1",
        )
        .bind(jobs[0].id)
        .bind(state)
        .execute(&h.pool)
        .await?;
        let detail =
            payment_review_html(payment_review_get(&app, &format!("id={intent}")).await).await;
        assert!(detail.contains("<dt>Refund</dt>"), "{state}: {detail}");
        assert!(
            detail.contains("Refund settlement verified"),
            "{state}: {detail}"
        );
        assert!(detail.contains("1.99 PLN"), "{state}: {detail}");
        assert!(detail.contains("Succeeded"), "{state}: {detail}");
        let queue = payment_review_get(&app, &format!("id={intent}&queue=true")).await;
        assert_eq!(queue.status(), StatusCode::NOT_FOUND, "{state}");
    }
    h.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_commerce_refund_heartbeat_preserves_payment_review() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let (_, payment) = queued_refund(&h).await;
    let app = payment_review_app(&h);
    review_across_refund_heartbeat(&h, &app, payment, "/admin/commerce/reconcile", "en").await;
    h.close().await;
}

async fn review_across_refund_heartbeat(
    h: &Harness,
    app: &axum::Router,
    payment: Uuid,
    path: &str,
    lang: &str,
) {
    use oteryn_db::outbox;

    let connect_worker = || {
        PgPoolOptions::new().max_connections(1).connect_with(
            h.pool
                .connect_options()
                .as_ref()
                .clone()
                .options([("search_path", &h.schema)]),
        )
    };
    let worker = connect_worker().await.unwrap();
    let mut jobs = outbox::claim(&worker, 10, 60).await.unwrap();
    assert_eq!(jobs.len(), 1);
    let first = jobs.pop().unwrap();
    let get = async |query: &str| {
        let response = app
            .clone()
            .oneshot(
                HttpRequest::get(format!("{path}?lang={lang}{query}"))
                    .header("host", "staff.test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers().get("set-cookie").map(|cookie| {
            cookie
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned()
        });
        let html = String::from_utf8(
            to_bytes(response.into_body(), 200_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains(&format!("<html lang=\"{lang}\">")));
        (html, cookie)
    };
    let field = |html: &str, name| {
        html.split_once(&format!("name=\"{name}\" value=\""))
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .to_owned()
    };
    let detail = format!("&id={payment}");
    let (html, cookie) = get(&detail).await;
    let cookie = cookie.unwrap();
    let version = field(&html, "version");
    let csrf = field(&html, "_csrf");
    let request = field(&html, "request_id");
    let post = async |request: &str, version: &str, csrf: &str| {
        app.clone()
            .oneshot(
                HttpRequest::post(format!("{path}?lang={lang}"))
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&id={payment}&request_id={request}&version={version}&reason=evidence_reviewed"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    };
    let lease_until = || {
        sqlx::query_scalar::<_, outbox::OffsetDateTime>(
            "SELECT leased_until FROM outbox WHERE id=$1",
        )
        .bind(first.id)
        .fetch_one(&h.pool)
    };
    let old_lease = lease_until().await.unwrap();
    assert!(outbox::renew(&worker, &first, 120).await.unwrap());
    assert!(lease_until().await.unwrap() > old_lease);
    assert!(outbox::claim(&h.pool, 1, 60).await.unwrap().is_empty());
    assert_eq!(
        post(&request, "bad-version", &csrf).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(&request, &version, "bad-csrf").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&request, &version, &csrf).await,
        StatusCode::SEE_OTHER,
        "a heartbeat must preserve the review form"
    );
    assert_eq!(field(&get(&detail).await.0, "version"), version);
    assert!(!get("&queue=true").await.0.contains(&payment.to_string()));

    let (renewed, replay) = tokio::join!(
        outbox::renew(&worker, &first, 120),
        post(&request, &version, &csrf),
    );
    assert!(renewed.unwrap());
    assert_eq!(replay, StatusCode::SEE_OTHER);
    assert!(
        get("")
            .await
            .0
            .contains(&format!("?lang={lang}&amp;id={payment}"))
    );

    // Reclaim the same row after the worker disconnects and its lease expires.
    worker.close().await;
    sqlx::query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
        .bind(first.id)
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(field(&get(&detail).await.0, "version"), version);
    let worker = connect_worker().await.unwrap();
    assert!(!outbox::renew(&worker, &first, 60).await.unwrap());
    let next = outbox::claim(&worker, 1, 60).await.unwrap().pop().unwrap();
    assert_eq!((next.id, next.attempts), (first.id, first.attempts + 1));
    assert!(!outbox::renew(&worker, &first, 60).await.unwrap());
    assert!(!outbox::finish(&worker, &first, None, false).await.unwrap());
    let (html, _) = get(&detail).await;
    let reclaimed = field(&html, "version");
    let next_request = field(&html, "request_id");
    assert_ne!(reclaimed, version);
    // A replay of the recorded request returns its first result; a new
    // request with the stale version conflicts.
    assert_eq!(post(&request, &version, &csrf).await, StatusCode::SEE_OTHER);
    assert_eq!(
        post(&next_request, &version, &csrf).await,
        StatusCode::CONFLICT
    );
    assert!(
        outbox::finish(&worker, &next, Some("test delivery outcome"), true)
            .await
            .unwrap()
    );
    let (html, _) = get(&detail).await;
    let outcome = field(&html, "version");
    let outcome_request = field(&html, "request_id");
    assert_ne!(outcome, reclaimed);
    assert_eq!(
        post(&next_request, &reclaimed, &csrf).await,
        StatusCode::CONFLICT
    );
    assert!(
        get("&queue=true")
            .await
            .0
            .contains(&format!("?lang={lang}&amp;id={payment}"))
    );

    let stored = || {
        sqlx::query_as::<_, (Vec<String>, i64)>(
            "SELECT ARRAY(SELECT result->>'review_version' FROM commerce_operations
                          WHERE target_id=$1 AND command->>'kind'='reconcile' ORDER BY created_at),
                    (SELECT count(*) FROM audit_log WHERE action='commerce.payment.reviewed')",
        )
        .bind(payment)
        .fetch_one(&h.pool)
    };
    sqlx::query(
        "ALTER TABLE audit_log ADD CONSTRAINT reject_review_audit
         CHECK (action <> 'commerce.payment.reviewed') NOT VALID",
    )
    .execute(&h.pool)
    .await
    .unwrap();
    assert_eq!(
        post(&outcome_request, &outcome, &csrf).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(stored().await.unwrap(), (vec![version.clone()], 1));
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_review_audit")
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(
        post(&outcome_request, &outcome, &csrf).await,
        StatusCode::SEE_OTHER
    );
    assert!(!get("&queue=true").await.0.contains(&payment.to_string()));

    sqlx::query(
        "UPDATE account_roles SET role_id=(SELECT id FROM roles WHERE key='support')
         WHERE account_id=$1",
    )
    .bind(h.actor)
    .execute(&h.pool)
    .await
    .unwrap();
    assert_eq!(
        post(&outcome_request, &outcome, &csrf).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(stored().await.unwrap(), (vec![version, outcome], 2));
    worker.close().await;
}

#[tokio::test]
async fn postgres_expired_refund_console_checks_reconciliation_permission() {
    let h = Harness::new().await.expect("PostgreSQL test configuration");
    let custody = std::env::temp_dir().join(format!("stripe-policy-{}", Uuid::now_v7()));
    std::fs::create_dir(&custody).unwrap();
    let secret = custody.join("api");
    let webhook = custody.join("webhook");
    std::fs::write(&secret, "sk_test_fixture_operator_only").unwrap();
    std::fs::write(&webhook, "whsec_fixture_operator_only").unwrap();
    let lookup = |name: &str| {
        Some(match name {
            "OTERYN_PAYMENTS_ENABLED" | "OTERYN_REFUNDS_ENABLED" | "OTERYN_STRIPE_ENABLED" => {
                "true".into()
            }
            "OTERYN_STRIPE_MERCHANT_ACCOUNT" => "acct_fixture".into(),
            "OTERYN_ENV" => "testing".into(),
            "OTERYN_PUBLIC_ORIGIN" => "https://payments.example.test".into(),
            "OTERYN_STRIPE_SECRET_KEY_FILE" => secret.to_str()?.into(),
            "OTERYN_STRIPE_WEBHOOK_SECRET_FILE" => webhook.to_str()?.into(),
            _ => return None,
        })
    };
    let job = Uuid::now_v7();
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(h.second)
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'",
    )
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();
    for actor in [h.target, h.second] {
        assert!(matches!(
            close_expired_coin_refund(&h.pool, actor, job, "case-fixture", lookup).await,
            Err(Error::Denied)
        ));
    }
    assert!(matches!(
        close_expired_coin_refund(&h.pool, h.actor, job, "case-fixture", lookup).await,
        Err(Error::Conflict)
    ));
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='coin_purchase.expired_refund_closed_unpaid'",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(audits, 0);
    std::fs::remove_dir_all(custody).unwrap();
    h.close().await;
}

mod payment_review;
mod service_refund;

#[tokio::test]
async fn postgres_approved_native_test_refund_dispatches_after_maturity_is_disabled()
-> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "OTERYN_COMMERCE_REFUND_MATURITY_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let module = module_path!().split_once("::").ok_or("test module")?.1;
        let test = "postgres_approved_native_test_refund_dispatches_after_maturity_is_disabled";
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
            .env(CHILD, "1")
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_COIN_MATURITY_ENABLED", "false")
            .env("OTERYN_WALLET_ENABLED", "true")
            .env("OTERYN_SHOP_TEST_PAYMENTS_ENABLED", "true")
            .env("PORTAL_COIN_PURCHASES_ENABLED", "true")
            .env("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED", "true")
            .status()?;
        assert!(status.success());
        return Ok(());
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new()
        .await
        .ok_or("PostgreSQL fixture unavailable")?;
    let (operation, payment) = queued_refund(&h).await;
    // A pre-existing sandbox credit and a staff approval retained by the
    // new worker after its restart with maturity disabled.
    let receipt = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO invoices(id,intent_id,account_id,amount,currency) VALUES($1,$2,$3,100,'PLN')",
    )
    .bind(receipt)
    .bind(payment)
    .bind(h.target)
    .execute(&h.pool)
    .await?;
    sqlx::query(
        "WITH quote AS (
             INSERT INTO coin_purchase_quotes
                (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
             VALUES(uuidv7(),$2,uuidv7(),25,100,'PLN',2,'testing',now()) RETURNING id,package_id
         )
         INSERT INTO coin_purchase_orders
            (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,
             environment,payment_intent_id,state,code,receipt_id)
         SELECT uuidv7(),$2,uuidv7(),id,package_id,25,100,'PLN',2,'testing',$1,'paid','COIN_ORDER_PAID',$3
         FROM quote",
    )
    .bind(payment)
    .bind(h.target)
    .bind(receipt)
    .execute(&h.pool)
    .await?;
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(h.target)
        .execute(&h.pool)
        .await?;
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
         VALUES($1,'top_up',$2,25,$2,'wallet-top-up:' || $1::text)",
    )
    .bind(payment)
    .bind(h.target)
    .execute(&h.pool)
    .await?;
    sqlx::query(
        "INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
         VALUES(uuidv7(),$1,$2,25,0)",
    )
    .bind(payment)
    .bind(h.target)
    .execute(&h.pool)
    .await?;

    let adapter = h.effects().payments;
    let stub = RefundStub::default();
    // Maturity still gates a new refund approval.
    let mut tx = h.pool.begin().await?;
    assert!(matches!(
        adapter
            .inspect(&mut tx, &request(payment, Command::Refund))
            .await,
        Err(Error::Conflict)
    ));
    tx.rollback().await?;

    // The approval is bound to the original intent amount.
    sqlx::query("UPDATE commerce_refunds SET amount=99 WHERE operation_id=$1")
        .bind(operation)
        .execute(&h.pool)
        .await?;
    assert!(matches!(
        adapter.deliver_refund_with(&stub, &h.pool, operation).await,
        Err(Error::Conflict)
    ));
    assert!(stub.keys().is_empty());
    sqlx::query("UPDATE commerce_refunds SET amount=100 WHERE operation_id=$1")
        .bind(operation)
        .execute(&h.pool)
        .await?;

    adapter
        .deliver_refund_with(&stub, &h.pool, operation)
        .await?;
    adapter
        .deliver_refund_with(&stub, &h.pool, operation)
        .await?;
    assert_eq!(stub.keys(), vec![payment]);
    assert_eq!(refund_row(&h, operation).await.0, "done");
    assert_eq!(dispatched_audits(&h).await, 1);
    h.close().await;
    Ok(())
}

#[test]
fn pending_refund_uses_quoted_payment_method() {
    let legacy = RefundProviders {
        legacy: true,
        coin: false,
    };
    let coin = RefundProviders {
        legacy: false,
        coin: true,
    };
    let credited = json!({"coins": 5, "amount": 100});
    let payment = json!({"amount": 100});
    assert!(legacy.can_submit(&Command::Refund) && coin.can_submit(&Command::Refund));
    assert!(!legacy.can_approve(&Command::Refund, &credited));
    assert!(coin.can_approve(&Command::Refund, &credited));
    assert!(legacy.can_approve(&Command::Refund, &payment));
    assert!(!coin.can_approve(&Command::Refund, &payment));
}
