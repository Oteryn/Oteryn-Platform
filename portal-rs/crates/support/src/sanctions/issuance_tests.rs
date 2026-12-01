use super::enforcement::{self, Profile, Profiles};
use super::export::{self, Page};
use super::issuance::{self, Decision, Error, Receipt, Transition, Window};
use oteryn_admin::audit::{self, AuditContext, Entry};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction, postgres::PgPoolOptions};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const WINDOW: Window = Window {
    effective_at_ms: 1_800_000_000_000,
    expires_at_ms: 1_800_000_060_000,
};

async fn with_database<F, Fut>(test: F) -> TestResult
where
    F: FnOnce(PgPool) -> Fut,
    Fut: Future<Output = TestResult>,
{
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIP issuance PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let root = PgPool::connect(&url).await?;
    let schema = format!("enforcement_issuance_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = schema.clone();
    let pool = PgPoolOptions::new()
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
        .connect(&url)
        .await?;
    let result = match oteryn_db::migrate(&pool).await {
        Ok(()) => test(pool.clone()).await,
        Err(error) => Err(error.into()),
    };
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

fn apply(profile: Profile) -> Transition {
    Transition::Apply {
        account_id: Uuid::now_v7(),
        character_id: Uuid::now_v7(),
        profile,
        window: WINDOW,
    }
}

async fn decision(
    tx: &mut Transaction<'_, Postgres>,
    transition: Transition,
) -> TestResult<Decision<'static>> {
    let id = Uuid::now_v7();
    let audit_ref = audit::append(
        tx,
        Entry {
            context: AuditContext {
                actor: Some(Uuid::now_v7()),
                request_id: id,
            },
            action: "support.enforcement.decide",
            target: "character sanction",
            before: Value::Null,
            after: Value::Null,
        },
    )
    .await?;
    Ok(Decision {
        id,
        transition,
        policy_revision: 4,
        reason_code: 17,
        public_reason: "Repeated disruption",
        audit_ref,
        correlation_id: id,
    })
}

async fn issue(
    pool: &PgPool,
    profiles: &Profiles,
    transition: Transition,
) -> TestResult<(Decision<'static>, Receipt)> {
    let mut tx = pool.begin().await?;
    let decision = decision(&mut tx, transition).await?;
    let receipt = issuance::issue(&mut tx, profiles, &decision).await?;
    tx.commit().await?;
    Ok((decision, receipt))
}

async fn export_items(pool: &PgPool) -> TestResult<Vec<Value>> {
    let bytes = export::read_page(
        pool,
        Page {
            after: None,
            limit: 20,
        },
    )
    .await?;
    Ok(serde_json::from_slice::<Value>(&bytes)?["items"]
        .as_array()
        .ok_or("missing export items")?
        .to_vec())
}

async fn command(pool: &PgPool, receipt: Receipt) -> TestResult<Value> {
    let bytes = enforcement::read_command(pool, receipt.operation_id.ok_or("missing operation")?)
        .await?
        .ok_or("missing command")?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn counts(pool: &PgPool) -> TestResult<(i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT (SELECT count(*) FROM support_sanction_export_revisions),
                (SELECT count(*) FROM support_enforcement_commands)",
    )
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
async fn issuance_shares_n009_lineage_across_display_revisions() -> TestResult {
    with_database(|pool| async move {
        let profiles = Profiles::parse(Some(r#"["MUTE","JAIL"]"#))?;
        let transition = apply(Profile::Mute);
        let Transition::Apply {
            account_id,
            character_id,
            ..
        } = transition
        else {
            return Err("expected APPLY".into());
        };
        let (applied, first) = issue(&pool, &profiles, transition).await?;
        sqlx::query(
            "INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message)
             VALUES($1,$2,'reviewing','Please review this decision')",
        )
        .bind(first.sanction_stream_id)
        .bind(account_id)
        .execute(&pool)
        .await?;
        let extended = Window {
            expires_at_ms: WINDOW.expires_at_ms + 60_000,
            ..WINDOW
        };
        let (replaced, second) = issue(
            &pool,
            &profiles,
            Transition::Replace {
                sanction_stream_id: first.sanction_stream_id,
                window: extended,
            },
        )
        .await?;
        let (revoked, third) = issue(
            &pool,
            &profiles,
            Transition::Revoke {
                sanction_stream_id: first.sanction_stream_id,
            },
        )
        .await?;

        let items = export_items(&pool).await?;
        assert_eq!(items.len(), 4);
        assert_eq!(items[1]["decision_revision"], 2);
        for (decision, receipt, revision, prior, intent) in [
            (applied, first, 1, None, "APPLY"),
            (replaced, second, 3, Some(1), "REPLACE"),
            (revoked, third, 4, Some(3), "REVOKE"),
        ] {
            let entry = command(&pool, receipt).await?;
            let display = &items[revision - 1];
            assert_eq!(receipt.decision_revision, Some(i64::try_from(revision)?));
            assert_eq!(entry["decision_revision"], display["decision_revision"]);
            assert_eq!(entry["sanction_stream_id"], display["sanction_stream_id"]);
            assert_eq!(entry["reason_code"], display["reason_code"]);
            assert_eq!(entry["intent"], intent);
            assert_eq!(entry["prior_decision_revision"], json!(prior));
            assert_eq!(entry["profile"], "MUTE");
            assert_eq!(display["kind"], 1);
            assert_eq!(entry["account_id"], json!(account_id));
            assert_eq!(entry["character_id"], json!(character_id));
            assert_eq!(entry["audit_ref"], json!(decision.audit_ref));
            assert_eq!(entry["policy_revision"], decision.policy_revision);
            assert_eq!(entry["correlation_id"], json!(decision.correlation_id));
            assert_eq!(display["reason_text"], decision.public_reason);
        }
        assert_eq!(
            command(&pool, first).await?["effective_at_ms"],
            WINDOW.effective_at_ms
        );
        assert_eq!(
            command(&pool, second).await?["expires_at_ms"],
            extended.expires_at_ms
        );
        assert_eq!(command(&pool, third).await?["expires_at_ms"], Value::Null);
        assert_eq!(items[3]["ends_at_ms"], extended.expires_at_ms);
        assert_eq!(items[3]["revoked"], true);

        let (_, jail) = issue(&pool, &profiles, apply(Profile::Jail)).await?;
        assert_eq!(command(&pool, jail).await?["profile"], "JAIL");
        assert_eq!(export_items(&pool).await?[4]["kind"], 2);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn issuance_keeps_disabled_and_replayed_decisions_local_or_unchanged() -> TestResult {
    with_database(|pool| async move {
        let both = Profiles::parse(Some(r#"["MUTE","JAIL"]"#))?;
        let mute_only = Profiles::parse(Some(r#"["MUTE"]"#))?;
        let (local, first) = issue(&pool, &mute_only, apply(Profile::Jail)).await?;
        assert_eq!((first.decision_revision, first.operation_id), (None, None));
        let replace_local = Transition::Replace {
            sanction_stream_id: first.sanction_stream_id,
            window: WINDOW,
        };
        let (_, replacement) = issue(&pool, &both, replace_local).await?;
        assert_eq!(replacement.operation_id, None);
        let mut tx = pool.begin().await?;
        assert_eq!(issuance::issue(&mut tx, &both, &local).await?, first);
        assert!(matches!(
            issuance::issue(
                &mut tx,
                &both,
                &Decision {
                    reason_code: 19,
                    ..local
                }
            )
            .await,
            Err(Error::Conflict)
        ));
        tx.commit().await?;
        assert_eq!(counts(&pool).await?, (0, 0));

        let (enabled, issued) = issue(&pool, &both, apply(Profile::Jail)).await?;
        let (local_edit, skipped) = issue(
            &pool,
            &mute_only,
            Transition::Replace {
                sanction_stream_id: issued.sanction_stream_id,
                window: WINDOW,
            },
        )
        .await?;
        assert_eq!(skipped.operation_id, None);
        let mut tx = pool.begin().await?;
        assert_eq!(
            issuance::issue(&mut tx, &mute_only, &enabled).await?,
            issued
        );
        assert_eq!(issuance::issue(&mut tx, &both, &local_edit).await?, skipped);
        tx.commit().await?;
        assert_eq!(counts(&pool).await?, (1, 1));

        let mut tx = pool.begin().await?;
        let revoke = Decision {
            transition: Transition::Revoke {
                sanction_stream_id: issued.sanction_stream_id,
            },
            id: Uuid::now_v7(),
            ..enabled
        };
        assert!(matches!(
            issuance::issue(&mut tx, &mute_only, &revoke).await,
            Err(Error::DispatchUnavailable)
        ));
        tx.commit().await?;
        assert_eq!(counts(&pool).await?, (1, 1));
        let (_, revoked) = issue(
            &pool,
            &both,
            Transition::Revoke {
                sanction_stream_id: issued.sanction_stream_id,
            },
        )
        .await?;
        assert_eq!(command(&pool, revoked).await?["prior_decision_revision"], 1);
        let mut tx = pool.begin().await?;
        let revival = decision(
            &mut tx,
            Transition::Replace {
                sanction_stream_id: issued.sanction_stream_id,
                window: WINDOW,
            },
        )
        .await?;
        assert!(matches!(
            issuance::issue(&mut tx, &both, &revival).await,
            Err(Error::Conflict)
        ));
        tx.rollback().await?;
        assert_eq!(counts(&pool).await?, (2, 2));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn issuance_rolls_back_export_and_lineage_if_command_write_fails() -> TestResult {
    with_database(|pool| async move {
        let profiles = Profiles::parse(Some(r#"["MUTE"]"#))?;
        sqlx::query("ALTER TABLE support_enforcement_commands ADD CONSTRAINT reject_command CHECK (false) NOT VALID")
            .execute(&pool)
            .await?;
        let mut tx = pool.begin().await?;
        let apply = decision(&mut tx, apply(Profile::Mute)).await?;
        assert!(matches!(
            issuance::issue(&mut tx, &profiles, &apply).await,
            Err(Error::Enforcement(enforcement::Error::Storage(_)))
        ));
        // The outer transaction can still roll back its own decision and audit.
        let in_tx: i64 = sqlx::query_scalar("SELECT count(*) FROM support_sanction_export_revisions")
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(in_tx, 0);
        tx.rollback().await?;
        assert_eq!(counts(&pool).await?, (0, 0));
        sqlx::query("ALTER TABLE support_enforcement_commands DROP CONSTRAINT reject_command")
            .execute(&pool)
            .await?;
        let (_, receipt) = issue(&pool, &profiles, apply.transition).await?;
        assert_eq!(receipt.decision_revision, Some(1));
        let cursors: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT position FROM support_sanction_export_counter),
                    (SELECT position FROM support_enforcement_counter)",
        )
        .fetch_one(&pool).await?;
        assert_eq!(cursors, (1, 1));
        Ok(())
    }).await
}
