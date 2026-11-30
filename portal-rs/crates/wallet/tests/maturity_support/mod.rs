use oteryn_wallet::{
    AdjustmentAudit, AdjustmentKind, AuditHook, Ledger, PurchaseCapture, PurchaseLot,
    PurchasePolicy, WalletFlags, wire::DatabasePolicy,
};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, postgres::PgPoolOptions};
use time::OffsetDateTime;
use uuid::Uuid;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub struct TopUpAudit;

impl AuditHook for TopUpAudit {
    async fn adjustment(&self, db: &mut PgConnection, event: &AdjustmentAudit) -> bool {
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,request_id,before,after)
             VALUES($1,'wallet.top_up',$2,$3,
                    jsonb_build_object('available',$4::bigint,'reserved',$5::bigint),
                    jsonb_build_object('available',$6::bigint,'reserved',$7::bigint))",
        )
        .bind(event.actor_id)
        .bind(event.account_id.to_string())
        .bind(event.operation_id)
        .bind(event.before.available)
        .bind(event.before.reserved)
        .bind(event.after.available)
        .bind(event.after.reserved)
        .execute(db)
        .await
        .is_ok()
    }
}

pub struct Database {
    pub pool: PgPool,
    admin: PgPool,
    schema: String,
}

impl Database {
    pub async fn open() -> TestResult<Self> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let admin = PgPool::connect(&url).await?;
        let version: String = sqlx::query_scalar("SHOW server_version_num")
            .fetch_one(&admin)
            .await?;
        assert_eq!(version, "180006");

        let schema = format!("maturity_acceptance_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let search_path = format!("{schema}, pg_catalog");
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(search_path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        sqlx::raw_sql(
            "CREATE TABLE acceptance_clock (ts timestamptz NOT NULL);
             INSERT INTO acceptance_clock VALUES (date_trunc('second', pg_catalog.clock_timestamp()));
             CREATE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE sql VOLATILE
             AS 'SELECT ts FROM acceptance_clock';",
        )
        .execute(&pool)
        .await?;
        Ok(Self {
            pool,
            admin,
            schema,
        })
    }

    pub async fn close(self) -> TestResult {
        self.pool.close().await;
        sqlx::query(AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        self.admin.close().await;
        Ok(())
    }

    pub async fn clock(&self) -> TestResult<OffsetDateTime> {
        Ok(sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&self.pool)
            .await?)
    }

    pub async fn set_clock(&self, time: OffsetDateTime) -> TestResult {
        sqlx::query("UPDATE acceptance_clock SET ts = $1")
            .bind(time)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn account(&self, account: Uuid) -> TestResult {
        sqlx::query(
            "INSERT INTO accounts (id,email,email_verified_at,password_hash,status,locale)
             VALUES ($1,$2,now(),'synthetic','active','en')",
        )
        .bind(account)
        .bind(format!("{account}@maturity.invalid"))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub fn wallet(&self, maturity: bool) -> Ledger<DatabasePolicy, DatabasePolicy, DatabasePolicy> {
        Ledger::new(
            self.pool.clone(),
            WalletFlags { enabled: true },
            DatabasePolicy,
            DatabasePolicy,
            DatabasePolicy,
        )
        .with_coin_maturity(maturity)
    }

    // Use the Wallet credit and maturity hooks called by the captured-purchase
    // transaction. The provider confirmation is fixture input.
    pub async fn credit_purchase(
        &self,
        account: Uuid,
        purchase: Uuid,
        purchased_at: OffsetDateTime,
        coins: i64,
        maturity: bool,
    ) -> TestResult {
        let capture = purchase.to_string();
        let operation = Uuid::now_v7();
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES ($1) ON CONFLICT DO NOTHING")
            .bind(account)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
            .bind(account)
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             VALUES ($1,$2,'fixture',$3,300,'EUR','succeeded')",
        )
        .bind(operation)
        .bind(account)
        .bind(&capture)
        .execute(&mut *tx)
        .await?;
        let lot = if maturity {
            Some(
                PurchaseLot::decide_in(
                    &mut tx,
                    account,
                    PurchaseCapture {
                        purchase_id: purchase,
                        provider: "fixture",
                        capture_id: &capture,
                        method_code: "fixture:card",
                        purchased_at,
                        sandbox: false,
                    },
                    PurchasePolicy {
                        revision: "maturity-acceptance",
                        hold_days: 30,
                        trust_age_days: 90,
                        trust_purchases: 3,
                        trusted_at_quote: false,
                        method_allows_trust: true,
                    },
                )
                .await?,
            )
        } else {
            None
        };
        Ledger::new(
            self.pool.clone(),
            WalletFlags { enabled: true },
            DatabasePolicy,
            DatabasePolicy,
            TopUpAudit,
        )
        .with_coin_maturity(maturity)
        .with_adjustment_kind(AdjustmentKind::TopUp)
        .adjust_in(
            &mut tx,
            operation,
            account,
            coins,
            account,
            &format!("wallet-top-up:{operation}"),
        )
        .await?;
        if let Some(lot) = lot {
            lot.record_in(&mut tx, operation).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
