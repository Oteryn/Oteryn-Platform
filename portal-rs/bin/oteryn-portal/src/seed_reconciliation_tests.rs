use super::*;
use crate::bootstrap_intent as operator;
use std::{future::Future, time::Duration};

type ConcurrentResults<A, B> = Result<(A, B), Box<dyn std::error::Error>>;

/// Pause the first command after its write but before commit, then start the
/// second command and confirm that it is waiting on the first in PostgreSQL.
async fn overlap<A, B>(
    db: &Database,
    table: &'static str,
    event: &'static str,
    condition: &'static str,
    first: impl Future<Output = A>,
    second: impl Future<Output = B>,
) -> ConcurrentResults<A, B> {
    sqlx::query(
        "CREATE OR REPLACE FUNCTION hold_seed_write() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_advisory_xact_lock(TG_RELID::bigint);
             RETURN NEW;
         END $$",
    )
    .execute(&db.pool)
    .await?;
    sqlx::query(AssertSqlSafe(format!(
        "CREATE TRIGGER hold_seed_write AFTER {event} ON {table}
         FOR EACH ROW {condition} EXECUTE FUNCTION hold_seed_write()"
    )))
    .execute(&db.pool)
    .await?;
    let mut gate = db.pool.begin().await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1::regclass::oid::bigint)")
        .bind(table)
        .execute(&mut *gate)
        .await?;

    let (a, b) = tokio::join!(first, async {
        let first_pid = wait_for_blocked_backend(&db.admin, gate_pid).await?;
        let (result, released) = tokio::join!(second, async {
            wait_for_blocked_backend(&db.admin, first_pid).await?;
            gate.rollback().await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        });
        released?;
        Ok::<_, Box<dyn std::error::Error>>(result)
    });
    let b = b?;
    sqlx::query(AssertSqlSafe(format!(
        "DROP TRIGGER hold_seed_write ON {table}"
    )))
    .execute(&db.pool)
    .await?;
    Ok((a, b))
}

async fn wait_for_blocked_backend(
    pool: &PgPool,
    blocker: i32,
) -> Result<i32, Box<dyn std::error::Error>> {
    Ok(tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let pid = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity
                 WHERE wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_optional(pool)
            .await?;
            if let Some(pid) = pid {
                return Ok::<i32, sqlx::Error>(pid);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await??)
}

#[tokio::test]
async fn overlapping_account_seeds_reconcile_under_snapshot_isolation() -> TestResult {
    for (isolation, locale, role) in [
        ("repeatable read", "pl", "support"),
        ("serializable", "en", "game_master_senior"),
    ] {
        let Some(db) = Database::with_isolation(Some(isolation)).await? else {
            return Ok(());
        };
        let input = json!({
            "email": "fixture@staging.invalid", "password": PASSWORD, "locale": locale, "role": role
        });
        let mut replay = input.clone();
        replay["email"] = json!("Fixture@STAGING.invalid");
        let (a, b) = overlap(
            &db,
            "accounts",
            "INSERT",
            "",
            db.seed("account", input.clone()),
            db.seed("account", replay),
        )
        .await?;
        let first = a?;
        assert_eq!(first, b?);
        assert_eq!(db.seed("account", input.clone()).await?, first);

        // Role insertion is committed with the account, and replay cannot add a different role.
        let roles: Vec<(String, String)> = sqlx::query_as(
            "SELECT a.locale, r.key FROM accounts a
             JOIN account_roles ar ON ar.account_id=a.id JOIN roles r ON r.id=ar.role_id",
        )
        .fetch_all(&db.pool)
        .await?;
        assert_eq!(roles, [(locale.to_owned(), role.to_owned())]);
        input_role_conflicts(&db, input).await?;
        assert_eq!(db.count("SELECT count(*) FROM accounts").await?, 1);
        assert_eq!(db.count("SELECT count(*) FROM account_roles").await?, 1);
        db.close().await?;
    }
    Ok(())
}

async fn input_role_conflicts(db: &Database, mut input: Value) -> TestResult {
    input["role"] = json!("platform_admin");
    assert!(is_conflict(db.seed("account", input.clone()).await));
    input["email"] = json!("rollback@staging.invalid");
    input["role"] = json!("unknown-role");
    assert!(is_bad(db.seed("account", input).await));
    Ok(())
}

#[tokio::test]
async fn explicit_account_locale_conflicts_on_overlap_and_replay() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    for (winning, losing) in [("en", "pl"), ("pl", "en")] {
        let input = json!({
            "email": format!("{winning}@example.invalid"), "accountId": Uuid::now_v7(),
            "password": PASSWORD, "locale": winning
        });
        let mut replay = input.clone();
        replay["locale"] = json!(losing);
        let (a, b) = overlap(
            &db,
            "accounts",
            "INSERT",
            "",
            db.seed("account", input.clone()),
            db.seed("account", replay.clone()),
        )
        .await?;
        let expected = Err(SeedError::Conflict("account locale differs".into()));
        let first = a?;
        assert_eq!(b, expected);
        assert_eq!(db.seed("account", replay.clone()).await, expected);
        replay["locale"] = json!("invalid");
        assert!(is_bad(db.seed("account", replay.clone()).await));
        replay.as_object_mut().unwrap().remove("locale");
        assert_eq!(db.seed("account", replay).await?, first);
        let stored: String = sqlx::query_scalar("SELECT locale FROM accounts WHERE email=$1")
            .bind(input["email"].as_str())
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(stored, winning);
    }
    db.close().await
}

