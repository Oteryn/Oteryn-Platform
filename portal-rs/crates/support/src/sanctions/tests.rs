use super::*;
use oteryn_admin::rbac::CheckContext;
use oteryn_gameauth::admission::{self, AccountStateLookup, AdmissionAuthority};
use sqlx::{PgPool, postgres::PgPoolOptions};
type TestResult = Result<(), Box<dyn std::error::Error>>;
const ENABLED: Features = Features {
    sanctions: true,
    game_access: true,
};

pub(super) const AUDIT_ACTOR_SOURCE_COLUMN: &str =
    "ALTER TABLE audit_log ADD COLUMN actor_source text
     CHECK (actor_source IS NULL OR (actor_source='operator-cli' AND actor IS NULL))";

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
    actor: Uuid,
    reviewer: Uuid,
    target: Uuid,
}
impl Database {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIP sanctions PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        let schema = format!("sanctions_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .after_connect(move |connection, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        for migration in [
            include_str!("../../../../migrations/20261105155256_t03_accounts.sql"),
            include_str!("../../../../migrations/20261105170000_t10_rbac_audit.sql"),
            include_str!("../../../../migrations/20261105190100_t19_native_admissions.sql"),
            include_str!(
                "../../../../migrations/20261128120400_gap_id_5_admission_replay_generation.sql"
            ),
            include_str!("../../../../migrations/20261105220235_t34_sanctions.sql"),
            include_str!("../../../../migrations/20261105231600_support_sanction_revisions.sql"),
            include_str!("../../../../migrations/20261105145653_t18_account_characters.sql"),
            include_str!("../../../../migrations/20261105220236_t34b_appeals.sql"),
            include_str!("../../../../migrations/20261111140002_n009_sanction_export.sql"),
            include_str!("../../../../migrations/20261115100001_support_enforcement_commands.sql"),
            include_str!("../../../../migrations/20261202101700_support_enforcement_decisions.sql"),
            include_str!("../../../../migrations/20261202102200_enforcement_expiry_block.sql"),
            include_str!("../../../../migrations/20261105144852_t02_web_sessions.sql"),
            include_str!("../../../../migrations/20261105220221_t08_sessions.sql"),
            include_str!("../../../../migrations/20261105220202_t04_login_guard.sql"),
            include_str!(
                "../../../../migrations/20261105220209_accounts_native_security_generation.sql"
            ),
            include_str!("../../../../migrations/20261105220213_t06_mfa.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await?;
        }
        sqlx::query(AUDIT_ACTOR_SOURCE_COLUMN)
            .execute(&pool)
            .await?;
        let session_generation =
            include_str!("../../../../migrations/20261115110002_fix_02_identity.sql")
                .lines()
                .find(|line| {
                    line.starts_with("ALTER TABLE web_sessions ADD COLUMN authorization_generation")
                })
                .ok_or("session generation migration missing")?;
        sqlx::raw_sql(session_generation).execute(&pool).await?;
        let actor = Uuid::now_v7();
        let reviewer = Uuid::now_v7();
        let target = Uuid::now_v7();
        for id in [actor, reviewer, target] {
            sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES ($1,$2,'synthetic-not-a-password','active','en',now())")
                .bind(id).bind(format!("{id}@example.invalid")).execute(&pool).await?;
        }
        for id in [actor, reviewer] {
            sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'")
                .bind(id).execute(&pool).await?;
        }
        // §19.3 fence and the §19.4 attempt namespace every fresh admission touches.
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261112100008_s19_play_generations.sql"
        ))
        .execute(&pool)
        .await?;
        sqlx::raw_sql("CREATE TABLE native_recovery_handles (handle_hash bytea PRIMARY KEY, account_id uuid NOT NULL, revoked_at bigint); CREATE TABLE native_recoveries (attempt_ref uuid PRIMARY KEY)").execute(&pool).await?;
        sqlx::raw_sql("CREATE TABLE fixture_issued_tickets (id uuid PRIMARY KEY)")
            .execute(&pool)
            .await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
            actor,
            reviewer,
            target,
        }))
    }
    fn service(&self) -> Service {
        Service::new(self.pool.clone(), ENABLED)
    }
    async fn now(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint")
            .fetch_one(&self.pool)
            .await
    }
    async fn decision(&self, category: Category, permanent: bool) -> Result<Decision, sqlx::Error> {
        let now = self.now().await?;
        Ok(Decision {
            account: self.target,
            category,
            public_reason: "  Rules violation  ".into(),
            moderator_notes: Some("Private evidence".into()),
            effective_at_ms: now - 1000,
            expires_at_ms: if permanent { None } else { Some(now + 60000) },
        })
    }
    async fn ticket(&self) -> Result<Uuid, Error> {
        ticket_transaction(&self.pool, self.target, ENABLED, |connection| {
            Box::pin(async move {
                let id = Uuid::now_v7();
                sqlx::query("INSERT INTO fixture_issued_tickets VALUES ($1)")
                    .bind(id)
                    .execute(connection)
                    .await?;
                Ok(id)
            })
        })
        .await
    }
    async fn cleanup(self) -> TestResult {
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
async fn staff(pool: &PgPool, account: Uuid) -> CheckContext {
    CheckContext {
        account,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: crate::test_staff::proof(pool, account).await.ok(),
    }
}

#[test]
fn input_and_defaults_fail_closed() {
    assert!(!Features::default().sanctions && !Features::default().game_access);
    for category in ["unknown", "Suspension", "", " suspension"] {
        assert!(Category::parse(category).is_err());
    }
    assert!(matches!(Category::parse("warning"), Ok(Category::Warning)));
    let mut decision = Decision {
        account: Uuid::now_v7(),
        category: Category::Warning,
        public_reason: "reason".into(),
        moderator_notes: None,
        effective_at_ms: 100,
        expires_at_ms: Some(101),
    };
    assert!(decision.validate().is_ok());
    decision.expires_at_ms = Some(100);
    assert!(decision.validate().is_err());
    decision.expires_at_ms = None;
    decision.public_reason = " \n ".into();
    assert!(decision.validate().is_err());
    decision.public_reason = "x".repeat(4001);
    assert!(decision.validate().is_err());
    decision.public_reason = "reason".into();
    decision.account = Uuid::nil();
    assert!(decision.validate().is_err());
}

#[tokio::test]
async fn db_warning_restriction_and_suspension_ticket_lifecycle() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let service = db.service();
    for category in [Category::Warning, Category::Restriction] {
        let receipt = service
            .create(
                staff(&db.pool, db.actor).await,
                Uuid::now_v7(),
                db.decision(category, false).await?,
            )
            .await?;
        assert!(!receipt.pending);
        db.ticket().await?;
    }
    let receipt = service
        .create(
            staff(&db.pool, db.actor).await,
            Uuid::now_v7(),
            db.decision(Category::Suspension, false).await?,
        )
        .await?;
    assert!(matches!(db.ticket().await, Err(Error::Denied)));
    assert!(matches!(
        service
            .revoke(
                staff(&db.pool, db.actor).await,
                Uuid::now_v7(),
                receipt.id,
                9
            )
            .await,
        Err(Error::Conflict)
    ));
    service
        .revoke(
            staff(&db.pool, db.actor).await,
            Uuid::now_v7(),
            receipt.id,
            1,
        )
        .await?;
    db.ticket().await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 4);
    let leaked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log WHERE after::text LIKE '%Private evidence%')",
    )
    .fetch_one(&db.pool)
    .await?;
    assert!(!leaked);
    db.cleanup().await
}

