#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use crate::rbac::{AccountState, AccountStateUnavailable};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    response::Response,
};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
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
    for moderator_notes in ["", " \t\n"] {
        assert_eq!(
            Command::Moderate {
                status: "reviewing".into(),
                public_outcome: String::new(),
                moderator_notes: moderator_notes.into(),
            }
            .validate(),
            Err(Error::Invalid)
        );
    }
    assert_eq!(
        Command::Moderate {
            status: "reviewing".into(),
            public_outcome: String::new(),
            moderator_notes: "Reviewing the report evidence".into(),
        }
        .validate(),
        Ok(())
    );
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
#[test]
fn report_verification_and_sanction_linking_allow_reviewing() {
    for command in [
        Command::VerifyReportTarget {
            target: Uuid::now_v7(),
        },
        Command::LinkSanction {
            sanction: Uuid::now_v7(),
            public_outcome: "The restriction was confirmed".into(),
        },
    ] {
        assert_eq!(command.transition("submitted"), Ok(()));
        assert_eq!(command.transition("reviewing"), Ok(()));
        assert_eq!(command.transition("resolved"), Err(Error::Conflict));
        assert_eq!(command.transition("under_review"), Err(Error::Conflict));
    }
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
struct TestBackend(bool, Option<EnforcementOutcome>);
impl Backend for TestBackend {
    fn game_sanction_issuer(&self) -> Option<&dyn GameSanctionIssuer> {
        self.0.then_some(self)
    }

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
        let outcome = self.1.clone().ok_or(Error::NotFound)?;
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
                confirmed: crate::console::enforcement::StateLabel::Unconfirmed,
                managed_by_console: false,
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

impl GameSanctionIssuer for TestBackend {
    fn profiles(&self) -> &[GameSanctionProfile] {
        &[GameSanctionProfile::Mute]
    }

    fn issue<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        context: CheckContext,
        request_key: Uuid,
        sanction: &'a GameSanction,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async move {
            let inserted =
                sqlx::query("INSERT INTO support_game_probe VALUES ($1,$2) ON CONFLICT DO NOTHING")
                    .bind(request_key)
                    .bind(sanction.profile.as_str())
                    .execute(&mut **tx)
                    .await
                    .map_err(|_| Error::Unavailable)?;
            if inserted.rows_affected() != 1 {
                return Err(Error::Conflict);
            }
            audit::append(
                tx,
                Entry {
                    context: AuditContext {
                        actor: Some(context.account),
                        request_id: request_key,
                    },
                    action: "support.game_issuance_probe",
                    target: &sanction.character.to_string(),
                    before: serde_json::Value::Null,
                    after: serde_json::json!({"profile":sanction.profile.as_str()}),
                },
            )
            .await
            .map_err(|_| Error::Unavailable)?;
            Ok(())
        })
    }
}

