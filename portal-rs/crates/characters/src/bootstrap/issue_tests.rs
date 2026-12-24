#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use crate::bootstrap::{Reader, Settings};
use crate::lcfa::{AccountState, AccountStateLookup};
use sqlx::postgres::PgPoolOptions;
use std::{future::Future, pin::Pin, sync::Arc};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Change = Box<dyn Fn(&mut IssueInput)>;
const ACCOUNT: &str = "019a0000-0000-7000-8000-00000000a001";
const CLOSED: &str = "019a0000-0000-7000-8000-00000000a002";
const OP: &str = "019a0000-0000-7000-8000-0000000b0001";
const WORLD: &str = "019a0000-0000-7000-8000-00000000e001";
const STAFF: &str = "019a0000-0000-7000-8000-00000000a0f1";
const ROLE: &str = "019a0000-0000-7000-8000-00000000f001";
const READ_ROLE: &str = "019a0000-0000-7000-8000-00000000f002";

fn staff() -> Actor {
    Actor::Operator(AccountId::parse(STAFF).unwrap())
}

struct Database {
    admin: PgPool,
    pool: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED bootstrap issue PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        let schema = format!("bootstrap_issue_{}", Uuid::now_v7().simple());
        // Schema identifiers contain only a fixed prefix and generated UUID hex.
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |connection, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        // The Identity columns issuance reads; the full schema is covered by the
        // oteryn-portal seed tests, which run every migration.
        // The RBAC and audit columns the operator path reads and writes; the full
        // schema is covered by the oteryn-portal command tests.
        sqlx::raw_sql(
            "CREATE TABLE accounts (id uuid PRIMARY KEY, status text NOT NULL);
             CREATE TABLE account_roles (account_id uuid NOT NULL, role_id uuid NOT NULL);
             CREATE TABLE role_permissions (role_id uuid NOT NULL, permission text NOT NULL);
             CREATE TABLE audit_log (id bigserial PRIMARY KEY, actor uuid, action text NOT NULL,
                 target text NOT NULL, before jsonb NOT NULL, after jsonb NOT NULL,
                 request_id uuid NOT NULL)",
        )
        .execute(&pool)
        .await?;
        for migration in [
            include_str!("../../../../migrations/20261105220103_t22b_bootstrap_intents.sql"),
            include_str!("../../../../migrations/20261117160500_bootstrap_intent_v4_vocation.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await?;
        }
        sqlx::query(
            "INSERT INTO accounts (id, status) VALUES ($1::uuid, 'active'), ($2::uuid, 'closed'), ($3::uuid, 'active')",
        )
        .bind(ACCOUNT)
        .bind(CLOSED)
        .bind(STAFF)
        .execute(&pool)
        .await?;
        // STAFF and the closed account hold the permission; ACCOUNT holds another one.
        sqlx::query(
            "INSERT INTO role_permissions VALUES ($1::uuid, $2), ($3::uuid, 'game.player.read')",
        )
        .bind(ROLE)
        .bind(ACTOR_PERMISSION)
        .bind(READ_ROLE)
        .execute(&pool)
        .await?;
        sqlx::query("INSERT INTO account_roles VALUES ($1::uuid, $3::uuid), ($2::uuid, $3::uuid), ($4::uuid, $5::uuid)")
            .bind(STAFF)
            .bind(CLOSED)
            .bind(ROLE)
            .bind(ACCOUNT)
            .bind(READ_ROLE)
            .execute(&pool)
            .await?;
        Ok(Some(Self {
            admin,
            pool,
            schema,
        }))
    }
    async fn count(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT count(*) FROM character_bootstrap_intents")
            .fetch_one(&self.pool)
            .await
    }
    async fn audits(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT count(*) FROM audit_log")
            .fetch_one(&self.pool)
            .await
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        self.admin.close().await;
        Ok(())
    }
}

#[derive(Debug)]
struct Active;
impl AccountStateLookup for Active {
    fn state(&self, _: AccountId) -> Pin<Box<dyn Future<Output = AccountState> + Send + '_>> {
        Box::pin(async { AccountState::Active })
    }
}

