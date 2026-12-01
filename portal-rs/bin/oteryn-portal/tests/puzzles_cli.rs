use oteryn_db::test_support::{create_fixture_schema, drop_fixture_schema, global_lock_guard};
use serde_json::{Value, json};
use std::{error::Error, path::Path, process::Command};
use uuid::Uuid;

fn publish(file: &Path, actor: Uuid) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
    command
        .args(["admin-cli", "puzzles", "publish"])
        .arg(file)
        .arg("--actor")
        .arg(actor.to_string())
        .env_clear()
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_DAILY_PUZZLES_ENABLED", "true");
    command
}

#[test]
fn puzzles_publish_respects_explicit_legacy_world_disable() -> Result<(), Box<dyn Error>> {
    let output = publish(Path::new("unused.json"), Uuid::now_v7())
        .env("OTERYN_WORLD_ENABLED", "true")
        .env("PORTAL_WORLD_ENABLED", "0")
        .output()?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stderr)?,
        json!({"error": "Disabled"})
    );
    Ok(())
}

#[tokio::test]
async fn postgres_puzzles_publish_accepts_legacy_world_flag_for_operator()
-> Result<(), Box<dyn Error>> {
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
        let file = dir.path().join("publication.json");
        std::fs::write(&file, serde_json::to_vec(&document)?)?;

        let run = |actor| {
            publish(&file, actor)
                .env("OTERYN_DATABASE_URL", &scoped_url)
                .env("PORTAL_WORLD_ENABLED", "1")
                .output()
        };
        let denied = run(unprivileged)?;
        let published = run(operator)?;
        let saved: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM puzzles_daily WHERE publication_id=$1 AND kind='quiz')")
            .bind(id)
            .fetch_one(&pool)
            .await?;
        let audited: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1 AND actor=$2 AND action='puzzles.publish')")
            .bind(id)
            .bind(operator)
            .fetch_one(&pool)
            .await?;
        Ok::<_, Box<dyn Error>>((denied, published, saved, audited))
    }
    .await;
    pool.close().await;
    drop_fixture_schema(&root, &schema).await?;

    let (denied, published, saved, audited) = result?;
    assert!(
        published.status.success(),
        "{}",
        String::from_utf8_lossy(&published.stderr)
    );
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