#[tokio::test]
async fn db_permanent_decision_requires_distinct_current_authorized_reviewer() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let service = db.service();
    let receipt = service
        .create(
            staff(&db.pool, db.actor).await,
            Uuid::now_v7(),
            db.decision(Category::Suspension, true).await?,
        )
        .await?;
    assert!(receipt.pending);
    db.ticket().await?;
    assert!(matches!(
        service
            .approve(
                staff(&db.pool, db.actor).await,
                Uuid::now_v7(),
                receipt.id,
                1
            )
            .await,
        Err(Error::Denied)
    ));
    assert!(
        service
            .approve(
                staff(&db.pool, db.target).await,
                Uuid::now_v7(),
                receipt.id,
                1
            )
            .await
            .is_err()
    );
    let approved = service
        .approve(
            staff(&db.pool, db.reviewer).await,
            Uuid::now_v7(),
            receipt.id,
            1,
        )
        .await?;
    assert_eq!(approved.version, 2);
    assert!(!approved.pending);
    assert!(matches!(db.ticket().await, Err(Error::Denied)));
    assert!(matches!(
        service
            .approve(
                staff(&db.pool, db.reviewer).await,
                Uuid::now_v7(),
                receipt.id,
                1
            )
            .await,
        Err(Error::Conflict)
    ));
    db.cleanup().await
}

