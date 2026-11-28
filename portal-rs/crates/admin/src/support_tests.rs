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
#[derive(Clone)]
struct TestBackend(bool);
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
        command.transition("open")?;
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
        execute(pool, auth, &TestBackend(false), context, key, 1, &command).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        execute(
            pool,
            auth,
            &TestBackend(true),
            context,
            key,
            1,
            &unsupported
        )
        .await,
        Err(Error::NotFound)
    );
    assert_eq!(
        execute(pool, auth, &TestBackend(true), context, key, 2, &command).await,
        Err(Error::Invalid)
    );
    let unverified = CheckContext {
        mfa_verified: false,
        ..context
    };
    assert_eq!(
        execute(pool, auth, &TestBackend(true), unverified, key, 1, &command).await,
        Err(Error::Denied)
    );
    assert_eq!(
        execute(pool, auth, &TestBackend(true), context, key, 1, &command).await,
        Ok(())
    );
    assert_eq!(
        execute(pool, auth, &TestBackend(true), context, key, 1, &command).await,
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
    sqlx::query("INSERT INTO account_roles (account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&pool).await.unwrap();
    let auth = Authorizer::new(pool.clone(), Active);
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    assert_game_issuance_dispatch(&pool, &auth, context).await;
    let command = Command::Reply {
        body: "private".into(),
        internal: true,
    };
    let id = Uuid::now_v7();
    execute(&pool, &auth, &TestBackend(false), context, id, 1, &command)
        .await
        .unwrap();
    assert_eq!(
        execute(&pool, &auth, &TestBackend(false), context, id, 2, &command).await,
        Err(Error::Conflict)
    );
    let denied = CheckContext {
        account: Uuid::now_v7(),
        ..context
    };
    assert_eq!(
        execute(&pool, &auth, &TestBackend(false), denied, id, 1, &command).await,
        Err(Error::Denied)
    );
    assert_eq!(
        execute(&pool, &auth, &TestBackend(false), context, id, 0, &command).await,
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
        execute(&pool, &auth, &TestBackend(false), context, id, 1, &command).await,
        Err(Error::Unavailable)
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM support_probe")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await
        .unwrap();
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