fn input() -> IssueInput {
    IssueInput {
        identity_id: ACCOUNT.into(),
        operation_id: OP.into(),
        target_world_id: WORLD.into(),
        requested_name: "Aldric Vale".into(),
        requested_sex: "Male".into(),
        requested_vocation: Some("Knight".into()),
        vocationless_enabled: false,
        context: Context {
            profile_revision: "profile:1".into(),
            ruleset_revision: "ruleset:1".into(),
            content_revision: "content:1".into(),
            starter_template_revision: "starter:1".into(),
        },
        ttl_seconds: 60,
    }
}

#[test]
fn every_field_is_validated_before_any_transaction() {
    assert!(validate(&input()).is_ok());
    let cases: Vec<(&str, Change)> = vec![
        (
            "identity not uuid",
            Box::new(|i| i.identity_id = "x".into()),
        ),
        (
            "identity upper case",
            Box::new(|i| i.identity_id = ACCOUNT.to_uppercase()),
        ),
        (
            "identity not v7",
            Box::new(|i| i.identity_id = "019a0000-0000-4000-8000-00000000a001".into()),
        ),
        (
            "operation",
            Box::new(|i| i.operation_id = "not-a-uuid".into()),
        ),
        (
            "operation upper case",
            Box::new(|i| i.operation_id = OP.to_uppercase()),
        ),
        (
            "operation not v7",
            Box::new(|i| i.operation_id = OP.replace("-7000-", "-4000-")),
        ),
        (
            "operation not RFC variant",
            Box::new(|i| i.operation_id = OP.replace("-8000-", "-c000-")),
        ),
        ("world", Box::new(|i| i.target_world_id = String::new())),
        ("name short", Box::new(|i| i.requested_name = "A".into())),
        ("name digit", Box::new(|i| i.requested_name = "Al1".into())),
        (
            "name double space",
            Box::new(|i| i.requested_name = "Two  Spaces".into()),
        ),
        ("name long", Box::new(|i| i.requested_name = "A".repeat(30))),
        (
            "name non-ascii",
            Box::new(|i| i.requested_name = "Żaba".into()),
        ),
        ("sex case", Box::new(|i| i.requested_sex = "male".into())),
        ("sex numeric", Box::new(|i| i.requested_sex = "1".into())),
        (
            "vocation case",
            Box::new(|i| i.requested_vocation = Some("knight".into())),
        ),
        (
            "vocation upper case",
            Box::new(|i| i.requested_vocation = Some("KNIGHT".into())),
        ),
        (
            "vocation none",
            Box::new(|i| i.requested_vocation = Some("None".into())),
        ),
        (
            "vocation empty",
            Box::new(|i| i.requested_vocation = Some(String::new())),
        ),
        (
            "vocation numeric",
            Box::new(|i| i.requested_vocation = Some("1".into())),
        ),
        (
            "vocation padded",
            Box::new(|i| i.requested_vocation = Some(" Knight".into())),
        ),
        (
            "profile",
            Box::new(|i| i.context.profile_revision = ":leading".into()),
        ),
        (
            "ruleset",
            Box::new(|i| i.context.ruleset_revision = String::new()),
        ),
        (
            "content",
            Box::new(|i| i.context.content_revision = "a".repeat(129)),
        ),
        (
            "starter",
            Box::new(|i| i.context.starter_template_revision = "a b".into()),
        ),
        ("ttl zero", Box::new(|i| i.ttl_seconds = 0)),
        ("ttl negative", Box::new(|i| i.ttl_seconds = -1)),
        ("ttl large", Box::new(|i| i.ttl_seconds = 301)),
    ];
    for (case, change) in cases {
        let mut bad_input = input();
        change(&mut bad_input);
        assert!(
            matches!(validate(&bad_input), Err(IssueError::BadInput(_))),
            "{case}"
        );
    }
    let mut longest = input();
    longest.context.content_revision = "a".repeat(128);
    longest.ttl_seconds = 300;
    assert!(validate(&longest).is_ok());
}

