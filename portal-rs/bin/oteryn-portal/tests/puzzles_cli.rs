#[path = "../../../test-support/clock.rs"]
mod test_clock;

use oteryn_db::test_support::{create_fixture_schema, drop_fixture_schema, global_lock_guard};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    path::Path,
    process::{Command, Output},
};
use time::{Duration, macros::datetime};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn publish(url: &str, file: &Path, actor: Uuid) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
        .args(["admin-cli", "puzzles", "publish"])
        .arg(file)
        .arg("--actor")
        .arg(actor.to_string())
        .env_clear()
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_DATABASE_URL", url)
        .env("OTERYN_DAILY_PUZZLES_ENABLED", "true")
        .env("OTERYN_WORLD_ENABLED", "true")
        .output()
}

async fn publication_counts(pool: &PgPool) -> Result<(i64, i64, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM puzzles_publications),
                (SELECT count(*) FROM puzzles_daily),
                (SELECT count(*) FROM audit_log WHERE action='puzzles.publish')",
    )
    .fetch_one(pool)
    .await
}

#[tokio::test]
async fn postgres_puzzles_cli_rolls_back_first_publication_at_utc_midnight() -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = global_lock_guard().await?;
    let root = oteryn_db::lazy_pool(&url)?;
    let schema = format!("puzzles_cli_{}", Uuid::now_v7().simple());
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped_url = format!(
        "{url}{separator}options=-csearch_path%3D{schema}%2Cpg_catalog%20-cTimeZone%3DAmerica%2FLos_Angeles"
    );
    let pool = oteryn_db::lazy_pool(&scoped_url)?;
    create_fixture_schema(&root, &schema).await?;
    let result = check_publication(&pool, &scoped_url).await;
    pool.close().await;
    drop_fixture_schema(&root, &schema).await?;
    result
}

async fn check_publication(pool: &PgPool, url: &str) -> TestResult {
    oteryn_db::migrate(pool).await?;
    let before_midnight = datetime!(2026-09-21 23:59:59 UTC);
    test_clock::install(pool, before_midnight).await?;

    let (actor, version): (Uuid, Uuid) = sqlx::query_as(
        "WITH operator AS (
             INSERT INTO accounts (id,email,password_hash,status,email_verified_at,locale)
             VALUES (uuidv7(),'publisher@example.invalid','unused','active',now(),'en') RETURNING id
         ), grant_role AS (
             INSERT INTO account_roles (account_id,role_id)
             SELECT operator.id,roles.id FROM operator CROSS JOIN roles
             WHERE key='platform_admin' AND built_in
         ), catalogue AS (
             INSERT INTO world_versions (id,source_commit,status)
             VALUES (uuidv7(),repeat('a',40),'ready') RETURNING id
         )
         SELECT operator.id,catalogue.id FROM operator CROSS JOIN catalogue",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(version)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO world_entities (version_id,kind,key,data,publishable)
         VALUES ($1,'synthetic-creature','fox','{}',true), ($1,'synthetic-creature','wolf','{}',true)",
    )
    .bind(version)
    .execute(pool)
    .await?;
    sqlx::raw_sql(
        "INSERT INTO world_visibility (kind,key,allowed)
         VALUES ('synthetic-creature','fox',true), ('synthetic-creature','wolf',true);
         CREATE SEQUENCE publication_audit_attempt;
         CREATE FUNCTION advance_clock_on_publication_audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             UPDATE audit_test_clock SET instant=instant+interval '1 second';
             PERFORM nextval('publication_audit_attempt');
             RETURN NEW;
         END;
         $$;
         CREATE TRIGGER advance_clock_on_publication_audit AFTER INSERT ON audit_log
         FOR EACH ROW WHEN (NEW.action='puzzles.publish')
         EXECUTE FUNCTION advance_clock_on_publication_audit();",
    )
    .execute(pool)
    .await?;
    let publication_id = Uuid::now_v7();
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("publication.json");
    std::fs::write(
        &file,
        serde_json::to_vec(&json!({
            "publication_id": publication_id,
            "day": before_midnight.date().to_string(),
            "puzzles": [{"definition": {
                "kind": "quiz",
                "world_version": version,
                "question": {"pl": "Które zwierzę ma spiczaste uszy?", "en": "Which animal has pointed ears?"},
                "clue": {"pl": "Poszukaj małego leśnego zwierzęcia.", "en": "Look for a small woodland animal."},
                "choices": [
                    {"label": {"pl": "Lis", "en": "Fox"}, "source": {"kind": "synthetic-creature", "key": "fox"}},
                    {"label": {"pl": "Wilk", "en": "Wolf"}, "source": {"kind": "synthetic-creature", "key": "wolf"}}
                ],
                "correct_choice": 0
            }}]
        }))?,
    )?;

    let late = publish(url, &file, actor)?;
    // The sequence records the audit insert even when the publication rolls back.
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT is_called FROM publication_audit_attempt")
            .fetch_one(pool)
            .await?
    );
    assert_eq!(
        late.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&late.stdout)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&late.stderr)?,
        json!({"error": "Database"})
    );
    assert!(late.stdout.is_empty());
    assert_eq!(publication_counts(pool).await?, (0, 0, 0));

    sqlx::query("DROP TRIGGER advance_clock_on_publication_audit ON audit_log")
        .execute(pool)
        .await?;
    let on_time = publish(url, &file, actor)?;
    assert!(
        on_time.status.success(),
        "{}",
        String::from_utf8_lossy(&on_time.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&on_time.stdout)?,
        json!({"publicationId": publication_id, "replayed": false})
    );
    assert_eq!(publication_counts(pool).await?, (1, 1, 1));

    test_clock::set(pool, before_midnight + Duration::SECOND).await?;
    let replay = publish(url, &file, actor)?;
    assert!(
        replay.status.success(),
        "{}",
        String::from_utf8_lossy(&replay.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&replay.stdout)?,
        json!({"publicationId": publication_id, "replayed": true})
    );
    assert_eq!(publication_counts(pool).await?, (1, 1, 1));
    Ok(())
}
