// SOURCE: crates/identity/src/login_test_db.rs; isolated PostgreSQL test harness.
// Isolated PostgreSQL schema for email-change integration tests.
use sqlx::PgPool;
use uuid::Uuid;
pub struct Database {
    pub pool: PgPool,
    admin: PgPool,
    pub schema: String,
    presence: Option<(sqlx::PgConnection, sqlx::PgConnection)>,
}
impl Database {
    pub async fn open() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        Self::open_at(None).await
    }

    pub async fn before_email_retry() -> Result<Self, Box<dyn std::error::Error>> {
        Self::open_at(Some(20261203150001))
            .await?
            .ok_or_else(|| "PostgreSQL required".into())
    }

    async fn open_at(version: Option<i64>) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED email-change PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("email_change_test_{}", uuid::Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let pool = Self::connect(&schema, &admin.connect_options()).await?;
        if let Some(version) = version {
            oteryn_db::MIGRATOR.run_to(version, &pool).await?;
        } else {
            oteryn_db::migrate(&pool).await?;
        }
        Ok(Some(Self {
            pool,
            admin,
            schema,
            presence: None,
        }))
    }

    pub async fn open_ready() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Some(mut db) = Self::open().await? else {
            return Ok(None);
        };
        db.presence = Some(db.advertise_email_change().await?);
        Ok(Some(db))
    }

    pub async fn advertise_email_change(
        &self,
    ) -> Result<(sqlx::PgConnection, sqlx::PgConnection), sqlx::Error> {
        use super::readiness::{Role, advertise};

        let origin = "https://portal.example.invalid";
        Ok((
            advertise(&self.pool, Role::Web, origin).await?,
            advertise(&self.pool, Role::Worker, origin).await?,
        ))
    }

    pub async fn connect(
        schema: &str,
        options: &sqlx::postgres::PgConnectOptions,
    ) -> Result<PgPool, sqlx::Error> {
        let path = schema.to_owned();
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect_with(options.clone())
            .await
    }
    pub async fn close(self) -> Result<(), Box<dyn std::error::Error>> {
        drop(self.presence);
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }

    pub async fn restart_pool(&mut self) -> Result<(), sqlx::Error> {
        let options = self.pool.options().clone();
        let connect = self.pool.connect_options();
        self.pool.close().await;
        self.pool = options.connect_with((*connect).clone()).await?;
        Ok(())
    }
}

// Replay the persisted effects of the pre-upgrade request. In particular the
// enqueue and use times come from now(), while the proposal uses clock_timestamp().
pub async fn legacy_recovery(
    pool: &PgPool,
    old: &str,
    target: &str,
    locale: &str,
    digest: &str,
) -> Result<(Uuid, Uuid), sqlx::Error> {
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES($1,$2,'active',$3,now()) RETURNING id",
    )
    .bind(old)
    .bind(digest)
    .bind(locale)
    .fetch_one(pool)
    .await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at,used_at) VALUES($1,$2,now()-interval '10 days',now())")
        .bind(account).bind(digest).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO account_recovery_key_events(account_id,kind) VALUES($1,'used')")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE accounts SET native_security_generation=native_security_generation+1 WHERE id=$1",
    )
    .bind(account)
    .execute(&mut *tx)
    .await?;
    let proposal = sqlx::query_scalar(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
             confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until,
             created_at,updated_at)
         SELECT $1,'primary',$2,$3,sha256(uuidv7()::text::bytea),sha256(uuidv7()::text::bytea),
             true,stamp,stamp+interval '8 days',stamp+interval '30 days',stamp,stamp
         FROM (SELECT clock_timestamp() AS stamp) request RETURNING id",
    )
    .bind(account)
    .bind(old)
    .bind(target)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO account_email_change_mail(change_id,recipient,subject,body,delivered_at)
                 VALUES($1,$2,'legacy confirmation','',now()),($1,$3,'legacy revert','',now())",
    )
    .bind(proposal)
    .bind(target)
    .bind(old)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((account, proposal))
}