#[tokio::test]
async fn issues_once_replays_exactly_and_refuses_conflicts() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let first = issue(&db.pool, input(), staff()).await?;
    assert_eq!(first.source_revision, "1");
    assert_eq!(first.account_id, ACCOUNT);
    let issued: i64 = first.issued_at_source.parse()?;
    let expires: i64 = first.expires_at_source.parse()?;
    assert_eq!(expires - issued, 60);
    assert_eq!(
        hex::encode(Sha256::digest(first.intent_json.as_bytes())),
        first.intent_sha256
    );

    // The internal read route accepts the stored intent byte for byte.
    let reader = Reader::new(
        db.pool.clone(),
        Settings { enabled: true },
        Arc::new(Active),
    );
    assert_eq!(
        reader.current(4, OP, issued).await?,
        first.intent_json.as_bytes()
    );

    // An exact retry returns the stored decision unchanged.
    assert_eq!(issue(&db.pool, input(), staff()).await?, first);
    assert_eq!(db.count().await?, 1);

    // Any changed binding under the same operation id is a conflict.
    let changes: Vec<Change> = vec![
        Box::new(|i| i.target_world_id = "019a0000-0000-7000-8000-00000000e002".into()),
        Box::new(|i| i.requested_name = "Other Name".into()),
        Box::new(|i| i.requested_sex = "Female".into()),
        Box::new(|i| i.requested_vocation = Some("Paladin".into())),
        Box::new(|i| i.context.profile_revision = "profile:2".into()),
        Box::new(|i| i.context.ruleset_revision = "ruleset:2".into()),
        Box::new(|i| i.context.content_revision = "content:2".into()),
        Box::new(|i| i.context.starter_template_revision = "starter:2".into()),
    ];
    for change in changes {
        let mut changed = input();
        change(&mut changed);
        assert_eq!(
            issue(&db.pool, changed, staff()).await,
            Err(IssueError::Conflict)
        );
    }
    // A different TTL is not part of the binding: the stored decision is returned.
    let mut ttl = input();
    ttl.ttl_seconds = 5;
    assert_eq!(issue(&db.pool, ttl, staff()).await?, first);

    // A new operation advances the issuer revision.
    let mut next = input();
    next.operation_id = "019a0000-0000-7000-8000-0000000b0002".into();
    let second = issue(&db.pool, next, staff()).await?;
    assert_eq!(second.source_revision, "2");
    assert_ne!(second.issuer_decision_id, first.issuer_decision_id);
    assert_eq!(db.count().await?, 2);
    db.close().await
}

#[tokio::test]
async fn every_vocation_is_issued_and_on_the_wire() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let reader = Reader::new(
        db.pool.clone(),
        Settings { enabled: true },
        Arc::new(Active),
    );
    for (n, vocation) in ["Knight", "Paladin", "Sorcerer", "Druid", "Monk"]
        .into_iter()
        .enumerate()
    {
        let mut each = input();
        each.operation_id = format!("019a0000-0000-7000-8000-0000000b010{n}");
        each.requested_vocation = Some(vocation.into());
        let issued = issue(&db.pool, each.clone(), staff()).await?;
        assert_eq!(issued.source_revision, (n + 1).to_string());
        let wire = canonical::decode(issued.intent_json.as_bytes(), 4096, 3)?;
        assert_eq!(wire.get("contract_version"), Some(&Wire::Unsigned(4)));
        assert_eq!(
            wire.get("requested_vocation"),
            Some(&Wire::String(vocation.into()))
        );
        // `requested_vocation` sits right after `requested_sex` on the wire.
        assert!(issued.intent_json.contains(&format!(
            "\"requested_sex\":\"Male\",\"requested_vocation\":\"{vocation}\",\"interpretation_context\""
        )));
        let column: Option<String> = sqlx::query_scalar(
            "SELECT requested_vocation FROM character_bootstrap_intents WHERE operation_id=$1",
        )
        .bind(&each.operation_id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(column.as_deref(), Some(vocation));
        let issued_at: i64 = issued.issued_at_source.parse()?;
        assert_eq!(
            reader.current(4, &each.operation_id, issued_at).await?,
            issued.intent_json.as_bytes()
        );
        // An exact retry with the same vocation returns the stored decision.
        assert_eq!(issue(&db.pool, each, staff()).await?, issued);
    }
    assert_eq!(db.count().await?, 5);
    db.close().await
}