#[tokio::test]
async fn db_bad_input_mfa_permission_and_disabled_feature_have_no_effect() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let decision = db.decision(Category::Warning, false).await?;
    let mut bad = decision.clone();
    bad.expires_at_ms = Some(bad.effective_at_ms);
    assert!(matches!(
        db.service()
            .create(staff(&db.pool, db.actor).await, Uuid::now_v7(), bad)
            .await,
        Err(Error::InvalidInput)
    ));
    let mut context = staff(&db.pool, db.actor).await;
    context.mfa_verified = false;
    assert!(
        db.service()
            .create(context, Uuid::now_v7(), decision.clone())
            .await
            .is_err()
    );
    // Staff MFA cannot be disabled through a trusted context's optional flag.
    context.require_staff_mfa = false;
    assert!(
        db.service()
            .create(context, Uuid::now_v7(), decision.clone())
            .await
            .is_err()
    );
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(db.actor)
        .execute(&db.pool)
        .await?;
    assert!(
        db.service()
            .create(
                staff(&db.pool, db.actor).await,
                Uuid::now_v7(),
                decision.clone()
            )
            .await
            .is_err()
    );
    assert!(matches!(
        Service::new(db.pool.clone(), Features::default())
            .create(staff(&db.pool, db.reviewer).await, Uuid::now_v7(), decision)
            .await,
        Err(Error::Disabled)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM sanctions")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    db.cleanup().await
}

#[tokio::test]
async fn db_suspension_boundaries_overlap_and_account_state_deny() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let service = db.service();
    let mut expired = db.decision(Category::Suspension, false).await?;
    expired.effective_at_ms -= 60000;
    expired.expires_at_ms = Some(db.now().await? - 1);
    service
        .create(staff(&db.pool, db.actor).await, Uuid::now_v7(), expired)
        .await?;
    db.ticket().await?;
    let mut future = db.decision(Category::Suspension, false).await?;
    future.effective_at_ms += 30000;
    service
        .create(staff(&db.pool, db.actor).await, Uuid::now_v7(), future)
        .await?;
    db.ticket().await?;
    let a = service
        .create(
            staff(&db.pool, db.actor).await,
            Uuid::now_v7(),
            db.decision(Category::Suspension, false).await?,
        )
        .await?;
    service
        .create(
            staff(&db.pool, db.actor).await,
            Uuid::now_v7(),
            db.decision(Category::Suspension, false).await?,
        )
        .await?;
    service
        .revoke(staff(&db.pool, db.actor).await, Uuid::now_v7(), a.id, 1)
        .await?;
    assert!(matches!(db.ticket().await, Err(Error::Denied)));
    for status in ["suspended", "closed", "pending_verification"] {
        sqlx::query("UPDATE accounts SET status=$2 WHERE id=$1")
            .bind(db.target)
            .bind(status)
            .execute(&db.pool)
            .await?;
        assert!(matches!(db.ticket().await, Err(Error::Denied)));
    }
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        require_game_access(&mut tx, Uuid::now_v7(), ENABLED).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        require_game_access(&mut tx, db.target, Features::default()).await,
        Err(Error::Disabled)
    ));
    tx.rollback().await?;
    db.cleanup().await
}