#[tokio::test]
async fn overlapping_world_seeds_reconcile_under_snapshot_isolation() -> TestResult {
    let Some(db) = Database::with_isolation(Some("repeatable read")).await? else {
        return Ok(());
    };
    let input = json!({"worldId": WORLD, "name": "Entry", "region": "local"});
    let (a, b) = overlap(
        &db,
        "world_status",
        "INSERT",
        "",
        db.seed("world", input.clone()),
        db.seed("world", input.clone()),
    )
    .await?;
    assert_eq!(a?, b?);
    let stored: Vec<(String, String)> = sqlx::query_as("SELECT name, location FROM world_status")
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(stored, [("Entry".into(), "local".into())]);
    assert!(is_bad(
        db.seed("world", json!({"worldId": WORLD, "name": "Bad\nname"}))
            .await
    ));
    assert_eq!(db.seed("world", input).await?["name"], "Entry");
    db.close().await
}

#[tokio::test]
async fn overlapping_channel_seeds_reconcile_under_snapshot_isolation() -> TestResult {
    let Some(db) = Database::with_isolation(Some("serializable")).await? else {
        return Ok(());
    };
    db.seed("world", json!({"worldId": WORLD, "name": "Entry"}))
        .await?;
    let input = json!({"worldId": WORLD, "channelId": CHANNEL});
    let (a, b) = overlap(
        &db,
        "game_channels",
        "INSERT",
        "",
        db.seed("channel", input.clone()),
        db.seed("channel", input.clone()),
    )
    .await?;
    let first = a?;
    assert_eq!(first, b?);
    assert_eq!(db.seed("channel", input).await?, first);
    assert_eq!(
        db.count("SELECT count(*) FROM game_channels WHERE NOT native_login_enabled")
            .await?,
        1
    );
    assert!(is_bad(
        db.seed("channel", json!({"worldId": WORLD, "channelId": WORLD}))
            .await
    ));
    db.close().await
}

#[tokio::test]
async fn overlapping_directory_seeds_reconcile_under_snapshot_isolation() -> TestResult {
    let Some(db) = Database::with_isolation(Some("repeatable read")).await? else {
        return Ok(());
    };
    db.seed("world", json!({"worldId": WORLD, "name": "Entry"}))
        .await?;
    db.seed("channel", json!({"worldId": WORLD, "channelId": CHANNEL}))
        .await?;
    for input in [
        json!({"worldId": WORLD, "channelId": CHANNEL, "name": "Entry", "pvpType": "OPEN_PVP", "region": "EU"}),
        json!({"worldId": WORLD, "channelId": CHANNEL, "name": null, "pvpType": null, "region": null}),
    ] {
        let revisions_before = db
            .count("SELECT revision FROM client_directory_epoch WHERE id=1")
            .await?;
        let (a, b) = overlap(
            &db,
            "game_channels",
            "UPDATE",
            "",
            db.seed("channel-directory", input.clone()),
            db.seed("channel-directory", input.clone()),
        )
        .await?;
        assert_eq!(a?, b?);
        assert_eq!(
            db.seed("channel-directory", input.clone()).await?["name"],
            input["name"]
        );
        assert_eq!(
            db.count("SELECT revision FROM client_directory_epoch WHERE id=1")
                .await?,
            revisions_before + 1
        );
        let stored: Value = sqlx::query_scalar(
            "SELECT jsonb_build_array(directory_name,directory_pvp_type,directory_region) FROM game_channels",
        )
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(
            stored,
            json!([input["name"], input["pvpType"], input["region"]])
        );
    }
    assert!(is_bad(
        db.seed(
            "channel-directory",
            json!({"worldId": WORLD, "channelId": CHANNEL, "name": null})
        )
        .await
    ));
    db.close().await
}

