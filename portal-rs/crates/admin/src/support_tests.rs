#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use crate::rbac::{AccountState, AccountStateUnavailable};
#[test]
fn transitions_success_refusal_and_bad_input() {
    let reply = Command::Reply {
        body: "hello".into(),
        internal: true,
    };
    assert_eq!(reply.transition("open"), Ok(()));
    assert_eq!(reply.transition("closed"), Err(Error::Conflict));
    assert_eq!(reply.transition("unknown"), Err(Error::Conflict));
    assert_eq!(
        Command::Reply {
            body: " ".into(),
            internal: false
        }
        .validate(),
        Err(Error::Invalid)
    );
    assert_eq!(
        Command::Reply {
            body: "a".repeat(8001),
            internal: false
        }
        .validate(),
        Err(Error::Invalid)
    );
    let report = Command::Moderate {
        status: "actioned".into(),
        public_outcome: "Reviewed".into(),
        moderator_notes: "private".into(),
    };
    assert_eq!(report.transition("submitted"), Ok(()));
    assert_eq!(report.transition("closed"), Err(Error::Conflict));
    let missing = Command::Moderate {
        status: "rejected".into(),
        public_outcome: String::new(),
        moderator_notes: String::new(),
    };
    assert_eq!(missing.validate(), Err(Error::Invalid));
    let appeal = Command::Appeal {
        appeal_status: "accepted".into(),
        appeal_outcome: "Revoked".into(),
    };
    assert_eq!(appeal.transition("requested"), Ok(()));
    assert_eq!(appeal.transition("accepted"), Err(Error::Conflict));
    assert_eq!(appeal.transition("none"), Err(Error::Conflict));
}
#[test]
fn sanction_forms_bind_valid_times_and_pending_approval() {
    let command = Command::Sanction {
        create: false,
        status: "active".into(),
        target: Uuid::now_v7(),
        category: "suspension".into(),
        public_reason: "Reason".into(),
        moderator_notes: String::new(),
        effective_at: 100,
        expires_at: Some(101),
    };
    assert_eq!(command.validate(), Ok(()));
    assert_eq!(command.transition("unknown"), Err(Error::Conflict));
    let mut creation = command.clone();
    if let Command::Sanction { create, .. } = &mut creation {
        *create = true;
    }
    assert_eq!(creation.transition("absent"), Ok(()));
    assert_eq!(creation.transition("active"), Err(Error::Conflict));

    let Command::Sanction {
        target,
        category,
        public_reason,
        moderator_notes,
        effective_at,
        ..
    } = command
    else {
        panic!()
    };
    let permanent = Command::Sanction {
        create: false,
        status: "active".into(),
        target,
        category,
        public_reason,
        moderator_notes,
        effective_at,
        expires_at: None,
    };
    assert_eq!(permanent.validate(), Ok(()));
    let mut invalid = permanent;
    if let Command::Sanction { expires_at, .. } = &mut invalid {
        *expires_at = Some(99);
    }
    assert_eq!(invalid.validate(), Err(Error::Invalid));
    assert_eq!(Command::ApproveSanction.transition("pending"), Ok(()));
    assert_eq!(
        Command::ApproveSanction.transition("active"),
        Err(Error::Conflict)
    );
}
#[tokio::test]
async fn missing_backend_denies_reads() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    assert_eq!(
        PendingSupport.list(Area::Tickets, 1).await.err(),
        Some(Error::Unavailable)
    );
    assert_eq!(
        PendingSupport
            .load(Area::Enforcement, Uuid::now_v7(), None)
            .await
            .err(),
        Some(Error::Unavailable)
    );
}
#[derive(Clone)]
struct Active;
impl AccountStateReader for Active {
    // Synthetic session authority for this fixture; production denies missing proofs.
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: oteryn_admin::rbac::CheckContext,
    ) -> std::result::Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        if let Some(proof) = context.session_proof {
            oteryn_admin::rbac::durable_session_in(connection, context.account, proof).await
        } else {
            Ok(!context.require_staff_mfa || context.mfa_verified)
        }
    }

    async fn state(&self, _: Uuid) -> Result<AccountState, AccountStateUnavailable> {
        Ok(AccountState::Active)
    }
}
#[derive(Clone, Default)]
struct TestBackend(Option<EnforcementOutcome>);
impl Backend for TestBackend {
    async fn list(&self, _: Area, _: u32) -> Result<Vec<Record>, Error> {
        Ok(vec![])
    }
    async fn load(&self, _: Area, _: Uuid, _: Option<Uuid>) -> Result<Record, Error> {
        Err(Error::NotFound)
    }
    async fn load_enforcement(
        &self,
        id: Uuid,
        _: Option<Uuid>,
    ) -> Result<(Record, Option<CharacterEnforcement>), Error> {
        let outcome = self.0.clone().ok_or(Error::NotFound)?;
        Ok((
            Record {
                id,
                version: 2,
                title: "Decision".into(),
                status: "active".into(),
                messages: vec![],
                next_message: None,
                forum_post: None,
                appeal_status: None,
                enforcement: Some(EnforcementDetails {
                    target: Uuid::now_v7(),
                    category: "MUTE".into(),
                    effective_at: 1900000000,
                    expires_at: Some(1900000060),
                }),
            },
            Some(CharacterEnforcement {
                character_id: Uuid::now_v7(),
                profile: EnforcementProfile::Mute,
                outcome,
            }),
        ))
    }