#[derive(Debug)]
struct Authority(Uuid);
impl AdmissionAuthority for Authority {
    fn redeem<'a>(
        &'a self,
        _: &'a mut sqlx::PgConnection,
        _: &'a admission::AdmissionRequest,
    ) -> admission::Future<'a, admission::AuthorizedAccount> {
        Box::pin(async move {
            Ok(admission::AuthorizedAccount {
                id: self.0,
                security_generation: 1,
            })
        })
    }
    fn validate_replay<'a>(
        &'a self,
        _: &'a mut sqlx::PgConnection,
        _: &'a admission::AdmissionRequest,
        _: &'a [u8],
    ) -> admission::Future<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn issue<'a>(
        &'a self,
        connection: &'a mut sqlx::PgConnection,
        _: &'a admission::AdmissionRequest,
        _: admission::AuthorizedAccount,
    ) -> admission::Future<'a, admission::Material> {
        Box::pin(async move {
            let now: i64 = sqlx::query_scalar(
                "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
            )
            .fetch_one(connection)
            .await
            .map_err(|_| admission::Error::Unavailable)?;
            Ok(admission::Material {
                world_id: Uuid::now_v7(),
                channel_id: Uuid::now_v7(),
                endpoint: admission::Endpoint {
                    host: "game.example.invalid".into(),
                    port: 7172,
                    tls_server_name: "game.example.invalid".into(),
                    alpn: "oteryn-game/1".into(),
                    protocol_major: 1,
                    transport_profile: 1,
                },
                token: "synthetic.header.signature".into(),
                expires_at_ms: now + 20000,
            })
        })
    }
}
fn request(attempt: Uuid) -> Result<admission::AdmissionRequest, admission::Error> {
    admission::AdmissionRequest::decode(format!(r#"{{"protocol_version":2,"game_login_ticket":"synthetic-ticket","attempt_ref":"{attempt}","character_id":"{}","channel_id":null,"offer":{{"client_build":"0.1.0+test","client_platform":"windows","transports":[{{"protocol_major":1,"transport_profile":1,"alpn":"oteryn-game/1"}}]}}}}"#,Uuid::now_v7()).as_bytes())
}
#[tokio::test]
async fn db_admission_fresh_and_replay_recheck_suspension() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let authority = GuardedAdmission::new(Authority(db.target), ENABLED);
    let attempt = Uuid::now_v7();
    let request = request(attempt)?;
    sqlx::query("INSERT INTO native_admissions(attempt_ref,ticket_hash,request_digest,account_id,response_body,expires_at_ms) VALUES ($1,$2,$2,$3,$4,1)")
        .bind(attempt).bind(vec![0u8;32]).bind(db.target).bind(vec![0u8]).execute(&db.pool).await?;
    let mut tx = db.pool.begin().await?;
    authority.redeem(&mut tx, &request).await?;
    authority
        .validate_replay(&mut tx, &request, b"synthetic-response")
        .await?;
    assert_eq!(
        AdmissionAccounts(ENABLED).state(&mut tx, db.target).await?,
        admission::AccountState::Active
    );
    tx.rollback().await?;
    db.service()
        .create(
            staff(&db.pool, db.actor).await,
            Uuid::now_v7(),
            db.decision(Category::Suspension, false).await?,
        )
        .await?;
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        authority.redeem(&mut tx, &request).await,
        Err(admission::Error::SecurityDenied)
    ));
    assert!(matches!(
        authority
            .validate_replay(&mut tx, &request, b"synthetic-response")
            .await,
        Err(admission::Error::SecurityDenied)
    ));
    assert_eq!(
        AdmissionAccounts(ENABLED).state(&mut tx, db.target).await?,
        admission::AccountState::Suspended
    );
    tx.rollback().await?;
    db.cleanup().await
}

#[tokio::test]
async fn db_access_transaction_serializes_suspension_and_rolls_back_ticket_failure() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let result: Result<(), Error> =
        ticket_transaction(&db.pool, db.target, ENABLED, |connection| {
            Box::pin(async move {
                sqlx::query("INSERT INTO fixture_issued_tickets VALUES ($1)")
                    .bind(Uuid::now_v7())
                    .execute(connection)
                    .await?;
                Err(Error::Denied)
            })
        })
        .await;
    assert!(result.is_err());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM fixture_issued_tickets")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    let mut ticket_tx = db.pool.begin().await?;
    require_game_access(&mut ticket_tx, db.target, ENABLED).await?;
    let mut writer = db.pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout='50ms'")
        .execute(&mut *writer)
        .await?;
    // Every sanctions writer must take this exclusive account lock first.
    assert!(
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(db.target)
            .execute(&mut *writer)
            .await
            .is_err()
    );
    writer.rollback().await?;
    ticket_tx.rollback().await?;
    db.service()
        .create(
            staff(&db.pool, db.actor).await,
            Uuid::now_v7(),
            db.decision(Category::Suspension, false).await?,
        )
        .await?;
    assert!(matches!(db.ticket().await, Err(Error::Denied)));
    db.cleanup().await
}

fn admission_test_app(db: &Database) -> Result<axum::Router, Box<dyn std::error::Error>> {
    use sha2::{Digest, Sha256};

    let path = std::env::temp_dir().join(format!("sanctions-service-{}", Uuid::now_v7()));
    std::fs::write(&path, hex::encode(Sha256::digest(b"synthetic-service")))?;
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    let tokens = admission::ServiceTokens::from_files(&path, None)?;
    std::fs::remove_file(path)?;
    Ok(admission_router(
        db.pool.clone(),
        admission::AdmissionConfig {
            enabled: true,
            tokens: Some(tokens),
            ..Default::default()
        },
        Authority(db.target),
        ENABLED,
    ))
}

fn admission_test_request(
    character: Uuid,
    attempt: Uuid,
) -> Result<axum::http::Request<axum::body::Body>, axum::http::Error> {
    let body = format!(
        r#"{{"protocol_version":2,"game_login_ticket":"synthetic-ticket-{attempt}","attempt_ref":"{attempt}","character_id":"{character}","channel_id":null,"offer":{{"client_build":"0.1.0+test","client_platform":"windows","transports":[{{"protocol_major":1,"transport_profile":1,"alpn":"oteryn-game/1"}}]}}}}"#
    );
    axum::http::Request::post("/internal/v1/game-auth/native-admissions")
        .header("authorization", "Bearer synthetic-service")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body))
}