#[tokio::test]
async fn bad_vocation_is_refused_before_any_allocation() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    for refused in ["knight", "None", "", "KNIGHT", "Elite Knight", "0"] {
        let mut bad_input = input();
        bad_input.requested_vocation = Some(refused.into());
        assert!(
            matches!(
                issue(&db.pool, bad_input, staff()).await,
                Err(IssueError::BadInput(_))
            ),
            "{refused:?}"
        );
    }
    assert_eq!((db.count().await?, db.audits().await?), (0, 0));
    let authority: i64 =
        sqlx::query_scalar("SELECT count(*) FROM character_bootstrap_intent_authority")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(authority, 0, "no authority row was even created");
    // Refusals allocate no source revision.
    assert_eq!(
        issue(&db.pool, input(), staff()).await?.source_revision,
        "1"
    );
    db.close().await
}

#[tokio::test]
async fn stored_v3_intent_read_and_retry_fail_closed() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let first = issue(&db.pool, input(), staff()).await?;
    // Rewrite the row to the retained v3 form: version 3, no vocation member, a
    // matching digest and no vocation column.
    let v3 = first
        .intent_json
        .replace("\"contract_version\":4", "\"contract_version\":3")
        .replace(",\"requested_vocation\":\"Knight\"", "");
    assert_ne!(v3, first.intent_json);
    sqlx::query("UPDATE character_bootstrap_intents SET intent_json=$1, intent_sha256=$2, requested_vocation=NULL")
        .bind(&v3)
        .bind(hex::encode(Sha256::digest(v3.as_bytes())))
        .execute(&db.pool)
        .await?;
    assert_eq!(
        issue(&db.pool, input(), staff()).await,
        Err(IssueError::Unavailable("stored intent"))
    );
    let reader = Reader::new(
        db.pool.clone(),
        Settings { enabled: true },
        Arc::new(Active),
    );
    let issued_at: i64 = first.issued_at_source.parse()?;
    assert_eq!(
        reader.current(4, OP, issued_at).await,
        Err(crate::bootstrap::Error::Unavailable)
    );
    assert_eq!((db.count().await?, db.audits().await?), (1, 1));
    db.close().await
}

#[tokio::test]
async fn refuses_inactive_or_unknown_identity_and_bad_input() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    for identity in [CLOSED, "019a0000-0000-7000-8000-00000000dead"] {
        let mut refused = input();
        refused.identity_id = identity.into();
        assert!(matches!(
            issue(&db.pool, refused, staff()).await,
            Err(IssueError::BadInput(_))
        ));
    }
    let mut bad_input = input();
    bad_input.requested_sex = "female".into();
    assert!(matches!(
        issue(&db.pool, bad_input, staff()).await,
        Err(IssueError::BadInput(_))
    ));
    assert_eq!(db.count().await?, 0);
    // Refusals allocate no source revision.
    assert_eq!(
        issue(&db.pool, input(), staff()).await?.source_revision,
        "1"
    );
    db.close().await
}

#[tokio::test]
async fn authority_rollback_and_retired_rows_fail_closed() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    issue(&db.pool, input(), staff()).await?;

    // A retained version-2 row (no requested sex) is not current: retry is unavailable.
    sqlx::query("UPDATE character_bootstrap_intents SET requested_sex=NULL")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        issue(&db.pool, input(), staff()).await,
        Err(IssueError::Unavailable("stored intent"))
    );

    // Authority row removed or lowered beneath a retained row: nothing is issued.
    let mut fresh = input();
    fresh.operation_id = "019a0000-0000-7000-8000-0000000b0009".into();
    sqlx::query("DELETE FROM character_bootstrap_intent_authority")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        issue(&db.pool, fresh.clone(), staff()).await,
        Err(IssueError::Unavailable("authority"))
    );
    // Equal revision bound to another decision identity.
    sqlx::query("INSERT INTO character_bootstrap_intent_authority VALUES (1, '1', '019a0000-0000-7000-8000-00000000ffff')")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        issue(&db.pool, fresh, staff()).await,
        Err(IssueError::Unavailable("authority"))
    );
    assert_eq!(db.count().await?, 1);
    // Only the first, successful issuance was audited.
    assert_eq!(db.audits().await?, 1);
    db.close().await
}

