//! PostgreSQL pool and migrations for the Oteryn portal.

use sqlx::{
    Connection, PgConnection, Postgres,
    migrate::Migrate,
    pool::PoolConnection,
    postgres::{PgConnectOptions, PgPool, PgPoolOptions},
};

/// Embedded migrations from `portal-rs/migrations`.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// Creates a lazily connecting pool, so the web process starts without a reachable database.
pub fn lazy_pool(database_url: &str) -> Result<PgPool, sqlx::Error> {
    let options: PgConnectOptions = database_url.parse()?;
    let hold_hours = std::env::var("OTERYN_WALLET_SENSITIVE_HOLD_HOURS")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(24);
    Ok(PgPoolOptions::new().max_connections(16).connect_lazy_with(
        options.options([("oteryn.wallet_sensitive_hold_hours", hold_hours.to_string())]),
    ))
}

/// Applies pending migrations.
pub async fn migrate(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    let mut session = MigrationSession {
        connection: pool.acquire().await?,
        unlocked: false,
    };
    session.connection.lock().await?;
    migrate_locked(&mut session.connection).await?;
    session.connection.unlock().await?;
    session.unlocked = true;
    Ok(())
}

struct MigrationSession {
    connection: PoolConnection<Postgres>,
    unlocked: bool,
}

impl Drop for MigrationSession {
    fn drop(&mut self) {
        // Preserve the connection's settings on success. A failed or canceled
        // migration may still hold the advisory lock and must close the session.
        if !self.unlocked {
            self.connection.close_on_drop();
        }
    }
}

async fn migrate_locked(connection: &mut PgConnection) -> Result<(), sqlx::migrate::MigrateError> {
    let offers_exist: bool = sqlx::query_scalar("SELECT to_regclass('store_offers') IS NOT NULL")
        .fetch_one(&mut *connection)
        .await?;
    let legacy_version = if offers_exist {
        sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT FROM _sqlx_migrations WHERE version=20261112100004)",
        )
        .fetch_one(&mut *connection)
        .await?
    } else {
        false
    };
    if legacy_version {
        let mut tx = connection.begin().await?;
        // Prevent catalogue activation or insertion while historical rows are staged.
        sqlx::query("LOCK TABLE store_active_catalog, store_offers IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        let legacy: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM store_offers WHERE currency <> 'COINS')",
        )
        .fetch_one(&mut *tx)
        .await?;
        if legacy {
            sqlx::raw_sql(include_str!("store_catalog_upgrade.sql"))
                .execute(&mut *tx)
                .await?;
            MIGRATOR.run_direct(None, &mut *tx, false).await?;
            tx.commit().await?;
            return Ok(());
        }
        tx.rollback().await?;
    }
    MIGRATOR.run_direct(None, connection, false).await
}

/// Readiness probe: one round trip to PostgreSQL.
pub async fn ping(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1").execute(pool).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_embedded_in_order() {
        let versions: Vec<i64> = MIGRATOR.iter().map(|m| m.version).collect();
        let mut sorted = versions.clone();
        sorted.sort_unstable();
        assert!(!versions.is_empty());
        assert_eq!(versions, sorted);
    }
}

pub mod outbox;

pub mod retry;

pub mod transaction;

/// Establish the shared three-second transaction-wide mutation lock deadline.
/// Transaction-local `oteryn.mutation_lock_cap_ms` and
/// `oteryn.mutation_statement_cap_ms` can retain stricter caller limits.
pub async fn mutation_budget(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT set_config('oteryn.mutation_deadline', coalesce(nullif(current_setting('oteryn.mutation_deadline',true),''),(extract(epoch FROM clock_timestamp())+3)::text),true)")
        .execute(&mut *connection).await?;
    sqlx::query(
        "SELECT set_config('lock_timeout',
                    greatest(1, least(remaining, nullif(current_setting('oteryn.mutation_lock_cap_ms',true),'')::bigint))::text || 'ms',true),
                set_config('statement_timeout',
                    greatest(1, least(remaining, nullif(current_setting('oteryn.mutation_statement_cap_ms',true),'')::bigint))::text || 'ms',true)
         FROM (SELECT greatest(1,ceil((current_setting('oteryn.mutation_deadline')::numeric
                     -extract(epoch FROM clock_timestamp()))*1000))::bigint AS remaining) budget",
    )
        .execute(connection).await?;
    Ok(())
}