#[tokio::test]
async fn db_http_admission_success_then_suspension_denies_fresh_and_replay() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let app = admission_test_app(&db)?;
    let attempt = Uuid::now_v7();
    let send = |id| admission_test_request(db.target, id);
    assert_eq!(
        app.clone().oneshot(send(attempt)?).await?.status(),
        StatusCode::OK
    );
    db.service()
        .create(
            staff(&db.pool, db.actor).await,
            Uuid::now_v7(),
            db.decision(Category::Suspension, false).await?,
        )
        .await?;
    for id in [attempt, Uuid::now_v7()] {
        let response = app.clone().oneshot(send(id)?).await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            to_bytes(response.into_body(), 6144).await?.as_ref(),
            admission::Error::SecurityDenied.body(Some(&id.to_string()))
        );
    }
    assert_eq!(
        app.clone()
            .oneshot(
                Request::post("/internal/v1/game-auth/native-admissions")
                    .header("authorization", "Bearer synthetic-service")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))?,
            )
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM native_admissions")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    drop(app);
    db.cleanup().await
}

#[tokio::test]
async fn db_http_admission_after_expiry_survives_delayed_revocation_cutoff() -> TestResult {
    use axum::http::StatusCode;
    use oteryn_identity::security_revocations::{Page, read_page};
    use tower::ServiceExt;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    for version in [
        20261111231501,
        20261118120000,
        20261128120900,
        20261220121130,
    ] {
        let migration = oteryn_db::MIGRATOR
            .iter()
            .find(|entry| entry.version == version)
            .ok_or("security revocation migration missing")?;
        sqlx::raw_sql(migration.sql.as_ref())
            .execute(&db.pool)
            .await?;
    }
    let app = admission_test_app(&db)?;
    let send = |id| admission_test_request(db.target, id);
    let pre = Uuid::now_v7();
    let post = Uuid::now_v7();
    assert_eq!(
        app.clone().oneshot(send(pre)?).await?.status(),
        StatusCode::OK
    );
    let mut decision = db.decision(Category::Suspension, false).await?;
    decision.effective_at_ms = db.now().await? + 500;
    decision.expires_at_ms = Some(decision.effective_at_ms + 1000);
    let receipt = db
        .service()
        .create(staff(&db.pool, db.actor).await, Uuid::now_v7(), decision)
        .await?;
    sqlx::query("SELECT pg_sleep(greatest(0, extract(epoch FROM effective_at - clock_timestamp()))) FROM sanctions WHERE id=$1")
        .bind(receipt.id).execute(&db.pool).await?;
    assert_eq!(
        app.clone().oneshot(send(post)?).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    sqlx::query("SELECT pg_sleep(greatest(0, extract(epoch FROM expires_at - clock_timestamp()))) FROM sanctions WHERE id=$1")
        .bind(receipt.id).execute(&db.pool).await?;
    assert_eq!(
        app.clone().oneshot(send(post)?).await?.status(),
        StatusCode::OK
    );
    assert_eq!(app.oneshot(send(post)?).await?.status(), StatusCode::OK);

    let durable_admissions: Vec<(Uuid, i64, i64)> = sqlx::query_as(
        "SELECT attempt_ref, security_generation, floor(extract(epoch FROM created_at)*1000)::bigint
         FROM native_admissions WHERE account_id=$1 ORDER BY created_at",
    ).bind(db.target).fetch_all(&db.pool).await?;
    let [
        (older, old_generation, old_at),
        (newer, new_generation, new_at),
    ] = durable_admissions.as_slice()
    else {
        return Err("expected two committed admissions".into());
    };
    assert_eq!((*older, *newer), (pre, post));
    assert_eq!(old_generation, new_generation);
    let response: serde_json::Value = serde_json::from_slice(
        &read_page(
            &db.pool,
            Page {
                after: None,
                limit: 10,
            },
        )
        .await?,
    )?;
    let revocation = &response["items"][0];
    assert_eq!(revocation["account_id"], db.target.to_string());
    assert_eq!(revocation["cause"], 3);
    assert_eq!(revocation["native_security_generation"], *new_generation);
    let cutoff = revocation["effective_at_ms"]
        .as_i64()
        .ok_or("missing cutoff")?;
    assert!(*old_at < cutoff && cutoff < *new_at);
    db.cleanup().await
}

#[tokio::test]
async fn db_unknown_sanction_state_and_unavailable_storage_never_authorize() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let receipt = db
        .service()
        .create(
            staff(&db.pool, db.actor).await,
            Uuid::now_v7(),
            db.decision(Category::Warning, false).await?,
        )
        .await?;
    // Simulate a newer/unsupported database vocabulary; unknown is not absence.
    sqlx::raw_sql("ALTER TABLE sanctions DROP CONSTRAINT sanctions_status_check")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE sanctions SET status='unknown' WHERE id=$1")
        .bind(receipt.id)
        .execute(&db.pool)
        .await?;
    assert!(matches!(db.ticket().await, Err(Error::Denied)));
    sqlx::raw_sql("ALTER TABLE sanctions RENAME TO unavailable_sanctions")
        .execute(&db.pool)
        .await?;
    assert!(matches!(db.ticket().await, Err(Error::Storage(_))));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM fixture_issued_tickets")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    db.cleanup().await
}