#[tokio::test]
async fn operator_issuance_audits_once_without_the_intent_body() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let first = issue(&db.pool, input(), staff()).await?;
    let rows: Vec<(
        Option<Uuid>,
        String,
        String,
        serde_json::Value,
        serde_json::Value,
        Uuid,
    )> = sqlx::query_as("SELECT actor, action, target, before, after, request_id FROM audit_log")
        .fetch_all(&db.pool)
        .await?;
    let [(actor, action, target, before, after, request)] = rows.as_slice() else {
        panic!("expected exactly one audit row, got {}", rows.len());
    };
    assert_eq!(*actor, Some(Uuid::parse_str(STAFF)?));
    assert_eq!(action, AUDIT_ACTION);
    assert_eq!(target, OP);
    assert_eq!(*request, Uuid::parse_str(OP)?);
    assert_eq!(*before, serde_json::json!({}));
    assert_eq!(
        *after,
        serde_json::json!({
            "identityId": ACCOUNT,
            "operationId": OP,
            "sourceRevision": "1",
            "ttlSeconds": 60,
            "intentSha256": first.intent_sha256,
        })
    );
    let text = after.to_string();
    assert!(!text.contains("Aldric") && !text.contains(&first.intent_json));
    assert!(!text.contains("requested") && !text.contains(WORLD));

    // Exact retries return the stored bytes and write no further audit row.
    assert_eq!(issue(&db.pool, input(), staff()).await?, first);
    let mut ttl = input();
    ttl.ttl_seconds = 5;
    assert_eq!(issue(&db.pool, ttl, staff()).await?, first);
    assert_eq!(db.audits().await?, 1);

    // A conflict leaves no audit row.
    let mut changed = input();
    changed.requested_name = "Other Name".into();
    assert_eq!(
        issue(&db.pool, changed, staff()).await,
        Err(IssueError::Conflict)
    );
    assert_eq!(db.audits().await?, 1);
    db.close().await
}

#[tokio::test]
async fn unauthorized_actor_issues_and_audits_nothing() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    // An active account without the permission, staff that is not active, and an
    // unknown account are refused as bad input, before any decision.
    for refused in [ACCOUNT, CLOSED, "019a0000-0000-7000-8000-00000000dead"] {
        let actor = Actor::Operator(AccountId::parse(refused)?);
        assert!(matches!(
            issue(&db.pool, input(), actor).await,
            Err(IssueError::BadInput(_))
        ));
    }
    assert_eq!((db.count().await?, db.audits().await?), (0, 0));

    // A retry is refused to an unauthorized actor too.
    issue(&db.pool, input(), staff()).await?;
    let player = Actor::Operator(AccountId::parse(ACCOUNT)?);
    assert!(matches!(
        issue(&db.pool, input(), player).await,
        Err(IssueError::BadInput(_))
    ));
    assert_eq!((db.count().await?, db.audits().await?), (1, 1));
    db.close().await
}

#[tokio::test]
async fn failed_audit_rolls_back_the_intent() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    // No intent without audit: an audit insert that fails rolls the decision back.
    sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT refuse_all CHECK (false) NOT VALID")
        .execute(&db.pool)
        .await?;
    assert_eq!(issue(&db.pool, input(), staff()).await, Err(IssueError::Db));
    assert_eq!((db.count().await?, db.audits().await?), (0, 0));
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT refuse_all")
        .execute(&db.pool)
        .await?;
    // The refused attempt allocated no source revision.
    assert_eq!(
        issue(&db.pool, input(), staff()).await?.source_revision,
        "1"
    );
    assert_eq!((db.count().await?, db.audits().await?), (1, 1));
    db.close().await
}