/// Revalidate a browser session after locking its account. Hold the session
/// lock through commit so revocation and the authorized write serialize.
pub async fn live_browser_session(
    connection: &mut PgConnection,
    account: sqlx::types::Uuid,
    hash: &[u8],
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "WITH locked AS MATERIALIZED (
             SELECT account_id, authorization_generation, idle_expires_at, absolute_expires_at
             FROM web_sessions WHERE id_hash=$1 FOR SHARE
         )
         SELECT EXISTS(SELECT 1 FROM locked s JOIN accounts a ON a.id=$2
             WHERE s.account_id=a.id AND s.authorization_generation=a.native_security_generation
             AND s.idle_expires_at>clock_timestamp()
             AND s.absolute_expires_at>clock_timestamp())",
    )
    .bind(hash)
    .bind(account)
    .fetch_one(connection)
    .await
}

/// Isolation for database-wide advisory locks in schema-based PostgreSQL tests.
#[cfg(feature = "test-support")]
pub mod test_support;

pub mod ingest_budget;

/// The caller holds the RBAC writer fence after locking the affected accounts.
/// Every protected membership being removed needs an eligible survivor.
pub async fn protected_role_survives(
    connection: &mut PgConnection,
    account: sqlx::types::Uuid,
    role: Option<sqlx::types::Uuid>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT NOT EXISTS (
            SELECT 1 FROM account_roles mine JOIN roles r ON r.id=mine.role_id
            WHERE mine.account_id=$1 AND ($2::uuid IS NULL OR r.id=$2)
              AND r.key IN ('owner','platform_admin')
              AND NOT EXISTS (
                SELECT 1 FROM account_roles other JOIN accounts a ON a.id=other.account_id
                WHERE other.role_id=r.id AND a.id<>$1
                  AND a.status='active' AND a.email_verified_at IS NOT NULL
                  AND NOT EXISTS (
                    SELECT 1 FROM account_terminations t
                    WHERE t.account_id=a.id AND t.cancelled_at IS NULL AND t.finalized_at IS NULL
                  )
              )
        )",
    )
    .bind(account)
    .bind(role)
    .fetch_one(connection)
    .await
}

#[cfg(test)]
mod store_catalog_upgrade_tests {
    use super::*;
    use sqlx::AssertSqlSafe;

    #[tokio::test]
    async fn postgres_migrate_preserves_legacy_store_catalog_and_enforces_active_currency()
    -> Result<(), Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            return Ok(());
        };
        let root = PgPool::connect(&url).await?;
        let schema: String =
            sqlx::query_scalar("SELECT 'store_upgrade_'||replace(uuidv7()::text,'-','')")
                .fetch_one(&root)
                .await?;
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let search = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |db, _| {
                let search = search.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(search)
                        .execute(db)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        MIGRATOR.run_to(20261112090003, &pool).await?;
        sqlx::raw_sql(
            "INSERT INTO store_price_list_imports(catalog_revision,canonical_bytes,imported_by)
             VALUES(repeat('a',64),'legacy document',uuidv7()),(repeat('b',64),'current document',uuidv7());
             INSERT INTO store_offers(catalog_revision,offer_key,currency,unit_price,max_quantity,purchasable,canonical_bytes)
             VALUES(repeat('a',64),'legacy','TRANSFERABLE_COINS',25,1,true,'legacy offer'),
                   (repeat('b',64),'current','COINS',25,1,true,'current offer');
             UPDATE store_active_catalog SET catalog_revision=repeat('a',64), activated_by=uuidv7();",
        ).execute(&pool).await?;
        migrate(&pool).await?;
        migrate(&pool).await?;
        let history: (String, Vec<u8>, Vec<u8>) = sqlx::query_as(
            "SELECT currency,o.canonical_bytes,i.canonical_bytes
             FROM store_offers o JOIN store_price_list_imports i USING(catalog_revision)
             WHERE offer_key='legacy'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            history,
            (
                "TRANSFERABLE_COINS".into(),
                b"legacy offer".to_vec(),
                b"legacy document".to_vec()
            )
        );
        let active: Option<String> =
            sqlx::query_scalar("SELECT catalog_revision FROM store_active_catalog")
                .fetch_one(&pool)
                .await?;
        assert_eq!(active, None);
        assert!(
            sqlx::query("UPDATE store_active_catalog SET catalog_revision=repeat('a',64)")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(sqlx::query("INSERT INTO store_offers(catalog_revision,offer_key,currency,unit_price,max_quantity,purchasable,canonical_bytes)
            VALUES(repeat('b',64),'invalid','TRANSFERABLE_COINS',25,1,true,'invalid')")
            .execute(&pool).await.is_err());
        sqlx::query("UPDATE store_active_catalog SET catalog_revision=repeat('b',64)")
            .execute(&pool)
            .await?;
        pool.close().await;
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        Ok(())
    }
}