fn intent(account: Uuid, action: SanctionAction, character: Option<Uuid>) -> SanctionIntent {
    SanctionIntent {
        account,
        sanction_id: Uuid::now_v7(),
        character,
        action,
    }
}
async fn apply(db: &Database, intent: &SanctionIntent) -> Result<SanctionReceipt, Error> {
    let mut tx = db.pool.begin().await?;
    let receipt = db.service().allocate_and_record(&mut tx, intent).await?;
    tx.commit().await?;
    Ok(receipt)
}
async fn state(db: &Database, character: Option<Uuid>) -> Result<EffectiveState, Error> {
    let mut connection = db.pool.acquire().await?;
    db.service()
        .effective_state(&mut connection, db.target, character)
        .await
}

#[tokio::test]
async fn db_revision_concurrent_allocation_and_caller_rollback() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let pool = db.pool.clone();
        let target = db.target;
        tasks.spawn(async move {
            let service = Service::new(pool.clone(), ENABLED);
            let mut tx = pool.begin().await?;
            let receipt = service
                .allocate_and_record(&mut tx, &intent(target, SanctionAction::Warning, None))
                .await?;
            tx.commit().await?;
            Ok::<_, Error>(receipt.revision)
        });
    }
    let mut revisions = Vec::new();
    while let Some(result) = tasks.join_next().await {
        revisions.push(result??);
    }
    revisions.sort_unstable();
    assert_eq!(revisions, (1..=16).collect::<Vec<_>>());
    let ban = intent(
        db.target,
        SanctionAction::Ban {
            expires_at_ms: None,
        },
        None,
    );
    let mut tx = db.pool.begin().await?;
    assert_eq!(
        db.service()
            .allocate_and_record(&mut tx, &ban)
            .await?
            .revision,
        17
    );
    assert_eq!(
        db.service()
            .effective_state(&mut tx, db.target, None)
            .await?
            .bans
            .len(),
        1
    );
    tx.rollback().await?;
    assert_eq!(state(&db, None).await?.revision, 16);
    assert!(state(&db, None).await?.bans.is_empty());
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM support_sanction_revisions WHERE account_id=$1")
            .bind(db.target)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(count, 16);
    assert_eq!(apply(&db, &ban).await?.revision, 17);
    assert!(matches!(db.ticket().await, Err(Error::Denied)));
    db.cleanup().await
}

#[tokio::test]
async fn db_revision_permanent_unban_stale_and_conflicting_replay() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let ban = intent(
        db.target,
        SanctionAction::Ban {
            expires_at_ms: None,
        },
        None,
    );
    assert_eq!(apply(&db, &ban).await?.revision, 1);
    let mut tx = db.pool.begin().await?;
    assert_eq!(
        db.service()
            .record_at_revision(&mut tx, &ban, 1)
            .await?
            .revision,
        1
    );
    let mut conflicting = ban.clone();
    conflicting.action = SanctionAction::Unban;
    assert!(matches!(
        db.service()
            .record_at_revision(&mut tx, &conflicting, 1)
            .await,
        Err(Error::RevisionConflict)
    ));
    tx.rollback().await?;
    let current = state(&db, None).await?;
    assert_eq!(current.bans[0].sanction_id, ban.sanction_id);
    assert_eq!(current.bans[0].expires_at_ms, None);
    apply(&db, &conflicting).await?;
    assert!(state(&db, None).await?.bans.is_empty());
    db.ticket().await?;
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        db.service().record_at_revision(&mut tx, &ban, 1).await,
        Err(Error::StaleRevision)
    ));
    assert!(matches!(
        db.service()
            .record_at_revision(
                &mut tx,
                &intent(db.target, SanctionAction::Warning, None),
                1
            )
            .await,
        Err(Error::RevisionConflict)
    ));
    assert!(matches!(
        db.service().record_at_revision(&mut tx, &ban, 4).await,
        Err(Error::InvalidInput)
    ));
    tx.rollback().await?;
    assert!(state(&db, None).await?.bans.is_empty());
    db.cleanup().await
}