async fn assert_game_issuance_dispatch(
    pool: &PgPool,
    auth: &Authorizer<Active>,
    context: CheckContext,
) {
    sqlx::query("CREATE TABLE support_game_probe (request_key uuid PRIMARY KEY, profile text)")
        .execute(pool)
        .await
        .unwrap();
    let key = Uuid::now_v7();
    let sanction = GameSanction {
        profile: GameSanctionProfile::Mute,
        target: Uuid::now_v7(),
        character: Uuid::now_v7(),
        reason_code: NonZeroU16::MIN,
        public_reason: "Chat moderation".into(),
        moderator_notes: String::new(),
        effective_at: 2_000_000_000,
        expires_at: 2_000_000_300,
    };
    let unsupported = Command::IssueGameSanction(GameSanction {
        profile: GameSanctionProfile::Jail,
        ..sanction.clone()
    });
    let command = Command::IssueGameSanction(sanction);
    assert_eq!(
        execute(
            pool,
            auth,
            &TestBackend(false, None),
            context,
            key,
            1,
            &command
        )
        .await,
        Err(Error::NotFound)
    );
    assert_eq!(
        execute(
            pool,
            auth,
            &TestBackend(true, None),
            context,
            key,
            1,
            &unsupported
        )
        .await,
        Err(Error::NotFound)
    );
    assert_eq!(
        execute(
            pool,
            auth,
            &TestBackend(true, None),
            context,
            key,
            2,
            &command
        )
        .await,
        Err(Error::Invalid)
    );
    let unverified = CheckContext {
        mfa_verified: false,
        ..context
    };
    assert_eq!(
        execute(
            pool,
            auth,
            &TestBackend(true, None),
            unverified,
            key,
            1,
            &command
        )
        .await,
        Err(Error::Denied)
    );
    assert_eq!(
        execute(
            pool,
            auth,
            &TestBackend(true, None),
            context,
            key,
            1,
            &command
        )
        .await,
        Ok(())
    );
    assert_eq!(
        execute(
            pool,
            auth,
            &TestBackend(true, None),
            context,
            key,
            1,
            &command
        )
        .await,
        Err(Error::Conflict)
    );
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT request_key,profile FROM support_game_probe")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(rows, [(key, "MUTE".into())]);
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
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active','en',now())")
        .bind(actor).bind(format!("{actor}@support-test.invalid")).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO account_roles (account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&pool).await.unwrap();
    let auth = Authorizer::new(pool.clone(), Active);
    let backend = TestBackend::default();
    let proof = crate::test_staff::proof(&pool, actor).await.unwrap();
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(proof),
    };
    assert_game_issuance_dispatch(&pool, &auth, context).await;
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
    let without_mfa = CheckContext {
        mfa_verified: false,
        session_proof: None,
        ..context
    };
    let denied = CheckContext {
        account: Uuid::now_v7(),
        session_proof: None,
        ..context
    };
    assert_eq!(
        execute(&pool, &auth, &backend, without_mfa, id, 1, &command).await,
        Err(Error::Denied)
    );
    assert_eq!(
        execute(&pool, &auth, &backend, denied, id, 1, &command).await,
        Err(Error::Denied)
    );
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(actor)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        execute(&pool, &auth, &backend, context, id, 1, &command).await,
        Err(Error::Denied)
    );
    sqlx::query("INSERT INTO account_roles (account_id,role_id) SELECT $1,id FROM roles WHERE key='game_support'")
        .bind(actor).execute(&pool).await.unwrap();
    auth.check(context, Permission::Access).await.unwrap();
    assert_eq!(
        execute(&pool, &auth, &backend, context, id, 1, &command).await,
        Err(Error::Denied)
    );
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('support_ticket_only') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,$2)")
        .bind(role)
        .bind(Permission::ManageSupportTickets.as_str())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE account_roles SET role_id=$1 WHERE account_id=$2")
        .bind(role)
        .bind(actor)
        .execute(&pool)
        .await
        .unwrap();
    auth.check(context, Permission::ManageSupportTickets)
        .await
        .unwrap();
    assert_eq!(
        execute(&pool, &auth, &backend, context, id, 1, &command).await,
        Err(Error::Denied)
    );
    sqlx::query("INSERT INTO account_roles (account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&pool).await.unwrap();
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
    sqlx::query("DELETE FROM account_mfa_tokens WHERE token_hash=$1")
        .bind(proof.grant_hash.as_slice())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        execute(&pool, &auth, &backend, context, id, 1, &command).await,
        Err(Error::Denied)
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
    use tower::ServiceExt;

    let (proof, cookie) = crate::test_staff::proof_with_cookie(pool, actor)
        .await
        .unwrap();
    let csrf: String = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
        .bind(proof.session_hash.as_slice())
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_support")
        .execute(pool)
        .await
        .unwrap();

    let app =
        |enabled, outcome| {
            web::configured_router_from(pool.clone(), TestBackend(false, outcome), &|key| match key
            {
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
                .header("cookie", &cookie)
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
                .header("cookie", &cookie)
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
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(actor)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='support'",
    )
    .bind(actor)
    .execute(pool)
    .await
    .unwrap();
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

const SANCTION_CREATE: &str = "/admin/moderation/enforcement/create";

#[tokio::test]
async fn postgres_game_sanction_create_offers_controls_only_to_issuers() -> BrowserTestResult {
    let Some(browser) = SanctionBrowser::open().await? else {
        return Ok(());
    };
    browser.grant("moderator").await?;
    sqlx::query("CREATE TABLE support_game_probe (request_key uuid PRIMARY KEY, profile text)")
        .execute(&browser.pool)
        .await?;
    let app = browser.app(true, true)?;
    for role in [None, Some("game_support"), Some("game_master_senior")] {
        if let Some(role) = role {
            browser.grant(role).await?;
        }
        let qualified = role == Some("game_master_senior");
        for lang in ["en", "pl"] {
            for (app, offered) in [
                (app.clone(), qualified),
                (browser.app(false, true)?, false),
                (browser.app(true, false)?, false),
            ] {
                let page = browser.request(app, SANCTION_CREATE, lang, None).await?;
                assert_eq!(page.status(), StatusCode::OK);
                let html = response_html(page).await?;
                assert!(html.contains("name=\"action\" value=\"sanction\""));
                assert_eq!(html.contains("value=\"issue_game_sanction\""), offered);
                assert_eq!(
                    html.contains(&format!(
                        "href=\"/{lang}/admin/moderation/enforcement/confirm\""
                    )),
                    offered
                );
            }
        }
    }

    let html = response_html(
        browser
            .request(app.clone(), SANCTION_CREATE, "en", None)
            .await?,
    )
    .await?;
    let (before, _) = html
        .split_once("value=\"issue_game_sanction\"")
        .ok_or("missing Game form")?;
    let (_, action) = before
        .rsplit_once("<form method=\"post\" action=\"")
        .ok_or("missing form action")?;
    let (path, _) = action.split_once('"').ok_or("invalid form action")?;
    let form = format!(
        "action=issue_game_sanction&lock_version=1&profile=MUTE&target={}&character={}&reason_code=42&public_reason=Reason&moderator_notes=&effective_at=1900000000&expires_at=1900000300",
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    for (app, form, expected) in [
        (
            browser.app(false, true)?,
            form.clone(),
            StatusCode::NOT_FOUND,
        ),
        (
            app.clone(),
            form.replace("reason_code=42", "reason_code=0"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (app.clone(), form.clone(), StatusCode::SEE_OTHER),
        (app.clone(), form, StatusCode::CONFLICT),
    ] {
        assert_eq!(
            browser
                .request(app, path, "en", Some(&form))
                .await?
                .status(),
            expected
        );
    }
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT request_key,profile FROM support_game_probe")
            .fetch_all(&browser.pool)
            .await?;
    assert_eq!(
        rows,
        [(
            path.rsplit('/')
                .next()
                .ok_or("missing request key")?
                .parse()?,
            "MUTE".into()
        )]
    );
    let audit_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='support.game_issuance_probe'",
    )
    .fetch_one(&browser.pool)
    .await?;
    assert_eq!(audit_count, 1);

    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=(SELECT id FROM roles WHERE key='game_master_senior')")
        .bind(browser.actor).execute(&browser.pool).await?;
    for lang in ["en", "pl"] {
        let html = response_html(
            browser
                .request(app.clone(), SANCTION_CREATE, lang, None)
                .await?,
        )
        .await?;
        assert!(!html.contains("issue_game_sanction"));
    }
    browser.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_game_sanction_confirmation_requires_support_enforcement() -> BrowserTestResult {
    let Some(browser) = SanctionBrowser::open().await? else {
        return Ok(());
    };
    browser.grant("game_master_senior").await?;
    let app = browser.app(true, true)?;
    let password = "current_password=fixture";
    for lang in ["en", "pl"] {
        let path = format!("/{lang}/admin/moderation/enforcement/confirm");
        for form in [None, Some(password)] {
            assert_eq!(
                browser
                    .request(app.clone(), &path, lang, form)
                    .await?
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            browser
                .request(browser.app(false, true)?, &path, lang, None)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    browser.grant("moderator").await?;
    for lang in ["en", "pl"] {
        let path = format!("/{lang}/admin/moderation/enforcement/confirm");
        for form in [None, Some(password)] {
            assert_eq!(
                browser
                    .request(app.clone(), &path, lang, form)
                    .await?
                    .status(),
                StatusCode::NO_CONTENT
            );
        }
    }
    let refusals: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='admin.access.denied'
         AND target LIKE '/%/admin/moderation/enforcement/confirm'",
    )
    .bind(browser.actor)
    .fetch_one(&browser.pool)
    .await?;
    assert_eq!(refusals, 4);
    browser.db.close().await;
    Ok(())
}

type BrowserTestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn response_html(response: Response) -> BrowserTestResult<String> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 65_536).await?.to_vec(),
    )?)
}

struct SanctionBrowser {
    _guard: oteryn_db::test_support::GlobalLockGuard,
    db: crate::rbac::tests::Database,
    pool: PgPool,
    actor: Uuid,
    cookie: String,
    csrf: String,
}

impl SanctionBrowser {
    async fn open() -> BrowserTestResult<Option<Self>> {
        let guard = oteryn_db::test_support::global_lock_guard().await?;
        let Some(db) = crate::rbac::tests::Database::open().await else {
            return Ok(None);
        };
        let pool = db.pool.clone();
        let actor = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active','en',now())")
            .bind(actor).bind(format!("{actor}@example.test"))
            .execute(&pool).await?;
        let (proof, cookie) = crate::test_staff::proof_with_cookie(&pool, actor).await?;
        let csrf = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
            .bind(proof.session_hash.as_slice())
            .fetch_one(&pool)
            .await?;
        Ok(Some(Self {
            _guard: guard.ok_or("missing PostgreSQL test guard")?,
            db,
            pool,
            actor,
            cookie,
            csrf,
        }))
    }

    async fn grant(&self, role: &str) -> BrowserTestResult {
        let inserted = sqlx::query(
            "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
        )
        .bind(self.actor)
        .bind(role)
        .execute(&self.pool)
        .await?;
        assert_eq!(inserted.rows_affected(), 1, "{role}");
        Ok(())
    }

    fn app(&self, enabled: bool, profiles: bool) -> BrowserTestResult<axum::Router> {
        let lookup = |key: &str| match key {
            "OTERYN_ADMIN_PANEL" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("12".repeat(32)),
            "PORTAL_GAME_ENFORCEMENT_ENABLED" => Some(enabled.to_string()),
            _ => None,
        };
        let pool = self.pool.clone();
        let app = web::configured_router_from(pool.clone(), TestBackend(profiles, None), &lookup)?;
        if enabled && profiles {
            // Exercise the production admin guard at the binary's identity adapter boundary.
            let confirm = axum::routing::get(|| async { StatusCode::NO_CONTENT })
                .post(|| async { StatusCode::NO_CONTENT });
            let routes =
                axum::Router::new().route("/{lang}/admin/moderation/enforcement/confirm", confirm);
            Ok(
                app.merge(crate::web::configured_game_enforcement_confirmation_from(
                    routes, pool, &lookup,
                )?),
            )
        } else {
            Ok(app)
        }
    }

    async fn request(
        &self,
        app: axum::Router,
        path: &str,
        lang: &str,
        form: Option<&str>,
    ) -> BrowserTestResult<Response> {
        let mut request = Request::builder()
            .uri(path)
            .header("host", "staff.test")
            .header("accept-language", lang)
            .header("cookie", &self.cookie);
        let body = if let Some(form) = form {
            request = request
                .method("POST")
                .header("origin", "https://staff.test")
                .header("content-type", "application/x-www-form-urlencoded");
            Body::from(format!("_csrf={}&{form}", self.csrf))
        } else {
            Body::empty()
        };
        Ok(web::with_browser_deadline(app)
            .oneshot(request.body(body)?)
            .await?)
    }
}
