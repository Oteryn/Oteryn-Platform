#[path = "../../../test-support/clock.rs"]
mod test_clock;

use oteryn_db::test_support::{create_fixture_schema, drop_fixture_schema, global_lock_guard};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{ffi::OsStr, path::Path, process::Command};
use time::{Duration, macros::datetime};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn publish(file: &Path, actor: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
    command
        .args(["admin-cli", "puzzles", "publish"])
        .arg(file)
        .arg("--actor")
        .arg(actor)
        .env_clear()
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_DAILY_PUZZLES_ENABLED", "true");
    command
}

#[test]
fn puzzles_publish_respects_explicit_legacy_world_disable() -> TestResult {
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    for legacy in [
        OsStr::new("0"),
        #[cfg(unix)]
        OsStr::from_bytes(b"\xff"),
    ] {
        let output = publish(Path::new("unused.json"), Uuid::now_v7().to_string())
            .env("OTERYN_WORLD_ENABLED", "true")
            .env("PORTAL_WORLD_ENABLED", legacy)
            .output()?;
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stderr)?,
            json!({"error": "Disabled"})
        );
    }
    Ok(())
}

#[tokio::test]
async fn postgres_puzzles_publish_accepts_legacy_world_flag_for_operator() -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = global_lock_guard().await?;
    let root = oteryn_db::lazy_pool(&url)?;
    let schema = format!("puzzles_cli_{}", Uuid::now_v7().simple());
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped_url = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let pool = oteryn_db::lazy_pool(&scoped_url)?;
    create_fixture_schema(&root, &schema).await?;

    let operator = Uuid::now_v7();
    let unprivileged = Uuid::now_v7();
    let version = Uuid::now_v7();
    let id = Uuid::now_v7();
    let result = async {
        oteryn_db::migrate(&pool).await?;
        sqlx::query(
            "INSERT INTO accounts (id,email,password_hash,status,email_verified_at,locale) VALUES
             ($1,'operator@example.invalid','unused','active',now(),'en'),
             ($2,'reader@example.invalid','unused','active',now(),'en')",
        )
        .bind(operator)
        .bind(unprivileged)
        .execute(&pool)
        .await?;
        sqlx::query("INSERT INTO account_roles (account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
            .bind(operator)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO world_versions (id,source_commit,status) VALUES ($1,repeat('a',40),'ready')")
            .bind(version)
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
            .bind(version)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO world_entities (version_id,kind,key,data,publishable) VALUES ($1,'Creature','fox','{}',true),($1,'Creature','wolf','{}',true)")
            .bind(version)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO world_visibility (kind,key,allowed) VALUES ('Creature','fox',true),('Creature','wolf',true)")
            .execute(&pool)
            .await?;
        let day: String = sqlx::query_scalar("SELECT ((now() AT TIME ZONE 'UTC')::date + 1)::text")
            .fetch_one(&pool)
            .await?;
        let document = json!({
            "publication_id": id,
            "day": day,
            "puzzles": [{"definition": {
                "kind": "quiz",
                "world_version": version,
                "question": {"pl": "Które zwierzę?", "en": "Which animal?"},
                "clue": {"pl": "Ma spiczaste uszy.", "en": "It has pointed ears."},
                "choices": [
                    {"label": {"pl": "Lis", "en": "Fox"}, "source": {"kind": "Creature", "key": "fox"}},
                    {"label": {"pl": "Wilk", "en": "Wolf"}, "source": {"kind": "Creature", "key": "wolf"}}
                ],
                "correct_choice": 0
            }}]
        });
        let dir = tempfile::tempdir()?;
        #[cfg(not(unix))]
        let file = dir.path().join("publication.json");
        #[cfg(unix)]
        let file = {
            use std::os::unix::ffi::OsStrExt;

            let native_dir = dir.path().join(OsStr::from_bytes(b"day-\xff"));
            std::fs::create_dir(&native_dir)?;
            native_dir.join(OsStr::from_bytes(b"publication-\xfe.json"))
        };
        std::fs::write(&file, serde_json::to_vec(&document)?)?;

        let run = |actor: &OsStr| {
            publish(&file, actor)
                .env("OTERYN_DATABASE_URL", &scoped_url)
                .env("PORTAL_WORLD_ENABLED", "1")
                .output()
        };
        let operator_arg = operator.to_string();
        let operator_arg = OsStr::new(&operator_arg);
        let denied = run(OsStr::new(&unprivileged.to_string()))?;
        let published = run(operator_arg)?;
        assert!(
            published.status.success(),
            "{}",
            String::from_utf8_lossy(&published.stderr)
        );
        let replay = run(operator_arg)?;
        assert_eq!(replay.status.code(), Some(0));
        assert_eq!(
            serde_json::from_slice::<Value>(&replay.stdout)?,
            json!({"publicationId": id, "replayed": true})
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;

            let invalid_actor = run(OsStr::from_bytes(b"actor-\xff"))?;
            assert_eq!(invalid_actor.status.code(), Some(2));
            assert_eq!(
                serde_json::from_slice::<Value>(&invalid_actor.stderr)?,
                json!({"error": "Denied"})
            );
        }
        std::fs::write(&file, b"bad document")?;
        let invalid_document = run(operator_arg)?;
        assert_eq!(invalid_document.status.code(), Some(2));
        assert_eq!(
            serde_json::from_slice::<Value>(&invalid_document.stderr)?,
            json!({"error": "InvalidDocument"})
        );
        let saved: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM puzzles_daily WHERE publication_id=$1 AND kind='quiz')")
            .bind(id)
            .fetch_one(&pool)
            .await?;
        let audited: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1 AND actor=$2 AND action='puzzles.publish')")
            .bind(id)
            .bind(operator)
            .fetch_one(&pool)
            .await?;
        assert_eq!(publication_counts(&pool).await?, (1, 1, 1));
        Ok::<_, Box<dyn std::error::Error>>((denied, published, saved, audited))
    }
    .await;
    pool.close().await;
    drop_fixture_schema(&root, &schema).await?;

    let (denied, published, saved, audited) = result?;
    assert_eq!(
        serde_json::from_slice::<Value>(&published.stdout)?,
        json!({"publicationId": id, "replayed": false})
    );
    assert_eq!(denied.status.code(), Some(2));
    assert!(denied.stdout.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&denied.stderr)?,
        json!({"error": "Denied"})
    );
    assert!(saved);
    assert!(audited);
    Ok(())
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

    let run = || {
        publish(&file, actor.to_string())
            .env("OTERYN_DATABASE_URL", url)
            .env("OTERYN_WORLD_ENABLED", "true")
            .output()
    };
    let late = run()?;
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
    let on_time = run()?;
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
    let replay = run()?;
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
