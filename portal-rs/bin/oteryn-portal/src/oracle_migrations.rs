use sqlx::{Connection, PgConnection, PgPool, migrate::Migrate};

use oteryn_db::MIGRATOR;

const LEGAL_TABLES_VERSION: i64 = 20261105220204;

enum Bootstrap {
    Pending,
    Complete,
    RequiresLegalEditions,
}

pub async fn check_signup_legal(pool: &PgPool) -> Result<(), sqlx::Error> {
    oteryn_web::register::check_live_signup(pool).await?;
    tracing::info!("signup legal editions ready in both locales");
    Ok(())
}

pub async fn run(pool: &PgPool, apply: bool) -> Result<(), Box<dyn std::error::Error>> {
    let first_install = std::env::var_os("OTERYN_ORACLE_DEPLOY_IMAGE").is_some()
        && std::env::var("OTERYN_ORACLE_FIRST_INSTALL").as_deref() == Ok("1");
    // Use the SQLx lock for both classification and application. Detaching closes
    // the session (and releases its lock) on errors or cancellation.
    let mut connection = pool.acquire().await?.detach();
    connection.lock().await?;
    match bootstrap_state(&mut connection, first_install).await? {
        Bootstrap::Pending => {
            if apply {
                // Commit the whole bootstrap together. An interruption leaves the
                // original schema and ledger available for the next attempt.
                let mut tx = connection.begin().await?;
                oteryn_db::migrate_locked(&mut tx).await?;
                tx.commit().await?;
            }
            tracing::info!("portal first-install migration eligible");
        }
        Bootstrap::Complete => {
            tracing::info!("portal first-install migration already committed");
        }
        Bootstrap::RequiresLegalEditions => {
            check_signup_legal(pool).await?;
            if apply {
                oteryn_db::migrate_locked(&mut connection).await?;
            }
        }
    }
    connection.unlock().await?;
    Ok(())
}

async fn bootstrap_state(
    connection: &mut PgConnection,
    first_install: bool,
) -> Result<Bootstrap, sqlx::Error> {
    let (isolated, has_ledger, no_legal_tables, has_legal_tables): (bool, bool, bool, bool) =
        sqlx::query_as(
            "WITH local_relations AS (
                 SELECT c.oid, c.relkind FROM pg_catalog.pg_class c
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = current_schema()
             ), ledger AS (
                 SELECT oid FROM local_relations
                 WHERE relkind = 'r' AND oid = to_regclass('_sqlx_migrations')
             )
             SELECT current_schema() IS NOT NULL AND NOT EXISTS (
                        SELECT FROM local_relations r WHERE NOT EXISTS (
                            SELECT FROM ledger l WHERE l.oid = r.oid OR EXISTS (
                                SELECT FROM pg_catalog.pg_index i
                                WHERE i.indrelid = l.oid AND i.indexrelid = r.oid
                            )
                        )
                    ) AND (to_regclass('_sqlx_migrations') IS NULL OR EXISTS (SELECT FROM ledger)),
                    EXISTS (SELECT FROM ledger),
                    to_regclass('pages') IS NULL AND to_regclass('editorial_pages') IS NULL
                        AND to_regclass('page_legal_versions') IS NULL,
                    (SELECT count(*) = 3 FROM local_relations
                     WHERE relkind = 'r' AND oid IN (to_regclass('pages'),
                         to_regclass('editorial_pages'), to_regclass('page_legal_versions')))",
        )
        .fetch_one(&mut *connection)
        .await?;
    if isolated && !has_ledger && no_legal_tables {
        return Ok(Bootstrap::Pending);
    }
    if !has_ledger || (!isolated && !first_install) {
        return Ok(Bootstrap::RequiresLegalEditions);
    }

    let applied: Vec<(i64, bool, Vec<u8>)> =
        sqlx::query_as("SELECT version, success, checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&mut *connection)
            .await?;
    let expected = MIGRATOR
        .iter()
        .filter(|m| !m.migration_type.is_down_migration());
    let count = expected.clone().count();
    let matches_prefix = applied.len() <= count
        && applied
            .iter()
            .zip(expected)
            .all(|((version, success, checksum), m)| {
                *success && *version == m.version && *checksum == *m.checksum
            });

    if matches_prefix && no_legal_tables {
        if isolated && applied.is_empty() {
            return Ok(Bootstrap::Pending);
        }
        // Recover a predecessor's committed prefix only when the deployment
        // selected first install and SQLx has never installed the legal tables.
        if first_install
            && applied
                .last()
                .is_some_and(|row| row.0 < LEGAL_TABLES_VERSION)
        {
            let has_accounts: bool =
                sqlx::query_scalar("SELECT to_regclass('accounts') IS NOT NULL")
                    .fetch_one(&mut *connection)
                    .await?;
            if !has_accounts
                || sqlx::query_scalar("SELECT NOT EXISTS (SELECT FROM accounts)")
                    .fetch_one(&mut *connection)
                    .await?
            {
                return Ok(Bootstrap::Pending);
            }
        }
    }
    if first_install
        && matches_prefix
        && applied.len() == count
        && has_legal_tables
        && sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT FROM accounts)
                AND NOT EXISTS (SELECT FROM page_legal_versions)",
        )
        .fetch_one(&mut *connection)
        .await?
    {
        // A replay is read-only, and a candidate with any pending migration
        // or evidence of a live installation must pass the bilingual gate.
        return Ok(Bootstrap::Complete);
    }
    Ok(Bootstrap::RequiresLegalEditions)
}