    async fn apply(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        _: CheckContext,
        _: Uuid,
        version: i64,
        command: &Command,
    ) -> Result<(serde_json::Value, serde_json::Value), Error> {
        if version != 1 {
            return Err(Error::Conflict);
        }
        command.transition(if command.area() == Area::Enforcement {
            "absent"
        } else {
            "open"
        })?;
        sqlx::query("INSERT INTO support_probe VALUES (1)")
            .execute(&mut **tx)
            .await
            .map_err(|_| Error::Unavailable)?;
        Ok((
            serde_json::json!({"version":1}),
            serde_json::json!({"version":2}),
        ))
    }
}
#[tokio::test]
async fn postgres_support_atomic_audit_and_refusal() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return;
    };
    let root = PgPool::connect(&url).await.unwrap();
    let schema = format!("t51_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await
        .unwrap();
    let search_path = format!("SET search_path TO {schema}");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |c, _| {
            let query = search_path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(query)).execute(c).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    sqlx::query("CREATE TABLE support_probe (value integer)")
        .execute(&pool)
        .await
        .unwrap();
    let actor = Uuid::now_v7();
    sqlx::query("INSERT INTO account_roles (account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&pool).await.unwrap();
    let auth = Authorizer::new(pool.clone(), Active);
    let backend = TestBackend::default();
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    let command = Command::Reply {
        body: "private".into(),
        internal: true,
    };
    let id = Uuid::now_v7();
    execute(&pool, &auth, &backend, context, id, 1, &command)
        .await
        .unwrap();
    assert_eq!(
        execute(&pool, &auth, &backend, context, id, 2, &command).await,
        Err(Error::Conflict)
    );
    let denied = CheckContext {
        account: Uuid::now_v7(),
        ..context
    };
    assert_eq!(
        execute(&pool, &auth, &backend, denied, id, 1, &command).await,
        Err(Error::Denied)
    );
    assert_eq!(
        execute(&pool, &auth, &backend, context, id, 0, &command).await,
        Err(Error::Invalid)
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='support.ticket_internal_note_added'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT reject_support CHECK (action NOT LIKE 'support.%') NOT VALID").execute(&pool).await.unwrap();
    assert_eq!(
        execute(&pool, &auth, &backend, context, id, 1, &command).await,
        Err(Error::Unavailable)
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM support_probe")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    character_enforcement_requests(&pool, actor).await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await
        .unwrap();
}

async fn character_enforcement_requests(pool: &PgPool, actor: Uuid) {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'unused','active','en',now())")
        .bind(actor).bind(format!("{actor}@local.test")).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
        .bind(actor)
        .bind([1_u8; 32].as_slice())
        .execute(pool)
        .await
        .unwrap();
    let session = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
    let grant = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
    let csrf = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) SELECT $1,account_id,generation,$2,'grant',now()+interval '1 hour' FROM account_mfa_totp WHERE account_id=$3")
        .bind(Sha256::digest(&grant).to_vec()).bind(Sha256::digest(b"unused").to_vec()).bind(actor).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,idle_expires_at,absolute_expires_at,data,csrf_token,authorization_generation) SELECT $1,id,'staff-test',now()+interval '1 hour',now()+interval '1 day',jsonb_build_object('mfa_grant',$3::text),$4,native_security_generation FROM accounts WHERE id=$2")
        .bind(Sha256::digest(&session).to_vec()).bind(actor).bind(&grant).bind(&csrf).execute(pool).await.unwrap();
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_support")
        .execute(pool)
        .await
        .unwrap();

    let app = |enabled, outcome| {
        web::configured_router_from(pool.clone(), TestBackend(outcome), &|key| match key {
            "OTERYN_ADMIN_PANEL" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("12".repeat(32)),
            "PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED" if enabled => Some("true".into()),
            _ => None,
        })
        .unwrap()
    };
    let target = Uuid::now_v7();
    let character = Uuid::now_v7();
    let path = format!("/admin/moderation/enforcement/{}", Uuid::now_v7());
    let form = format!(
        "action=character_sanction&create=true&status=active&lock_version=1&target={target}&character_id={character}&profile=MUTE&public_reason=Reason&moderator_notes=&effective_at=1900000000&expires_at=1900000060"
    );
    let post = |app: axum::Router, csrf_token: &str, form: &str| {
        app.oneshot(
            Request::post(&path)
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", format!("__Host-oteryn_session={session}"))
                .header("x-csrf-token", csrf_token)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form.to_owned()))
                .unwrap(),
        )
    };
    let enabled = app(true, None);
    for (form, expected) in [
        (form.clone(), StatusCode::SEE_OTHER),
        (
            form.replace("profile=MUTE", "profile=JAIL"),
            StatusCode::SEE_OTHER,
        ),
        (
            form.replace("create=true", "create=false")
                .replace("lock_version=1", "lock_version=2"),
            StatusCode::CONFLICT,
        ),
        (
            form.replace(&character.to_string(), &Uuid::nil().to_string()),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            form.replace("1900000060", ""),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            form.replace("1900000060", "9223372036854775807"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            post(enabled.clone(), &csrf, &form).await.unwrap().status(),
            expected
        );
    }
    assert_eq!(
        post(app(false, None), &csrf, &form).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(enabled.clone(), "wrong", &form)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let get = |app: axum::Router, path: &str| {
        app.oneshot(
            Request::get(path)
                .header("host", "staff.test")
                .header("accept-language", "en")
                .header("cookie", format!("__Host-oteryn_session={session}"))
                .body(Body::empty())
                .unwrap(),
        )
    };
    for flag in [false, true] {
        let page = get(app(flag, None), "/admin/moderation/enforcement/create")
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(page.into_body(), 65536).await.unwrap();
        let html = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(html.contains("name=\"character_id\""), flag);
        assert_eq!(html.contains("value=\"JAIL\""), flag);
    }
    let receipt = |state| {
        EnforcementOutcome::StoredResult(StoredEnforcementResult {
            state,
            receipt_revision: std::num::NonZeroU16::MIN,
            result_digest: Sha256::digest(b"test result").into(),
        })
    };
    let confirmed = "Decision confirmed by Game";
    for (outcome, label) in [
        (EnforcementOutcome::PlatformLocal, "Platform only"),
        (EnforcementOutcome::Pending, "Awaiting Game confirmation"),
        (
            receipt(EnforcementResultState::AcceptedPending),
            "Awaiting Game confirmation",
        ),
        (receipt(EnforcementResultState::Applied), confirmed),
        (
            receipt(EnforcementResultState::Rejected),
            "Game rejected the command",
        ),
    ] {
        let page = get(app(true, Some(outcome)), &path).await.unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(page.into_body(), 65536).await.unwrap();
        let html = std::str::from_utf8(&bytes).unwrap();
        assert!(html.contains(label));
        assert_eq!(html.contains(confirmed), label == confirmed);
    }
    sqlx::query(
        "UPDATE account_mfa_tokens SET expires_at=now()-interval '1 second' WHERE account_id=$1",
    )
    .bind(actor)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        post(enabled.clone(), &csrf, &form).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query(
        "UPDATE account_mfa_tokens SET expires_at=now()+interval '1 hour' WHERE account_id=$1",
    )
    .bind(actor)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE account_roles SET role_id=(SELECT id FROM roles WHERE key='support') WHERE account_id=$1")
        .bind(actor).execute(pool).await.unwrap();
    assert_eq!(
        post(enabled, &csrf, &form).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM support_probe")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(count, 3);
}

#[tokio::test]
async fn disabled_routes_hide_all_support_surfaces() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
        .unwrap();
    let app = web::router(
        pool,
        crate::web::PanelConfig::default(),
        crate::web::PendingAuthentication,
        Active,
        PendingSupport,
    );
    for path in [
        "/admin/support/tickets",
        "/admin/moderation/reports",
        "/admin/moderation/enforcement",
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header("host", "admin.example.test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