#[tokio::test]
async fn db_revision_expiry_uses_database_clock_even_in_old_transaction() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut tx = db.pool.begin().await?;
    // Establish transaction time before the decision and expiry.
    sqlx::query("SELECT now()").execute(&mut *tx).await?;
    let expired = intent(
        db.target,
        SanctionAction::Ban {
            expires_at_ms: Some(db.now().await? - 1),
        },
        None,
    );
    assert!(matches!(
        db.service().allocate_and_record(&mut tx, &expired).await,
        Err(Error::InvalidInput)
    ));
    tx.rollback().await?;
    let temporary = intent(
        db.target,
        SanctionAction::Ban {
            expires_at_ms: Some(db.now().await? + 2000),
        },
        None,
    );
    apply(&db, &temporary).await?;
    let mut tx = db.pool.begin().await?;
    assert_eq!(
        db.service()
            .effective_state(&mut tx, db.target, None)
            .await?
            .bans
            .len(),
        1
    );
    // Database sleep makes this independent of the application host's clock.
    sqlx::query("SELECT pg_sleep(2.1)")
        .execute(&mut *tx)
        .await?;
    assert!(
        db.service()
            .effective_state(&mut tx, db.target, None)
            .await?
            .bans
            .is_empty()
    );
    tx.rollback().await?;
    db.ticket().await?;
    assert_eq!(state(&db, None).await?.revision, 1);
    db.cleanup().await
}

#[tokio::test]
async fn db_revision_namelock_is_character_scoped_and_notation_is_staff_only() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let character = Uuid::now_v7();
    let other = Uuid::now_v7();
    let lock = intent(
        db.target,
        SanctionAction::Namelock {
            expires_at_ms: None,
        },
        Some(character),
    );
    apply(&db, &lock).await?;
    assert_eq!(state(&db, Some(character)).await?.namelocks.len(), 1);
    assert!(state(&db, Some(other)).await?.namelocks.is_empty());
    assert!(state(&db, None).await?.namelocks.is_empty());
    for character in [None, Some(character)] {
        apply(&db, &intent(db.target, SanctionAction::Notation, character)).await?;
    }
    apply(&db, &intent(db.target, SanctionAction::Warning, None)).await?;
    let current = state(&db, Some(character)).await?;
    assert_eq!(current.namelocks.len(), 1);
    assert!(current.bans.is_empty());
    db.ticket().await?;
    let lift = SanctionIntent {
        action: SanctionAction::LiftNamelock,
        ..lock.clone()
    };
    let wrong = SanctionIntent {
        character: Some(other),
        ..lift.clone()
    };
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        db.service().allocate_and_record(&mut tx, &wrong).await,
        Err(Error::Conflict)
    ));
    tx.rollback().await?;
    apply(&db, &lift).await?;
    assert!(state(&db, Some(character)).await?.namelocks.is_empty());
    assert_eq!(state(&db, None).await?.revision, 5);
    db.cleanup().await
}

#[tokio::test]
async fn db_revision_bounds_and_invalid_lifts_do_not_allocate() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    for action in [SanctionAction::Unban, SanctionAction::LiftNamelock] {
        let character = matches!(action, SanctionAction::LiftNamelock).then(Uuid::now_v7);
        let mut tx = db.pool.begin().await?;
        assert!(matches!(
            db.service()
                .allocate_and_record(&mut tx, &intent(db.target, action, character))
                .await,
            Err(Error::NotFound)
        ));
        tx.rollback().await?;
    }
    let warning = intent(db.target, SanctionAction::Warning, None);
    let mut tx = db.pool.begin().await?;
    for revision in [0, MAX_SANCTION_REVISION + 1] {
        assert!(matches!(
            db.service()
                .record_at_revision(&mut tx, &warning, revision)
                .await,
            Err(Error::InvalidInput)
        ));
    }
    sqlx::query("INSERT INTO support_sanction_counters VALUES ($1,$2)")
        .bind(db.target)
        .bind(MAX_SANCTION_REVISION - 1)
        .execute(&mut *tx)
        .await?;
    assert_eq!(
        db.service()
            .allocate_and_record(&mut tx, &warning)
            .await?
            .revision,
        MAX_SANCTION_REVISION
    );
    assert!(matches!(
        db.service()
            .allocate_and_record(&mut tx, &intent(db.target, SanctionAction::Warning, None))
            .await,
        Err(Error::RevisionExhausted)
    ));
    tx.rollback().await?;
    assert_eq!(apply(&db, &warning).await?.revision, 1);
    db.cleanup().await
}