#[tokio::test]
async fn overlapping_native_client_seeds_reconcile_under_snapshot_isolation() -> TestResult {
    let Some(db) = Database::with_isolation(Some("serializable")).await? else {
        return Ok(());
    };
    let input = json!({"clientId": Uuid::now_v7()});
    let (a, b) = overlap(
        &db,
        "oauth_native_clients",
        "INSERT",
        "",
        db.seed("oauth-native-client", input.clone()),
        db.seed("oauth-native-client", input.clone()),
    )
    .await?;
    let first = a?;
    assert_eq!(first, b?);
    assert_eq!(db.seed("oauth-native-client", input.clone()).await?, first);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM oauth_native_clients
         WHERE client_id=$1 AND enabled AND first_party AND public_client AND native_ticket",
    )
    .bind(Uuid::parse_str(input["clientId"].as_str().unwrap())?)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(count, 1);
    assert!(is_bad(
        db.seed("oauth-native-client", json!({"clientId": "invalid"}))
            .await
    ));
    db.close().await
}

fn bootstrap_request(account_id: &str) -> Value {
    json!({
        "accountId": account_id, "operationId": Uuid::now_v7(), "targetWorldId": WORLD,
        "requestedName": "Aldric Vale", "requestedSex": "Female", "requestedVocation": "Druid",
        "profileRevision": "profile:1", "rulesetRevision": "ruleset:1",
        "contentRevision": "content:1", "starterTemplateRevision": "starter:1",
    })
}

