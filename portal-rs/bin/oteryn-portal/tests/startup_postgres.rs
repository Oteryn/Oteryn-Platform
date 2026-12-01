//! Startup checks that need a migrated PostgreSQL fixture.

#[path = "support/startup_server.rs"]
mod server;

use futures_util::FutureExt;
use server::{PUBLIC_ORIGIN_CASES, STAFF_HOST, get, start_server};
use sqlx::{
    AssertSqlSafe, ConnectOptions, Connection, PgConnection, PgPool, postgres::PgConnectOptions,
};
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::process::{Command, Stdio};

async fn with_fixture(
    prefix: &str,
    check: impl AsyncFnOnce(&str, &PgPool) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let options: PgConnectOptions = std::env::var("PORTAL_TEST_DATABASE_URL")?.parse()?;
    // Migrations also create fixed schemas, so each test needs its own database.
    let database = format!("{prefix}_{}", uuid::Uuid::now_v7().simple());
    let fixture_url = options.clone().database(&database).to_url_lossy();
    let pool = oteryn_db::lazy_pool(fixture_url.as_str())?;
    let mut admin = PgConnection::connect_with(&options).await?;
    sqlx::query(AssertSqlSafe(format!(
        "CREATE DATABASE {database} TEMPLATE template0"
    )))
    .execute(&mut admin)
    .await?;

    let result = AssertUnwindSafe(check(fixture_url.as_str(), &pool))
        .catch_unwind()
        .await;
    pool.close().await;
    let cleanup = sqlx::query(AssertSqlSafe(format!("DROP DATABASE {database}")))
        .execute(&mut admin)
        .await
        .map(|_| ());
    match result {
        Ok(result) => result.and(cleanup.map_err(Into::into)),
        Err(panic) => resume_unwind(panic),
    }
}

#[tokio::test]
async fn serve_renders_localized_public_homes_with_postgres()
-> Result<(), Box<dyn std::error::Error>> {
    with_fixture("startup_home", async |url, pool| {
        oteryn_db::migrate(pool).await?;
        sqlx::query(
            "INSERT INTO news(slug,title,body,published_at,title_pl,body_pl,
                              translation_published_at,translation_source_updated_at)
             VALUES ('startup-fixture','Startup headline','English body',now(),
                     'Nagłówek startowy','Polska treść',now(),now())",
        )
        .execute(pool)
        .await?;

        for (panel, origin, _) in PUBLIC_ORIGIN_CASES
            .into_iter()
            .filter(|(_, _, public)| *public)
        {
            let (_server, port) = start_server(panel, STAFF_HOST, Some(origin), url)?;
            // The public root renders the home before the locale redirect.
            let response =
                get(port, STAFF_HOST, "/").ok_or_else(|| format!("no response for {origin}/"))?;
            assert!(response.starts_with("HTTP/1.1 303"), "{origin}: {response}");
            assert!(
                response.to_ascii_lowercase().contains("location: /pl/\r\n"),
                "{origin}: {response}"
            );
            for (path, lang, headline) in [
                ("/en/", "en", "Startup headline"),
                ("/pl/", "pl", "Nagłówek startowy"),
            ] {
                let response = get(port, STAFF_HOST, path).ok_or("no localized home response")?;
                assert!(
                    response.starts_with("HTTP/1.1 200"),
                    "{origin}{path}: {response}"
                );
                assert!(
                    response.contains(&format!("<html lang=\"{lang}\"")),
                    "{origin}{path}"
                );
                assert!(response.contains(headline), "{origin}{path}");
                assert!(
                    response.contains(&format!("href=\"/{lang}/news/startup-fixture\"")),
                    "{origin}{path}"
                );
                if !panel {
                    assert!(!response.contains("href=\"/admin"), "{origin}{path}");
                }
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn live_signup_preflight_requires_staged_bilingual_editions_before_migration()
-> Result<(), Box<dyn std::error::Error>> {
    with_fixture("signup_upgrade", check_signup_preflight).await
}

async fn check_signup_preflight(
    scoped_url: &str,
    pool: &PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use oteryn_db::test_support::{APPROVED_SIGNUP_EDITION, seed_signup_editions};
    use oteryn_identity::consents::DEFAULT_LEGAL_VERSION;

    let check = |command: &str, version: &str, oracle: bool| {
        let mut process = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
        process
            .arg(command)
            .env_clear()
            .env("OTERYN_ENV", "production")
            .env("OTERYN_DATABASE_URL", scoped_url)
            .env("OTERYN_TERMS_VERSION", version)
            .env("OTERYN_PRIVACY_VERSION", version)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if oracle {
            process.env("OTERYN_ORACLE_DEPLOY_IMAGE", "1");
        }
        process.status()
    };
    let upgrade = "check-signup-legal-upgrade";
    let strict = "check-signup-legal";
    assert!(check(upgrade, DEFAULT_LEGAL_VERSION, false)?.success());
    assert!(!check(strict, DEFAULT_LEGAL_VERSION, false)?.success());
    let preceding = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(
            oteryn_db::MIGRATOR
                .iter()
                .filter(|migration| migration.version < 20261122124500)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    preceding.run(pool).await?;
    let legacy = (APPROVED_SIGNUP_EDITION.0, APPROVED_SIGNUP_EDITION.1, false);
    seed_signup_editions(pool, DEFAULT_LEGAL_VERSION, legacy, legacy).await?;

    assert!(!check(strict, DEFAULT_LEGAL_VERSION, false)?.success());
    assert!(!check(upgrade, DEFAULT_LEGAL_VERSION, false)?.success());
    assert!(!check("migrate", DEFAULT_LEGAL_VERSION, true)?.success());
    let migration_applied = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=20261122124500)",
        )
        .fetch_one(pool)
    };
    assert!(!migration_applied().await?);

    let approved = "approved-fixture-v2";
    for (version, locale) in [(" ", "en"), (" ", "pl"), (approved, "en"), (approved, "pl")] {
        sqlx::query(
            "WITH staged AS (
                UPDATE editorial_pages SET legal_version=$1 WHERE locale=$2 RETURNING *
             )
             INSERT INTO page_legal_versions(page_id,locale,version,content)
             SELECT page_id,locale,legal_version,jsonb_build_object(
                 'title',title,'body',body,'effective',legal_effective_date::text,'final_approved',true)
             FROM staged",
        )
        .bind(version)
        .bind(locale)
        .execute(pool)
        .await?;
        let ready = version == approved && locale == "pl";
        assert_eq!(check(strict, version, false)?.success(), ready);
        assert_eq!(check(upgrade, version, false)?.success(), ready);
    }
    assert!(check("migrate", approved, true)?.success());
    assert!(migration_applied().await?);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM page_legal_versions WHERE version=$1")
            .bind(DEFAULT_LEGAL_VERSION)
            .fetch_one(pool)
            .await?,
        4
    );
    Ok(())
}