#[tokio::test]
async fn db_revision_newer_expired_state_never_restores_older_permanent_state() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let character = Uuid::now_v7();
    let ban = intent(
        db.target,
        SanctionAction::Ban {
            expires_at_ms: None,
        },
        None,
    );
    let lock = intent(
        db.target,
        SanctionAction::Namelock {
            expires_at_ms: None,
        },
        Some(character),
    );
    apply(&db, &ban).await?;
    apply(&db, &lock).await?;
    let end = db.now().await? + 2000;
    let newer_ban = SanctionIntent {
        action: SanctionAction::Ban {
            expires_at_ms: Some(end),
        },
        ..ban.clone()
    };
    let newer_lock = SanctionIntent {
        action: SanctionAction::Namelock {
            expires_at_ms: Some(end),
        },
        ..lock.clone()
    };
    apply(&db, &newer_ban).await?;
    apply(&db, &newer_lock).await?;
    let current = state(&db, Some(character)).await?;
    assert_eq!(current.bans[0].revision, 3);
    assert_eq!(current.namelocks[0].revision, 4);
    sqlx::query("SELECT pg_sleep(2.1)")
        .execute(&db.pool)
        .await?;
    let current = state(&db, Some(character)).await?;
    assert!(current.bans.is_empty() && current.namelocks.is_empty());
    assert_eq!(current.revision, 4);
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        db.service().record_at_revision(&mut tx, &ban, 1).await,
        Err(Error::StaleRevision)
    ));
    tx.rollback().await?;
    // Counters belong to accounts, not characters or server sessions.
    let other = intent(db.reviewer, SanctionAction::Warning, None);
    assert_eq!(apply(&db, &other).await?.revision, 1);
    assert_eq!(state(&db, Some(character)).await?.revision, 4);
    db.cleanup().await
}

#[tokio::test]
async fn db_effective_state_refuses_oversized_materialization() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut tx = db.pool.begin().await?;
    for _ in 0..1001 {
        let ban = intent(
            db.target,
            SanctionAction::Ban {
                expires_at_ms: None,
            },
            None,
        );
        db.service().allocate_and_record(&mut tx, &ban).await?;
    }
    tx.commit().await?;
    assert!(matches!(state(&db, None).await, Err(Error::Conflict)));
    db.cleanup().await
}

#[tokio::test]
async fn lk_sanction_authorization_with_one_available_connection() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let decision = db.decision(Category::Warning, false).await?;
    let mut held = Vec::new();
    for _ in 0..7 {
        held.push(db.pool.acquire().await?);
    }
    let receipt = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        db.service()
            .create(staff(&db.pool, db.actor).await, Uuid::now_v7(), decision),
    )
    .await??;
    assert!(!receipt.pending);
    drop(held);
    db.cleanup().await?;
    eprintln!(
        "lk_sanction_authorization_with_one_available_connection duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_legacy_sanctions_lock_accounts_before_rbac() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut sanction = Uuid::nil();
    for phase in 0..3 {
        let mut blocker = db.pool.begin().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(db.target)
            .fetch_one(&mut *blocker)
            .await?;
        let service = db.service();
        let decision = db.decision(Category::Warning, true).await?;
        let actor = if phase == 1 { db.reviewer } else { db.actor };
        let id = sanction;
        let context = staff(&db.pool, actor).await;
        let operation = tokio::spawn(async move {
            match phase {
                0 => service.create(context, Uuid::now_v7(), decision).await,
                1 => service.approve(context, Uuid::now_v7(), id, 1).await,
                _ => service.revoke(context, Uuid::now_v7(), id, 2).await,
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2),async {
            loop {
                let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))").bind(pid).fetch_one(&db.pool).await?;
                if blocked {return Ok::<_,sqlx::Error>(());}
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await??;
        // A mutation waiting on its target must not already own the RBAC fence.
        let mut probe = db.pool.begin().await?;
        let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(71010)")
            .fetch_one(&mut *probe)
            .await?;
        probe.rollback().await?;
        blocker.rollback().await?;
        let receipt = operation.await??;
        assert!(
            free,
            "phase {phase} held RBAC while waiting on its target account"
        );
        sanction = receipt.id;
    }
    db.cleanup().await?;
    eprintln!(
        "postgres_legacy_sanctions_lock_accounts_before_rbac duration: {:?}",
        started.elapsed()
    );
    Ok(())
}