#[tokio::test]
async fn overlapping_bootstrap_seeds_reconcile_under_snapshot_isolation() -> TestResult {
    let Some(db) = Database::with_isolation(Some("serializable")).await? else {
        return Ok(());
    };
    let player = account(&db, "bootstrap-race@example.invalid").await?;
    let input = bootstrap_request(&player);
    let (a, b) = overlap(
        &db,
        "character_bootstrap_intents",
        "INSERT",
        "",
        db.seed("bootstrap-intent", input.clone()),
        db.seed("bootstrap-intent", input.clone()),
    )
    .await?;
    let first = a?;
    assert_eq!(first, b?);
    assert_eq!(db.seed("bootstrap-intent", input.clone()).await?, first);
    let mut changed = input;
    changed["requestedVocation"] = json!("Monk");
    assert!(is_conflict(db.seed("bootstrap-intent", changed).await));
    assert_eq!(
        db.count("SELECT count(*) FROM character_bootstrap_intents")
            .await?,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM audit_log WHERE action='character.bootstrap_intent.issued'")
            .await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn overlapping_operator_bootstrap_issues_one_audited_intent() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::with_isolation(Some("repeatable read")).await? else {
        return Ok(());
    };
    let player = account(&db, "operator-subject@example.invalid").await?;
    let staff = db
        .seed("account", json!({
            "email": "operator@staging.invalid", "password": PASSWORD, "role": "game_master_senior"
        }))
        .await?;
    let staff = staff["accountId"].as_str().unwrap();
    // Establish an existing authority row; the contenders then race its row lock.
    db.seed("bootstrap-intent", bootstrap_request(&player))
        .await?;
    let mut input = bootstrap_request(&player);
    input.as_object_mut().unwrap().remove("accountId");
    input["identityId"] = json!(player);
    let raw = input.to_string();
    let enabled = operator::Settings::from_values(Some("true"), Some("60"));
    let disabled = operator::Settings::from_values(None, Some("60"));
    assert!(matches!(
        operator::execute(&db.pool, disabled, Some(staff), raw.as_bytes()).await,
        Err(operator::CliError::Unavailable(_))
    ));
    assert!(matches!(
        operator::execute(&db.pool, enabled, Some(&player), raw.as_bytes()).await,
        Err(operator::CliError::BadInput(_))
    ));
    let (a, b) = overlap(
        &db,
        "character_bootstrap_intents",
        "INSERT",
        "",
        operator::execute(&db.pool, enabled, Some(staff), raw.as_bytes()),
        operator::execute(&db.pool, enabled, Some(staff), raw.as_bytes()),
    )
    .await?;
    let bytes = a?;
    assert_eq!(bytes, b?);
    assert_eq!(
        operator::execute(&db.pool, enabled, Some(staff), raw.as_bytes()).await?,
        bytes
    );
    let persisted: String = sqlx::query_scalar(
        "SELECT intent_json FROM character_bootstrap_intents WHERE operation_id=$1 AND source_revision='2'",
    )
    .bind(input["operationId"].as_str())
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(bytes, persisted);
    assert_eq!(
        db.count("SELECT count(*) FROM character_bootstrap_intents")
            .await?,
        2
    );
    let audit: (Uuid, String) = sqlx::query_as(
        "SELECT actor, target FROM audit_log WHERE action='character.bootstrap_intent.issued'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(audit.0.to_string(), staff);
    assert_eq!(audit.1, input["operationId"]);
    assert_eq!(
        db.count("SELECT count(*) FROM audit_log WHERE action='character.bootstrap_intent.issued'")
            .await?,
        1
    );
    db.close().await
}

fn supplied_totp() -> String {
    totp_rs::Secret::Raw(vec![0xaf; 20])
        .to_encoded()
        .to_string()
}

async fn assert_single_mfa_enrollment(db: &Database) -> TestResult {
    assert_eq!(
        db.count("SELECT count(*) FROM account_mfa_totp WHERE confirmed")
            .await?,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM accounts WHERE login_mfa_required")
            .await?,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM account_recovery_codes")
            .await?,
        8
    );
    assert_eq!(
        db.count("SELECT count(*) FROM audit_log WHERE action='mfa.enrolled'")
            .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn overlapping_mfa_confirmation_reports_conflict_once_enrolled() -> TestResult {
    let Some(db) = Database::with_isolation(Some("read committed")).await? else {
        return Ok(());
    };
    let id = account(&db, "mfa-confirm-race@example.invalid").await?;
    let input = json!({"accountId": id, "password": PASSWORD, "totpSecret": supplied_totp()});
    // Queue the second enrollment while the first is starting. Both store the
    // same secret, so either confirmation may win, but it can only issue once.
    let (a, b) = overlap(
        &db,
        "account_mfa_totp",
        "INSERT",
        "",
        db.seed("account-mfa", input.clone()),
        db.seed("account-mfa", input.clone()),
    )
    .await?;
    let redacted = json!({"entity": "account-mfa", "accountId": id});
    assert!(
        matches!((&a, &b), (Ok(out), Err(SeedError::Conflict(_))) | (Err(SeedError::Conflict(_)), Ok(out)) if *out == redacted),
        "unexpected MFA outcomes: {a:?}, {b:?}"
    );
    assert_eq!(
        db.count("SELECT count(*) FROM audit_log WHERE action='mfa.enrollment_started'")
            .await?,
        2
    );
    assert!(is_conflict(db.seed("account-mfa", input).await));
    assert_single_mfa_enrollment(&db).await?;
    db.close().await
}

#[tokio::test]
async fn overlapping_mfa_start_reports_conflict_once_enrolled() -> TestResult {
    for (isolation, supplied) in [("read committed", true), ("repeatable read", false)] {
        let Some(db) = Database::with_isolation(Some(isolation)).await? else {
            return Ok(());
        };
        let id = account(&db, "mfa-start-race@example.invalid").await?;
        let mut input = json!({"accountId": id, "password": PASSWORD});
        if supplied {
            input["totpSecret"] = json!(supplied_totp());
        }
        let mut wrong = input.clone();
        wrong["password"] = json!("wrong password");
        assert!(is_bad(db.seed("account-mfa", wrong).await));
        let mut invalid = input.clone();
        invalid["totpSecret"] = json!("invalid");
        assert!(is_bad(db.seed("account-mfa", invalid).await));
        assert_eq!(db.count("SELECT count(*) FROM account_mfa_totp").await?, 0);
        let (a, b) = overlap(
            &db,
            "account_mfa_totp",
            "UPDATE",
            "WHEN (NEW.confirmed)",
            db.seed("account-mfa", input.clone()),
            db.seed("account-mfa", input.clone()),
        )
        .await?;
        let output = a?;
        if supplied {
            assert_eq!(output, json!({"entity": "account-mfa", "accountId": id}));
        } else {
            assert_eq!(output["recoveryCodes"].as_array().unwrap().len(), 8);
        }
        assert!(is_conflict(b));
        assert!(is_conflict(db.seed("account-mfa", input).await));
        assert_eq!(
            db.count("SELECT count(*) FROM audit_log WHERE action='mfa.enrollment_started'")
                .await?,
            1
        );
        assert_single_mfa_enrollment(&db).await?;
        db.close().await?;
    }
    Ok(())
}