#[tokio::test]
async fn testing_seed_issues_without_an_actor_or_audit_row() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let seeded = issue(&db.pool, input(), Actor::TestingSeed).await?;
    assert_eq!(seeded.source_revision, "1");
    assert_eq!((db.count().await?, db.audits().await?), (1, 0));
    db.close().await
}

#[tokio::test]
async fn issuer_authority_wait_uses_shared_mutation_deadline() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await?.ok_or("PostgreSQL is required")?;
    sqlx::query("INSERT INTO character_bootstrap_intent_authority(id,last_source_revision) VALUES(1,'0') ON CONFLICT DO NOTHING").execute(&db.pool).await?;
    let mut blocker = db.pool.begin().await?;
    sqlx::query("SELECT id FROM character_bootstrap_intent_authority WHERE id=1 FOR UPDATE")
        .execute(&mut *blocker)
        .await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let pool = db.pool.clone();
    let pending = tokio::spawn(async move { issue(&pool, input(), staff()).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&db.pool)
            .await?;
            if waiting {
                break Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    let bounded = tokio::time::timeout(std::time::Duration::from_secs(4), pending).await;
    blocker.rollback().await?;
    assert!(
        bounded?.is_ok_and(|result| result.is_err()),
        "issuer exceeded the three-second acquisition budget"
    );
    assert_eq!(db.count().await?, 0);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn world_policy_decides_between_v4_and_v5() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let without = IssueInput {
        requested_vocation: None,
        ..input()
    };
    assert!(matches!(
        issue(&db.pool, without.clone(), staff()).await,
        Err(IssueError::BadInput(_))
    ));
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261224110000_character_creation_policies.sql"
    ))
    .execute(&db.pool)
    .await?;
    let on = |input: IssueInput| IssueInput {
        vocationless_enabled: true,
        ..input
    };
    // Without a policy the World requires the vocation.
    assert!(matches!(
        issue(&db.pool, on(without.clone()), staff()).await,
        Err(IssueError::BadInput(_))
    ));
    sqlx::query("INSERT INTO character_creation_policies(world_id,vocation_at_creation,policy_revision,observed_at) VALUES ($1::text::uuid,'FORBIDDEN',2,1790000000)")
        .bind(WORLD)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        issue(&db.pool, on(input()), staff()).await,
        Err(IssueError::BadInput(_))
    ));
    assert_eq!(db.count().await?, 0);
    let issued = issue(&db.pool, on(without.clone()), staff()).await?;
    assert!(issued.intent_json.starts_with("{\"contract_version\":5,"));
    assert!(!issued.intent_json.contains("requested_vocation"));
    assert_eq!(issue(&db.pool, on(without), staff()).await?, issued);
    assert_eq!(
        issue(&db.pool, on(input()), staff()).await,
        Err(IssueError::Conflict)
    );
    let reader = Reader::new(
        db.pool.clone(),
        Settings { enabled: true },
        Arc::new(Active),
    );
    let at: i64 = issued.issued_at_source.parse()?;
    assert_eq!(
        reader.current(5, OP, at).await?,
        issued.intent_json.as_bytes()
    );
    assert_eq!(
        reader.current(4, OP, at).await,
        Err(crate::bootstrap::Error::NotFound)
    );
    // The retired v3 shape also has no vocation and must not pass as v5.
    let v3 = issued
        .intent_json
        .replace("\"contract_version\":5", "\"contract_version\":3");
    sqlx::query("UPDATE character_bootstrap_intents SET intent_json=$1, intent_sha256=$2")
        .bind(&v3)
        .bind(hex::encode(Sha256::digest(v3.as_bytes())))
        .execute(&db.pool)
        .await?;
    assert_eq!(
        reader.current(5, OP, at).await,
        Err(crate::bootstrap::Error::Unavailable)
    );
    db.close().await
}
