#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use crate::{
    rbac::{AccountState, AccountStateUnavailable},
    web::{PanelConfig, StaffIdentity, StaffSession},
};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use oteryn_web::session::BrowserSession;
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use tower::ServiceExt;

#[derive(Clone)]
struct Staff;
impl AccountStateReader for Staff {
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
struct Backend {
    id: Uuid,
}
impl Accounts for Backend {
    async fn search(&self, _: SearchQuery<'_>) -> Result<Vec<Account>, Error> {
        Ok(vec![self.account(self.id).await?.unwrap()])
    }
    async fn account(&self, id: Uuid) -> Result<Option<Account>, Error> {
        Ok((id == self.id).then_some(Account {
            id,
            status: "active".into(),
            locale: "pl".into(),
            email_verified: true,
        }))
    }
    async fn sessions(&self, _: Uuid) -> Result<Vec<Session>, Error> {
        Ok(vec![Session {
            kind: "web".into(),
            expires_at: "2030-01-01".into(),
        }])
    }
    async fn characters(&self, _: Uuid) -> Result<Vec<Character>, Error> {
        Ok(vec![Character {
            id: Uuid::now_v7(),
            name: "Example".into(),
            world: Uuid::now_v7(),
        }])
    }
    async fn verified(
        &self,
        c: &mut PgConnection,
        id: Uuid,
        evidence: Uuid,
    ) -> Result<bool, Error> {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM test_security WHERE account_id=$1 AND evidence=$2 AND verified AND NOT reset)").bind(id).bind(evidence).fetch_one(c).await?)
    }
    async fn revoke_all(&self, c: &mut PgConnection, id: Uuid) -> Result<(), Error> {
        sqlx::query("UPDATE test_security SET revoked=true WHERE account_id=$1")
            .bind(id)
            .execute(c)
            .await?;
        Ok(())
    }
    async fn reset_mfa(&self, c: &mut PgConnection, id: Uuid, evidence: Uuid) -> Result<(), Error> {
        if !self.verified(c, id, evidence).await? {
            return Err(Error::Denied);
        }
        sqlx::query(
            "UPDATE test_security SET reset=true,revoked=true,verified=false WHERE account_id=$1",
        )
        .bind(id)
        .execute(c)
        .await?;
        Ok(())
    }
}
fn context(id: Uuid) -> CheckContext {
    CheckContext {
        account: id,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    }
}
struct Db {
    pool: PgPool,
    root: PgPool,
    schema: String,
    target: Uuid,
    support: Uuid,
    approver: Uuid,
    evidence: Uuid,
}
impl Db {
    async fn open() -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("Skipping PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let root = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        let schema = format!("t49_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await
            .unwrap();
        let path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
            .max_connections(6)
            .after_connect(move |c, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(path)).execute(c).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        sqlx::query("CREATE TABLE test_security(account_id uuid PRIMARY KEY,evidence uuid,verified boolean,reset boolean DEFAULT false,revoked boolean DEFAULT false)").execute(&pool).await.unwrap();
        let db = Self {
            pool,
            root,
            schema,
            target: Uuid::now_v7(),
            support: Uuid::now_v7(),
            approver: Uuid::now_v7(),
            evidence: Uuid::now_v7(),
        };
        sqlx::query("INSERT INTO test_security(account_id,evidence,verified) VALUES($1,$2,true)")
            .bind(db.target)
            .bind(db.evidence)
            .execute(&db.pool)
            .await
            .unwrap();
        for (id, role) in [(db.support, "support"), (db.approver, "platform_admin")] {
            sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2").bind(id).bind(role).execute(&db.pool).await.unwrap();
        }
        Some(db)
    }
    fn service(&self) -> Players<Staff, Backend> {
        Players::new(
            self.pool.clone(),
            Flags {
                players: true,
                characters: true,
                coin_holds: true,
                game_revocation_export: true,
            },
            Staff,
            Backend { id: self.target },
        )
    }
    async fn close(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema)
            .await
            .unwrap();
        self.root.close().await;
    }
}
#[test]
fn rejects_bad_input_and_defaults_off() {
    assert!(!Flags::default().players);
    assert!(!Flags::default().characters);
    assert!(!Flags::default().coin_holds);
    assert!(valid_id(Uuid::nil()).is_err());
    for value in ["", " \t\n", "bad\0input", "too long"] {
        assert!(valid_text(value, 4).is_err());
    }
    assert!(valid_text("valid", 5).is_ok());
}
#[tokio::test]
async fn postgres_read_note_and_logout_success_refusal_bad_input() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let s = db.service();
    let c = context(db.support);
    assert_eq!(
        s.search(
            c,
            &db.target.to_string(),
            SearchField::AccountId,
            MatchMode::Exact
        )
        .await
        .unwrap()
        .len(),
        1
    );
    assert_eq!(s.account(c, db.target).await.unwrap().id, db.target);
    assert_eq!(s.sessions(c, db.target).await.unwrap().len(), 1);
    assert_eq!(s.characters(c, db.target).await.unwrap().len(), 1);
    s.note(c, db.target, "<script>example</script>")
        .await
        .unwrap();
    assert_eq!(
        s.notes(c, db.target).await.unwrap(),
        vec!["<script>example</script>"]
    );
    assert!(matches!(
        s.note(c, db.target, " ").await,
        Err(Error::BadInput)
    ));
    assert!(s.account(context(Uuid::now_v7()), db.target).await.is_err());
    assert!(matches!(
        s.account(c, Uuid::now_v7()).await,
        Err(Error::NotFound)
    ));
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                 VALUES($1,'target@example.invalid','unused','active','en',now())",
    )
    .bind(db.target)
    .execute(&db.pool)
    .await
    .unwrap();
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, db.target)
        .await
        .unwrap();
    oteryn_db::test_support::contend_authority_writer(
        &db.pool,
        &session,
        s.logout_all(c, db.target, "Support request"),
    )
    .await
    .unwrap()
    .unwrap();
    let revoked: bool = sqlx::query_scalar("SELECT revoked FROM test_security")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(revoked);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action LIKE 'players.%'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count, 7);
    s.note(c, db.target, "first\r\nsecond").await.unwrap();
    assert_eq!(s.notes(c, db.target).await.unwrap()[0], "first\nsecond");
    db.close().await;
}
#[tokio::test]
async fn reset_approval_requires_support_permission() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    let s = db.service();
    let request = s
        .request_reset(context(db.support), db.target, db.evidence, "Verified case")
        .await
        .unwrap();
    let security = Uuid::now_v7();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='security_admin'").bind(security).execute(&db.pool).await.unwrap();
    let result = s.approve_reset(context(security), db.target, request).await;
    let state: (bool, bool, bool) =
        sqlx::query_as("SELECT reset,revoked,verified FROM test_security WHERE account_id=$1")
            .bind(db.target)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    db.close().await;
    assert!(
        matches!(
            result,
            Err(Error::Authorization(crate::rbac::Error::Denied))
        ),
        "security-only approver cleared MFA"
    );
    assert_eq!(state, (false, false, true));
}
#[tokio::test]
async fn postgres_reset_requires_two_current_staff_and_is_single_use() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let s = db.service();
    let request = s
        .request_reset(
            context(db.support),
            db.target,
            db.evidence,
            "Verified support case",
        )
        .await
        .unwrap();
    assert!(
        s.approve_reset(context(db.support), db.target, request)
            .await
            .is_err()
    );
    assert!(
        s.approve_reset(context(db.approver), db.target, Uuid::now_v7())
            .await
            .is_err()
    );
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                 VALUES($1,'target@example.invalid','unused','active','en',now())",
    )
    .bind(db.target)
    .execute(&db.pool)
    .await
    .unwrap();
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, db.target)
        .await
        .unwrap();
    oteryn_db::test_support::contend_authority_writer(
        &db.pool,
        &session,
        s.approve_reset(context(db.approver), db.target, request),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        s.approve_reset(context(db.approver), db.target, request)
            .await
            .is_err()
    );
    let state: (bool, bool, bool) =
        sqlx::query_as("SELECT reset,revoked,verified FROM test_security")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(state, (true, true, false));
    db.close().await;
}
#[tokio::test]
async fn postgres_reset_refuses_missing_evidence_expiry_and_revoked_requester() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let s = db.service();
    let c = context(db.support);
    assert!(
        s.request_reset(c, db.target, Uuid::now_v7(), "Reason")
            .await
            .is_err()
    );
    assert!(
        s.request_reset(c, db.target, db.evidence, "")
            .await
            .is_err()
    );
    let request = s
        .request_reset(c, db.target, db.evidence, "Reason")
        .await
        .unwrap();
    sqlx::query("UPDATE player_mfa_reset_requests SET expires_at=now()-interval '1 second'")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(
        s.approve_reset(context(db.approver), db.target, request)
            .await
            .is_err()
    );
    let request = s
        .request_reset(c, db.target, db.evidence, "Reason")
        .await
        .unwrap();
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(db.support)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(
        s.approve_reset(context(db.approver), db.target, request)
            .await
            .is_err()
    );
    let reset: bool = sqlx::query_scalar("SELECT reset FROM test_security")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(!reset);
    db.close().await;
}
#[tokio::test]
async fn postgres_audit_failure_rolls_back_notes_logout_and_reset() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let s = db.service();
    let request = s
        .request_reset(context(db.support), db.target, db.evidence, "Reason")
        .await
        .unwrap();
    sqlx::query("CREATE FUNCTION reject_test_audit() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''test audit unavailable''; END'").execute(&db.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER reject_test_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION reject_test_audit()").execute(&db.pool).await.unwrap();
    assert!(
        s.note(context(db.support), db.target, "example")
            .await
            .is_err()
    );
    assert!(
        s.logout_all(context(db.support), db.target, "Reason")
            .await
            .is_err()
    );
    assert!(
        s.approve_reset(context(db.approver), db.target, request)
            .await
            .is_err()
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM player_notes")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let state: (bool, bool) = sqlx::query_as("SELECT reset,revoked FROM test_security")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(state, (false, false));
    db.close().await;
}
#[tokio::test]
async fn postgres_concurrent_approvals_execute_once() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let s = db.service();
    let request = s
        .request_reset(context(db.support), db.target, db.evidence, "Reason")
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        s.approve_reset(context(db.approver), db.target, request),
        s.approve_reset(context(db.approver), db.target, request)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='players.mfa_reset.completed'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    db.close().await;
}
#[derive(Clone)]
struct Browser(Uuid);
impl StaffSession for Browser {
    async fn resolve(&self, _: &BrowserSession) -> Option<StaffIdentity> {
        Some(StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}
#[derive(Clone)]
struct DeniedCharacters(Backend);
impl Accounts for DeniedCharacters {
    async fn search(&self, query: SearchQuery<'_>) -> Result<Vec<Account>, Error> {
        self.0.search(query).await
    }
    async fn account(&self, id: Uuid) -> Result<Option<Account>, Error> {
        let mut account = self.0.account(id).await?;
        if let Some(account) = &mut account {
            account.status = "closed".into();
            account.email_verified = false;
        }
        Ok(account)
    }
    async fn sessions(&self, id: Uuid) -> Result<Vec<Session>, Error> {
        self.0.sessions(id).await
    }
    async fn characters(&self, _: Uuid) -> Result<Vec<Character>, Error> {
        Err(Error::Denied)
    }
    async fn verified(
        &self,
        c: &mut PgConnection,
        id: Uuid,
        evidence: Uuid,
    ) -> Result<bool, Error> {
        self.0.verified(c, id, evidence).await
    }
    async fn revoke_all(&self, c: &mut PgConnection, id: Uuid) -> Result<(), Error> {
        self.0.revoke_all(c, id).await
    }
    async fn reset_mfa(&self, c: &mut PgConnection, id: Uuid, evidence: Uuid) -> Result<(), Error> {
        self.0.reset_mfa(c, id, evidence).await
    }
}
#[tokio::test]
async fn postgres_http_detail_keeps_account_and_notes_when_characters_denied() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PostgreSQL is required for this regression");
    db.service()
        .note(
            context(db.support),
            db.target,
            "Support note for closed account",
        )
        .await
        .unwrap();
    let app = http::router(
        db.pool.clone(),
        Flags {
            players: true,
            characters: true,
            coin_holds: false,
            ..Flags::default()
        },
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Browser(db.support),
        Staff,
        DeniedCharacters(Backend { id: db.target }),
    );
    let response = app
        .oneshot(
            Request::get(format!("/admin/players/{}", db.target))
                .header("host", "staff.test")
                .header("accept-language", "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let target = db.target.to_string();
    let status = response.status();
    let body = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    db.close().await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Support note for closed account"));
    assert!(body.contains(&format!("<h2>{target}</h2>")));
    assert!(body.contains("<dd>Closed</dd>"));
    assert!(body.contains("<h2>Characters</h2><p>This information is currently unavailable.</p>"));
}
#[tokio::test]
async fn postgres_http_actor_search_detail_csrf_note_and_refusals() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,locale) VALUES($1,'note@example.test','test-only','en')",
    )
    .bind(db.target)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
         VALUES($1,'staff-note@example.test','test-only','active','en',now())",
    )
    .bind(db.support)
    .execute(&db.pool)
    .await
    .unwrap();
    let app = http::router(
        db.pool.clone(),
        Flags {
            players: true,
            characters: true,
            coin_holds: false,
            ..Flags::default()
        },
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Browser(db.support),
        Staff,
        Backend { id: db.target },
    );
    let path = format!("/admin/players/{}", db.target);
    let response = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("host", "staff.test")
                .header("accept-language", "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    crate::test_staff::browser(&db.pool, db.support, &cookie)
        .await
        .unwrap();
    let submission = Uuid::now_v7();
    let body = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        !body.contains("<li>Example ·"),
        "non-owner saw the character name"
    );
    assert!(body.contains("<h2>Characters</h2><p>This information is currently unavailable.</p>"));
    let owner_app = http::router(
        db.pool.clone(),
        Flags {
            players: true,
            characters: true,
            ..Flags::default()
        },
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Browser(db.support),
        Staff,
        Backend { id: db.support },
    );
    let response = owner_app
        .oneshot(
            Request::get(format!("/admin/players/{}", db.support))
                .header("host", "staff.test")
                .header("accept-language", "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let own = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(own.contains("<li>Example ·"));
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    for (lang, input, status, message) in [
        (
            "en",
            "action=note&body=",
            StatusCode::BAD_REQUEST,
            "Check the request and try again.",
        ),
        (
            "pl",
            "action=verify-identity&ticket=text",
            StatusCode::UNPROCESSABLE_ENTITY,
            "Niektóre informacje nie zostały zaakceptowane. Sprawdź dane i spróbuj ponownie.",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(&path)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("accept-language", lang)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={csrf}&{input}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            to_bytes(response.into_body(), 256).await.unwrap().as_ref(),
            message.as_bytes(),
        );
    }
    for (token, status) in [
        ("wrong", StatusCode::FORBIDDEN),
        (csrf, StatusCode::SEE_OTHER),
        (csrf, StatusCode::SEE_OTHER),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(&path)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={token}&action=note&body=Example&reason=support_case&submission={submission}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    let writes: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM player_notes WHERE id=$1),
                (SELECT count(*) FROM audit_log WHERE target=$2 AND action='players.note.added')",
    )
    .bind(submission)
    .bind(db.target.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(writes, (1, 1));
    for (uri, host, status) in [
        (
            "/admin/players?q=example%40example.invalid",
            "staff.test",
            StatusCode::OK,
        ),
        (
            "/admin/players?q=%00",
            "staff.test",
            StatusCode::BAD_REQUEST,
        ),
        ("/admin/players", "wrong.test", StatusCode::NOT_FOUND),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(uri)
                    .header("host", host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    db.close().await;
}
#[tokio::test]
async fn postgres_flags_and_pending_security_fail_closed() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let s = Players::new(
        db.pool.clone(),
        Flags::default(),
        Staff,
        Backend { id: db.target },
    );
    assert!(matches!(
        s.account(context(db.support), db.target).await,
        Err(Error::NotFound)
    ));
    let s = Players::new(
        db.pool.clone(),
        Flags {
            players: true,
            characters: false,
            coin_holds: false,
            ..Flags::default()
        },
        Staff,
        Backend { id: db.target },
    );
    assert!(matches!(
        s.characters(context(db.support), db.target).await,
        Err(Error::NotFound)
    ));
    assert!(
        s.account(CheckContext::new(db.support), db.target)
            .await
            .is_err()
    );
    let adapter = IdentityAccounts {
        accounts: oteryn_identity::accounts::Accounts {
            pool: db.pool.clone(),
        },
        projection: None,
    };
    let mut tx = db.pool.begin().await.unwrap();
    assert!(adapter.sessions(db.target).await.is_err());
    assert!(adapter.characters(db.target).await.is_err());
    assert!(adapter.revoke_all(&mut tx, db.target).await.is_err());
    assert!(
        adapter
            .reset_mfa(&mut tx, db.target, db.evidence)
            .await
            .is_err()
    );
    assert!(
        adapter
            .verified(&mut tx, db.target, db.evidence)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    db.close().await;
}

#[tokio::test]
async fn postgres_real_identity_lookup_safe_projection_and_missing_character_watermark() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'player@example.invalid','fixture-credential-never-exposed','active','en',now())").bind(db.target).execute(&db.pool).await.unwrap();
    let adapter = IdentityAccounts {
        accounts: oteryn_identity::accounts::Accounts {
            pool: db.pool.clone(),
        },
        projection: Some(projection::configured(db.pool.clone(), true, &|_| None)),
    };
    let account = adapter
        .search(SearchQuery::Email(
            "PLAYER@example.invalid",
            MatchMode::Exact,
        ))
        .await
        .unwrap()
        .remove(0);
    assert_eq!(account.id, db.target);
    let debug = format!("{account:?}");
    assert!(!debug.contains("example.invalid"));
    assert!(!debug.contains("fixture-credential"));
    assert!(SearchQuery::parse("partial", SearchField::Auto, MatchMode::Exact).is_err());
    assert!(
        adapter
            .search(SearchQuery::Email(
                "missing@example.invalid",
                MatchMode::Exact
            ))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(adapter.characters(db.target).await.is_err());
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(db.target)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(adapter.characters(db.target).await.is_err());
    db.close().await;
}

// Use the authority and row shape published by staging-sample-data.sql.
async fn staging_character_fixture(db: &Db) -> (String, String, String) {
    for id in [db.target, db.support, db.approver] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'synthetic-hash','active','en',now())")
            .bind(id).bind(format!("{id}@staging.invalid")).execute(&db.pool).await.unwrap();
    }
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='content_editor'")
        .bind(db.target).execute(&db.pool).await.unwrap();
    for (owner, name) in [
        (db.target, "Aster Ashbrook"),
        (db.approver, "Corin Mossvale"),
    ] {
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'staging-sample','1','1',1,decode(repeat('00',32),'hex'))")
            .bind(owner).execute(&db.pool).await.unwrap();
        sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,uuidv7(),uuidv7(),$2,'AVAILABLE')")
            .bind(owner).bind(name).execute(&db.pool).await.unwrap();
    }
    refresh_staging_character_feed(&db.pool).await;
    (
        staff_security_cookie(&db.pool, db.support, 'b').await,
        staff_security_cookie(&db.pool, db.approver, 'c').await,
        staff_security_cookie(&db.pool, db.target, 'd').await,
    )
}

async fn refresh_staging_character_feed(pool: &PgPool) {
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='staging-sample',complete_through=floor(extract(epoch FROM now())),observed_at=floor(extract(epoch FROM now())) WHERE id=1")
        .execute(pool).await.unwrap();
}

fn staging_players(
    db: &Db,
    environment: &str,
    sample_data: bool,
    characters: bool,
    authority: Option<&str>,
) -> axum::Router {
    http::configured_router_from(
        db.pool.clone(),
        false,
        &|key| {
            let value = match key {
                "OTERYN_ENV" => environment,
                "PORTAL_STAGING_SAMPLE_DATA" if sample_data => "true",
                "PORTAL_PUBLIC_PROJECTIONS_AUTHORITY" => "staging-sample",
                "OTERYN_LCFA_SOURCE_AUTHORITY" => "staging-sample",
                "OTERYN_ACCOUNT_CHARACTERS_AUTHORITY" => authority?,
                "OTERYN_ADMIN_PANEL" | "OTERYN_ADMIN_PLAYERS" => "true",
                "OTERYN_ADMIN_PLAYER_CHARACTERS" if characters => "true",
                "OTERYN_ADMIN_HOST" => "staff.test",
                "OTERYN_MFA_KEY" => return Some("ab".repeat(32)),
                _ => return None,
            };
            Some(value.to_owned())
        },
        |_| None,
    )
    .unwrap()
}

async fn staging_players_get(
    app: &axum::Router,
    path: &str,
    host: &str,
    lang: &str,
    cookie: &str,
) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("host", host)
                .header("accept-language", lang)
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 100_000).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn postgres_staging_character_search_with_previous_helper() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PORTAL_TEST_DATABASE_URL required");
    let (support, admin, editor) = staging_character_fixture(&db).await;
    let app = staging_players(&db, "testing", true, true, None);
    let exact = "/admin/players?field=character&match=exact&q=Aster+Ashbrook";
    let prefix = "/admin/players?field=character&match=prefix&q=Ast";
    let link = format!("href=\"/admin/players/{}\"", db.target);
    for (lang, cookie) in [("pl", &support), ("en", &admin)] {
        for path in [exact, prefix] {
            let (status, html) = staging_players_get(&app, path, "staff.test", lang, cookie).await;
            assert_eq!(status, StatusCode::OK, "{lang} {path}");
            assert!(html.contains(&format!("<html lang=\"{lang}\">")));
            assert!(html.contains(&link));
        }
        let (status, html) = staging_players_get(
            &app,
            "/admin/players?field=character&match=prefix&q=As",
            "staff.test",
            lang,
            cookie,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!html.contains(&link));
        assert_eq!(
            staging_players_get(&app, exact, "staff.test", lang, &editor)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            staging_players_get(&app, exact, "public.test", lang, cookie)
                .await
                .0,
            StatusCode::NOT_FOUND
        );

        let off = staging_players(&db, "testing", true, false, None);
        let (status, html) =
            staging_players_get(&off, "/admin/players", "staff.test", lang, cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains("value=\"character\""));
        assert_eq!(
            staging_players_get(&off, exact, "staff.test", lang, cookie)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let email = format!(
            "/admin/players?field=email&q={}%40staging.invalid",
            db.target
        );
        let (status, html) = staging_players_get(&off, &email, "staff.test", lang, cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&link));
    }
    let audits: (i64, bool) = sqlx::query_as(
        "SELECT count(*),coalesce(bool_and(before='null' AND after='{}'),false) FROM audit_log WHERE action='players.search'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(audits, (6, true));

    for (environment, samples, authority) in [
        ("preprod", true, None),
        ("production", true, None),
        ("testing", false, None),
        ("testing", true, Some("other-authority")),
        ("testing", true, Some("")),
    ] {
        let refused = staging_players(&db, environment, samples, true, authority);
        let (status, html) = staging_players_get(&refused, exact, "staff.test", "en", &admin).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{environment} {samples} {authority:?}"
        );
        assert!(!html.contains(&link));
    }
    let explicit = staging_players(&db, "testing", true, true, Some("staging-sample"));
    assert_eq!(
        staging_players_get(&explicit, exact, "staff.test", "en", &admin)
            .await
            .0,
        StatusCode::OK
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_staging_character_detail_with_previous_helper() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PORTAL_TEST_DATABASE_URL required");
    let (support, admin, _) = staging_character_fixture(&db).await;
    let app = staging_players(&db, "testing", true, true, None);
    let detail = format!("/admin/players/{}", db.approver);
    let search = "/admin/players?field=character&q=Corin+Mossvale";
    for lang in ["pl", "en"] {
        let (status, html) = staging_players_get(&app, &detail, "staff.test", lang, &admin).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Corin Mossvale"), "{lang} owner detail");
        let (status, html) = staging_players_get(&app, &detail, "staff.test", lang, &support).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains("Corin Mossvale"));
        let off = staging_players(&db, "testing", true, false, None);
        let (status, html) = staging_players_get(&off, &detail, "staff.test", lang, &admin).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains("Corin Mossvale"));
        assert!(!html.contains("value=\"character\""));
    }

    sqlx::query("UPDATE account_character_feed SET complete_through=1,observed_at=1 WHERE id=1")
        .execute(&db.pool)
        .await
        .unwrap();
    let (status, html) = staging_players_get(&app, &detail, "staff.test", "en", &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("Corin Mossvale"));
    assert_eq!(
        staging_players_get(&app, search, "staff.test", "en", &admin)
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    // A publisher refresh and a new serving router recover without rewriting the old snapshot.
    refresh_staging_character_feed(&db.pool).await;
    let restarted = staging_players(&db, "testing", true, true, None);
    let (status, html) = staging_players_get(&restarted, &detail, "staff.test", "en", &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Corin Mossvale"));
    let (status, html) = staging_players_get(&restarted, search, "staff.test", "en", &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(&format!("href=\"{detail}\"")));
    db.close().await;
}

async fn kick_fixture(db: &Db) -> Uuid {
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'kick-target@example.invalid','synthetic-hash','active','en',now())").bind(db.target).execute(&db.pool).await.unwrap();
    let kicker = Uuid::now_v7();
    for role in ["support", "moderator"] {
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
        )
        .bind(kicker)
        .bind(role)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    kicker
}
async fn kick_state(db: &Db) -> (i64, String, String, i64) {
    let (generation, status, hash): (i64, String, String) = sqlx::query_as(
        "SELECT native_security_generation,status,password_hash FROM accounts WHERE id=$1",
    )
    .bind(db.target)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let records: i64 =
        sqlx::query_scalar("SELECT count(*) FROM identity_security_revocations WHERE cause=4")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    (generation, status, hash, records)
}
#[tokio::test]
async fn postgres_kick_permission_mfa_bad_input_audit_and_stream() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let kicker = kick_fixture(&db).await;
    let s = db.service();
    // Support staff lack the dedicated permission.
    assert!(matches!(
        s.kick(context(db.support), db.target, Uuid::now_v7(), "Reason")
            .await,
        Err(Error::Authorization(crate::rbac::Error::Denied))
    ));
    // Confirmed staff MFA is mandatory even outside HTTP.
    for unverified in [
        CheckContext::new(kicker),
        CheckContext {
            account: kicker,
            require_staff_mfa: true,
            mfa_verified: false,
            session_proof: None,
        },
    ] {
        assert!(matches!(
            s.kick(unverified, db.target, Uuid::now_v7(), "Reason")
                .await,
            Err(Error::Denied)
        ));
    }
    for (target, reason) in [
        (db.target, " "),
        (db.target, "bad\0reason"),
        (Uuid::nil(), "Reason"),
        (Uuid::new_v4(), "Reason"),
        (
            Uuid::parse_str("019a0000-0000-7000-c000-000000000001").unwrap(),
            "Reason",
        ),
    ] {
        assert!(matches!(
            s.kick(context(kicker), target, Uuid::now_v7(), reason)
                .await,
            Err(Error::BadInput)
        ));
    }
    assert!(matches!(
        s.kick(context(kicker), Uuid::now_v7(), Uuid::now_v7(), "Reason")
            .await,
        Err(Error::NotFound)
    ));
    assert_eq!(
        kick_state(&db).await,
        (1, "active".into(), "synthetic-hash".into(), 0)
    );
    assert_eq!(
        s.kick(
            context(kicker),
            db.target,
            Uuid::now_v7(),
            " Abusive session "
        )
        .await
        .unwrap(),
        2
    );
    // Only the generation advanced; one cause-4 record carries the new value.
    assert_eq!(
        kick_state(&db).await,
        (2, "active".into(), "synthetic-hash".into(), 1)
    );
    let record: (Uuid, i64, i16) = sqlx::query_as(
        "SELECT account_id,native_security_generation,cause FROM identity_security_revocations",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(record, (db.target, 2, 4));
    let audit: (Option<Uuid>, String, serde_json::Value, bool) = sqlx::query_as(
        "SELECT actor,target,after,created_at<=now() FROM audit_log WHERE action='players.kick'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        audit,
        (
            Some(kicker),
            db.target.to_string(),
            json!({"reason":"Abusive session","native_security_generation":2}),
            true
        )
    );
    let sanctions: i64 = sqlx::query_scalar("SELECT count(*) FROM sanctions")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(sanctions, 0);
    db.close().await;
}
#[tokio::test]
async fn postgres_kick_audit_failure_rolls_back_generation_and_stream() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let kicker = kick_fixture(&db).await;
    sqlx::query("CREATE FUNCTION reject_test_audit() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''test audit unavailable''; END'").execute(&db.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER reject_test_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION reject_test_audit()").execute(&db.pool).await.unwrap();
    assert!(
        db.service()
            .kick(context(kicker), db.target, Uuid::now_v7(), "Reason")
            .await
            .is_err()
    );
    assert_eq!(
        kick_state(&db).await,
        (1, "active".into(), "synthetic-hash".into(), 0)
    );
    db.close().await;
}
#[derive(Clone)]
struct KickBrowser {
    account: Uuid,
    mfa: bool,
}
impl StaffSession for KickBrowser {
    async fn resolve(&self, _: &BrowserSession) -> Option<StaffIdentity> {
        Some(StaffIdentity {
            account: self.account,
            mfa_satisfied: self.mfa,
        })
    }
}
#[tokio::test]
async fn postgres_player_detail_localizes_suspension_cutoff_and_keeps_role_and_flag_gates() {
    use oteryn_identity::security_revocations::{Page, read_page};

    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PostgreSQL is required");
    kick_fixture(&db).await;
    sqlx::query(
        "INSERT INTO identity_effective_suspensions(sanction_id, account_id, effective_at)
         VALUES (uuidv7(), $1, '2025-04-15 12:34:56+00')",
    )
    .bind(db.target)
    .execute(&db.pool)
    .await
    .unwrap();
    read_page(
        &db.pool,
        Page {
            after: None,
            limit: 1,
        },
    )
    .await
    .unwrap();
    let moderator = Uuid::now_v7();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'")
        .bind(moderator)
        .execute(&db.pool)
        .await
        .unwrap();
    for (account, export, history, kick) in [
        (db.approver, true, true, true),
        (db.approver, false, true, false),
        (db.support, true, true, false),
        (moderator, true, false, true),
    ] {
        let app = http::router(
            db.pool.clone(),
            Flags {
                players: true,
                characters: false,
                coin_holds: false,
                game_revocation_export: export,
            },
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            KickBrowser { account, mfa: true },
            Staff,
            Backend { id: db.target },
        );
        for (lang, label) in [
            ("en", "Account restriction took effect"),
            ("pl", "Ograniczenie konta weszło w życie"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("/admin/players/{}", db.target))
                        .header("host", "staff.test")
                        .header("accept-language", lang)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 100_000).await.unwrap();
            let html = std::str::from_utf8(&body).unwrap();
            assert_eq!(
                html.contains(&format!("{label} · 2025-04-15 12:34:56 UTC")),
                history
            );
            assert_eq!(html.contains("value=\"kick\""), kick);
        }
    }
    db.close().await;
}

async fn kick_session(app: axum::Router, path: &str) -> (String, String, Option<Uuid>) {
    let response = app
        .oneshot(
            Request::get(path)
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let body = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    let request = body
        .split("name=\"request\" value=\"")
        .nth(1)
        .and_then(|part| part.split('"').next()?.parse::<Uuid>().ok());
    (cookie, csrf, request)
}
async fn kick_post(app: axum::Router, path: &str, cookie: &str, body: String) -> StatusCode {
    app.oneshot(
        Request::post(path)
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap(),
    )
    .await
    .unwrap()
    .status()
}
#[tokio::test]
async fn postgres_http_kick_csrf_permission_and_mfa() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let kicker = kick_fixture(&db).await;
    let path = format!("/admin/players/{}", db.target);
    let app = |account: Uuid, mfa: bool, game_revocation_export| {
        http::router(
            db.pool.clone(),
            Flags {
                players: true,
                characters: false,
                coin_holds: false,
                game_revocation_export,
            },
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            KickBrowser { account, mfa },
            Staff,
            Backend { id: db.target },
        )
    };
    // Support staff reach the page but lack the kick permission.
    let (cookie, csrf, _) = kick_session(app(db.support, true, true), &path).await;
    let request = Uuid::now_v7();
    assert_eq!(
        kick_post(
            app(db.support, true, true),
            &path,
            &cookie,
            format!("_csrf={csrf}&action=kick&request={request}&reason=Reason")
        )
        .await,
        StatusCode::FORBIDDEN
    );
    let (cookie, csrf, request) = kick_session(app(kicker, true, true), &path).await;
    let request = request.expect("kick form contains a request key");
    for (body, status) in [
        (
            format!("_csrf={csrf}&action=kick&reason=Missing+request"),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("_csrf=wrong&action=kick&request={request}&reason=Reason"),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("_csrf={csrf}&action=kick&request={request}&reason="),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        assert_eq!(
            kick_post(app(kicker, true, true), &path, &cookie, body).await,
            status
        );
    }
    // Without confirmed staff MFA the guard refuses before the handler.
    assert_eq!(
        kick_post(
            app(kicker, false, true),
            &path,
            &cookie,
            format!("_csrf={csrf}&action=kick&request={request}&reason=Reason")
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        kick_post(
            app(kicker, true, false),
            &path,
            &cookie,
            format!("_csrf={csrf}&action=kick&request={request}&reason=Reason")
        )
        .await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        kick_state(&db).await,
        (1, "active".into(), "synthetic-hash".into(), 0)
    );
    assert_eq!(
        kick_post(
            app(kicker, true, true),
            &path,
            &cookie,
            format!("_csrf={csrf}&action=kick&request={request}&reason=Abusive+session")
        )
        .await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        kick_state(&db).await,
        (2, "active".into(), "synthetic-hash".into(), 1)
    );
    for (reason, expected) in [
        ("Abusive+session", StatusCode::SEE_OTHER),
        ("Different+reason", StatusCode::CONFLICT),
    ] {
        assert_eq!(
            kick_post(
                app(kicker, true, true),
                &path,
                &cookie,
                format!("_csrf={csrf}&action=kick&request={request}&reason={reason}"),
            )
            .await,
            expected,
        );
    }
    assert_eq!(
        kick_state(&db).await,
        (2, "active".into(), "synthetic-hash".into(), 1)
    );
    let audit_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='players.kick'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(audit_count, 1);
    db.close().await;
}
/// A hold on `db.target` for a synthetic processing order (no wallet effect).
async fn coin_hold_fixture(db: &Db) -> Uuid {
    coin_hold_fixture_with_first_reversal(db, false).await
}

async fn coin_hold_fixture_with_first_reversal(db: &Db, first_debited: bool) -> Uuid {
    let quote = Uuid::now_v7();
    let order = Uuid::now_v7();
    sqlx::query("INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,consumed_at) VALUES($1,$2,$3,500,499,'EUR',2,'testing',now(),now())")
        .bind(quote).bind(db.target).bind(Uuid::now_v7()).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,review_required,code) VALUES($1,$2,$3,$4,$5,500,499,'EUR',2,'testing',$6,'processing',true,'COIN_ORDER_REVERSAL_REVIEW_REQUIRED')")
        .bind(order).bind(db.target).bind(Uuid::now_v7()).bind(quote).bind(Uuid::now_v7()).bind(Uuid::now_v7()).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome) VALUES($1,$2,$3,'chargeback','testing','evt-hold',$4,$5,$6)")
        .bind(Uuid::now_v7()).bind(order).bind(db.target)
        .bind(if first_debited { 100_i64 } else { 500 }).bind(if first_debited { 100_i64 } else { 0 })
        .bind(if first_debited { "debited" } else { "held" }).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO coin_purchase_holds(account_id,order_id,reason) VALUES($1,$2,'reversal_insufficient_balance')")
        .bind(db.target).bind(order).execute(&db.pool).await.unwrap();
    order
}
async fn hold_identity(db: &Db) -> Uuid {
    sqlx::query_scalar("SELECT hold_id FROM coin_purchase_holds WHERE account_id=$1 UNION ALL SELECT hold_id FROM coin_purchase_hold_releases WHERE account_id=$1 LIMIT 1")
        .bind(db.target).fetch_one(&db.pool).await.unwrap()
}
/// (holds, release history rows, release audit rows)
async fn coin_hold_state(db: &Db) -> (i64, i64, i64) {
    let mut counts = [0; 3];
    for (count, sql) in counts.iter_mut().zip([
        "SELECT count(*) FROM coin_purchase_holds",
        "SELECT count(*) FROM coin_purchase_hold_releases",
        "SELECT count(*) FROM audit_log WHERE action='players.coin_hold.released'",
    ]) {
        *count = sqlx::query_scalar::<_, i64>(sql)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    }
    (counts[0], counts[1], counts[2])
}
#[tokio::test]
async fn postgres_coin_hold_release_permission_reason_audit_and_idempotent() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let order = coin_hold_fixture(&db).await;
    let s = db.service();
    // The dedicated permission is held by the platform admin built-in only.
    assert!(matches!(
        s.release_coin_hold(
            context(db.support),
            db.target,
            hold_identity(&db).await,
            "Reviewed"
        )
        .await,
        Err(Error::Authorization(crate::rbac::Error::Denied))
    ));
    assert!(matches!(
        s.coin_hold(context(db.support), db.target).await,
        Err(Error::Authorization(crate::rbac::Error::Denied))
    ));
    for unverified in [
        CheckContext::new(db.approver),
        CheckContext {
            account: db.approver,
            require_staff_mfa: true,
            mfa_verified: false,
            session_proof: None,
        },
    ] {
        assert!(matches!(
            s.release_coin_hold(unverified, db.target, hold_identity(&db).await, "Reviewed")
                .await,
            Err(Error::Denied)
        ));
    }
    let long = "x".repeat(501);
    for (target, reason) in [
        (db.target, ""),
        (db.target, " "),
        (db.target, "bad\0reason"),
        (db.target, long.as_str()),
        (Uuid::nil(), "Reviewed"),
    ] {
        assert!(matches!(
            s.release_coin_hold(
                context(db.approver),
                target,
                hold_identity(&db).await,
                reason
            )
            .await,
            Err(Error::BadInput)
        ));
    }
    assert!(matches!(
        s.release_coin_hold(
            context(db.approver),
            Uuid::now_v7(),
            hold_identity(&db).await,
            "Reviewed"
        )
        .await,
        Err(Error::NotFound)
    ));
    // Behind the coin-native flag.
    let off = Players::new(
        db.pool.clone(),
        Flags {
            players: true,
            characters: false,
            coin_holds: false,
            ..Flags::default()
        },
        Staff,
        Backend { id: db.target },
    );
    assert!(matches!(
        off.release_coin_hold(
            context(db.approver),
            db.target,
            hold_identity(&db).await,
            "Reviewed"
        )
        .await,
        Err(Error::NotFound)
    ));
    assert_eq!(coin_hold_state(&db).await, (1, 0, 0));
    assert_eq!(
        s.coin_hold(context(db.approver), db.target)
            .await
            .unwrap()
            .map(|h| h.order_id),
        Some(order)
    );

    assert_eq!(
        s.release_coin_hold(
            context(db.approver),
            db.target,
            hold_identity(&db).await,
            " Debt reviewed "
        )
        .await
        .unwrap(),
        Some(order)
    );
    assert_eq!(coin_hold_state(&db).await, (0, 1, 1));
    let history: (Uuid, Uuid, String, Uuid, String, bool) = sqlx::query_as(
        "SELECT account_id,order_id,reason,released_by,release_reason,held_at<=released_at FROM coin_purchase_hold_releases",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        history,
        (
            db.target,
            order,
            "reversal_insufficient_balance".into(),
            db.approver,
            "Debt reviewed".into(),
            true
        )
    );
    let audit: (Option<Uuid>, String, serde_json::Value) = sqlx::query_as(
        "SELECT actor,target,after FROM audit_log WHERE action='players.coin_hold.released'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        audit,
        (
            Some(db.approver),
            db.target.to_string(),
            json!({"reason":"Debt reviewed","order_id":order,"hold_reason":"reversal_insufficient_balance","debt_coins":500})
        )
    );
    // The order keeps its review flag: releasing settles nothing.
    let review: bool =
        sqlx::query_scalar("SELECT review_required FROM coin_purchase_orders WHERE id=$1")
            .bind(order)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(review);
    // The debt is recorded in the history and never cleared or zeroed.
    let debt: (i64, i64, i64, String) = sqlx::query_as(
        "SELECT h.debt_coins,r.coins,r.debited,r.outcome FROM coin_purchase_hold_releases h JOIN coin_purchase_reversals r USING (order_id)",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(debt, (500, 500, 0, "held".into()));
    // Releasing again is a no-op: no second history or audit row.
    assert_eq!(
        s.release_coin_hold(
            context(db.approver),
            db.target,
            hold_identity(&db).await,
            "Debt reviewed"
        )
        .await
        .unwrap(),
        Some(order)
    );
    assert_eq!(coin_hold_state(&db).await, (0, 1, 1));
    assert_eq!(
        s.coin_hold(context(db.approver), db.target).await.unwrap(),
        None
    );
    // History does not block a later hold on the same account.
    sqlx::query("INSERT INTO coin_purchase_holds(account_id,order_id,reason) VALUES($1,$2,'reversal_insufficient_balance') ON CONFLICT (account_id) DO NOTHING")
        .bind(db.target).bind(order).execute(&db.pool).await.unwrap();
    assert_eq!(coin_hold_state(&db).await, (1, 1, 1));
    db.close().await;
}
#[tokio::test]
async fn postgres_coin_hold_release_includes_incremental_order_debt() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PORTAL_TEST_DATABASE_URL required");
    let order = coin_hold_fixture_with_first_reversal(&db, true).await;
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(db.target)
        .execute(&db.pool)
        .await
        .unwrap();
    for (event, minor, coins, debited) in [
        ("evt_increment_1", 200_i64, 100_i64, 30_i64),
        ("evt_increment_2", 250, 50, 40),
    ] {
        sqlx::query(
            "INSERT INTO stripe_events(event_id,body_sha256,outcome)
                     VALUES($1,$2,'applied')",
        )
        .bind(event)
        .bind(vec![0_u8; 32])
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO coin_capture_reversals
                      (id,order_id,event_id,payer,phase,minor_units,coins,allocated,debited,dispute_debit_proven)
                     VALUES($1,$2,$3,$4,'refund',$5,$6,0,$7,false)")
            .bind(Uuid::now_v7()).bind(order).bind(event).bind(db.target)
            .bind(minor).bind(coins).bind(debited).execute(&db.pool).await.unwrap();
    }
    let service = db.service();
    let staff = context(db.approver);
    let hold_id = hold_identity(&db).await;
    assert!(
        service
            .release_coin_hold(context(db.support), db.target, hold_id, "Reviewed")
            .await
            .is_err()
    );
    assert_eq!(service.coin_debt(staff, db.target).await.unwrap(), 80);
    assert_eq!(
        service
            .coin_hold(staff, db.target)
            .await
            .unwrap()
            .unwrap()
            .debt_coins,
        80
    );
    assert_eq!(
        service
            .release_coin_hold(staff, db.target, hold_id, "Reviewed")
            .await
            .unwrap(),
        Some(order)
    );
    let (receipt, audit): (i64, i64) = sqlx::query_as(
        "SELECT r.debt_coins,(a.after->>'debt_coins')::bigint FROM coin_purchase_hold_releases r
         JOIN audit_log a ON a.target=r.account_id::text AND a.action='players.coin_hold.released'
         WHERE r.hold_id=$1",
    )
    .bind(hold_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!((receipt, audit), (80, 80));
    assert_eq!(service.coin_debt(staff, db.target).await.unwrap(), 80);
    db.close().await;
}

#[tokio::test]
async fn postgres_coin_hold_release_audit_failure_keeps_the_hold() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    coin_hold_fixture(&db).await;
    sqlx::query("CREATE FUNCTION reject_test_audit() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''test audit unavailable''; END'").execute(&db.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER reject_test_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION reject_test_audit()").execute(&db.pool).await.unwrap();
    assert!(
        db.service()
            .release_coin_hold(
                context(db.approver),
                db.target,
                hold_identity(&db).await,
                "Reviewed"
            )
            .await
            .is_err()
    );
    assert_eq!(coin_hold_state(&db).await, (1, 0, 0));
    db.close().await;
}
async fn coin_hold_page(app: axum::Router, path: &str) -> String {
    let response = app
        .oneshot(
            Request::get(path)
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}
async fn coin_hold_post(
    app: axum::Router,
    path: &str,
    cookie: &str,
    body: String,
) -> (StatusCode, String) {
    let response = app
        .oneshot(
            Request::post(path)
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let location = response
        .headers()
        .get("location")
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    (response.status(), location)
}
#[tokio::test]
async fn postgres_http_coin_hold_release_csrf_permission_mfa_and_result() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let order = coin_hold_fixture(&db).await;
    let path = format!("/admin/players/{}", db.target);
    let app = |account: Uuid, mfa: bool| {
        http::router(
            db.pool.clone(),
            http::flags_from_lookup(&|key| match key {
                "OTERYN_ADMIN_PLAYERS" | "OTERYN_STRIPE_ENABLED" => Some("true".into()),
                _ => None,
            }),
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            KickBrowser { account, mfa },
            Staff,
            Backend { id: db.target },
        )
    };
    let hold = hold_identity(&db).await;
    let release = |csrf: &str, reason: &str| {
        format!("_csrf={csrf}&action=release-coin-hold&hold={hold}&reason={reason}")
    };
    // Support staff see no hold section and may not release.
    assert!(
        !coin_hold_page(app(db.support, true), &path)
            .await
            .contains("release-coin-hold")
    );
    let held = coin_hold_page(app(db.approver, true), &path).await;
    assert!(held.contains("value=\"release-coin-hold\""));
    assert!(held.contains("for=\"coin-hold-reason\""));
    assert!(held.contains(&order.to_string()));
    assert!(held.contains("Zaległy dług w monetach (spłacany najpierw z każdego zasilenia): 500"));
    let (cookie, csrf, _) = kick_session(app(db.support, true), &path).await;
    assert_eq!(
        coin_hold_post(
            app(db.support, true),
            &path,
            &cookie,
            release(&csrf, "Reviewed")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (cookie, csrf, _) = kick_session(app(db.approver, true), &path).await;
    for (body, status) in [
        (release("wrong", "Reviewed"), StatusCode::FORBIDDEN),
        (
            "action=release-coin-hold&reason=Reviewed".to_owned(),
            StatusCode::FORBIDDEN,
        ),
        (release(&csrf, ""), StatusCode::BAD_REQUEST),
        (
            format!("_csrf={csrf}&action=release-coin-hold"),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        assert_eq!(
            coin_hold_post(app(db.approver, true), &path, &cookie, body)
                .await
                .0,
            status
        );
    }
    // Without confirmed staff MFA the guard refuses before the handler.
    assert_eq!(
        coin_hold_post(
            app(db.approver, false),
            &path,
            &cookie,
            release(&csrf, "Reviewed")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(coin_hold_state(&db).await, (1, 0, 0));
    assert_eq!(
        coin_hold_post(
            app(db.approver, true),
            &path,
            &cookie,
            release(&csrf, "Debt+reviewed")
        )
        .await,
        (StatusCode::SEE_OTHER, format!("{path}?coin_hold=released"))
    );
    assert_eq!(coin_hold_state(&db).await, (0, 1, 1));
    assert!(
        coin_hold_page(
            app(db.approver, true),
            &format!("{path}?coin_hold=released")
        )
        .await
        .contains("role=\"status\"")
    );
    assert_eq!(
        coin_hold_post(
            app(db.approver, true),
            &path,
            &cookie,
            release(&csrf, "Debt+reviewed")
        )
        .await,
        (StatusCode::SEE_OTHER, format!("{path}?coin_hold=released"))
    );
    assert_eq!(coin_hold_state(&db).await, (0, 1, 1));
    db.close().await;
}

#[tokio::test]
async fn postgres_reset_rechecks_live_expiry_after_advisory_lock() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::open().await else {
        return;
    };
    let request = db
        .service()
        .request_reset(context(db.support), db.target, db.evidence, "Verified case")
        .await
        .unwrap();
    let mut lock = db.pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(71010)")
        .execute(&mut *lock)
        .await
        .unwrap();
    let service = db.service();
    let approver = db.approver;
    let target = db.target;
    let waiting = tokio::spawn(async move {
        service
            .approve_reset(context(approver), target, request)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // Expire after the approval transaction started, while it is still blocked.
    sqlx::query("UPDATE player_mfa_reset_requests SET expires_at=clock_timestamp() WHERE id=$1")
        .bind(request)
        .execute(&db.pool)
        .await
        .unwrap();
    lock.rollback().await.unwrap();
    assert!(matches!(waiting.await.unwrap(), Err(Error::Denied)));
    let state: (bool, bool, bool) =
        sqlx::query_as("SELECT reset,revoked,verified FROM test_security")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(state, (false, false, true));
    let approved: bool = sqlx::query_scalar(
        "SELECT approved_by IS NOT NULL FROM player_mfa_reset_requests WHERE id=$1",
    )
    .bind(request)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(!approved);
    db.close().await;
    eprintln!(
        "postgres_reset_rechecks_live_expiry_after_advisory_lock duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_identity_adapter_sessions_logout_and_two_person_reset() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Db::open().await.expect("PORTAL_TEST_DATABASE_URL required");
    for id in [db.target, db.support, db.approver] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'synthetic-hash','active','en',now())")
            .bind(id).bind(format!("{id}@example.invalid")).execute(&db.pool).await.unwrap();
    }
    let adapter = IdentityAccounts {
        accounts: oteryn_identity::accounts::Accounts {
            pool: db.pool.clone(),
        },
        projection: None,
    };
    let service = Players::new(
        db.pool.clone(),
        Flags {
            players: true,
            ..Flags::default()
        },
        Staff,
        adapter.clone(),
    );
    let ticket: Uuid = sqlx::query_scalar("INSERT INTO tickets(account_id,request_key,category,subject) VALUES($1,$2,'account','Identity review') RETURNING id")
        .bind(db.target).bind(Uuid::now_v7()).fetch_one(&db.pool).await.unwrap();
    // Seed every credential class, with no real bearer material.
    for statement in [
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,decode('01','hex'),true)",
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token) VALUES(decode(repeat('01',32),'hex'),$1,now()+interval '1 hour',now()+interval '1 hour','private-device',repeat('a',64))",
        "INSERT INTO oauth_authorization_codes(code_hash,account_id,client_id,redirect_uri,challenge,credential_hash) VALUES(decode(repeat('02',32),'hex'),$1,'test','https://example.invalid','test',decode(repeat('03',32),'hex'))",
        "INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash) VALUES(uuidv7(),$1,'test',decode(repeat('04',32),'hex'))",
        "INSERT INTO oauth_tokens(id,family_id,access_hash,refresh_hash) SELECT uuidv7(),id,decode(repeat('08',32),'hex'),decode(repeat('09',32),'hex') FROM oauth_token_families WHERE account_id=$1",
        "INSERT INTO account_password_resets(account_id,token_hash,expires_at) VALUES($1,decode(repeat('0a',32),'hex'),now()+interval '1 hour')",
        "INSERT INTO passkey_ceremonies(token_hash,session_hash,account_id,purpose,state) VALUES(decode(repeat('0b',32),'hex'),decode(repeat('0c',32),'hex'),$1,'authenticate','{}')",
        "INSERT INTO device_sessions(id,account_id,client_id,enrollment_token_id,game_generation,native_generation,absolute_expires_at,idle_expires_at) VALUES(uuidv7(),$1,uuidv7(),'test-enrollment',1,1,extract(epoch FROM now()+interval '1 hour')::bigint,extract(epoch FROM now()+interval '1 hour')::bigint)",
        "INSERT INTO device_session_credentials(secret_hash,family_id,sequence) SELECT decode(repeat('0d',32),'hex'),id,0 FROM device_sessions WHERE account_id=$1",
        "INSERT INTO game_login_tickets(ticket_hash,account_id,game_generation,native_generation,audience,expires_at) VALUES(decode(repeat('05',32),'hex'),$1,'1','1','oteryn-native-game-gateway',now()+interval '1 hour')",
        "INSERT INTO account_recovery_codes(account_id,code_hash) VALUES($1,decode(repeat('06',32),'hex'))",
        "INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) VALUES(decode(repeat('07',32),'hex'),$1,uuidv7(),decode('01','hex'),'trusted',now()+interval '1 hour')",
    ] {
        sqlx::query(statement)
            .bind(db.target)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let sessions = adapter.sessions(db.target).await.unwrap();
    // This assertion fails against the base's production IdentityAccounts stub.
    assert!(sessions.iter().any(|session| session.kind == "web"));
    assert!(sessions.iter().any(|session| session.kind == "oauth"));
    assert!(sessions.iter().any(|session| session.kind == "device"));
    assert!(
        sessions
            .iter()
            .any(|session| session.kind == "game-authorization")
    );
    // Use the production composition and real PortalIdentity/session guards.
    let host = "staff.test".to_owned();
    let lookup = |key: &str| match key {
        "OTERYN_ADMIN_PLAYERS" | "OTERYN_ADMIN_PANEL" => Some("true".to_owned()),
        "OTERYN_ADMIN_HOST" => Some(host.clone()),
        // Synthetic test key; grant checks never decrypt the fixture secret.
        "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
        _ => None,
    };
    let app = http::configured_router_from(db.pool.clone(), false, &lookup, |_| None).unwrap();
    let staff_cookie = staff_security_cookie(&db.pool, db.support, 'b').await;
    let approver_cookie = staff_security_cookie(&db.pool, db.approver, 'c').await;
    let path = format!("/admin/players/{}", db.target);
    let response = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("host", &host)
                .header("cookie", &staff_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = staff_cookie;
    let body = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!body.contains("private-device"));
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    sqlx::query("CREATE FUNCTION reject_staff_security_audit() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''test audit failure''; END'").execute(&db.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER reject_staff_security_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION reject_staff_security_audit()").execute(&db.pool).await.unwrap();
    assert_eq!(
        staff_security_post(
            &app,
            &path,
            &host,
            &cookie,
            csrf,
            "action=logout&reason=Support"
        )
        .await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_sessions WHERE account_id=$1")
            .bind(db.target)
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        1
    );
    sqlx::query("DROP TRIGGER reject_staff_security_audit ON audit_log")
        .execute(&db.pool)
        .await
        .unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::post(&path)
                .header("host", &host)
                .header("origin", format!("https://{host}"))
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&action=logout&reason=Support"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let active_credentials = [
        "SELECT count(*) FROM web_sessions WHERE account_id=$1",
        "SELECT count(*) FROM oauth_authorization_codes WHERE account_id=$1 AND revoked_at IS NULL",
        "SELECT count(*) FROM oauth_token_families WHERE account_id=$1 AND revoked_at IS NULL",
        "SELECT count(*) FROM device_sessions WHERE account_id=$1 AND revoked_at IS NULL",
        "SELECT count(*) FROM game_login_tickets WHERE account_id=$1 AND used_at IS NULL",
        "SELECT count(*) FROM oauth_tokens t JOIN oauth_token_families f ON f.id=t.family_id WHERE f.account_id=$1 AND f.revoked_at IS NULL",
        "SELECT count(*) FROM device_session_credentials c JOIN device_sessions d ON d.id=c.family_id WHERE d.account_id=$1 AND d.revoked_at IS NULL",
        "SELECT count(*) FROM account_password_resets WHERE account_id=$1 AND used_at IS NULL",
        "SELECT count(*) FROM passkey_ceremonies WHERE account_id=$1",
        "SELECT count(*) FROM account_mfa_tokens WHERE account_id=$1",
    ];
    for statement in active_credentials {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(statement)
                .bind(db.target)
                .fetch_one(&db.pool)
                .await
                .unwrap(),
            0
        );
    }
    // Issue new state after logout, so reset independently proves full revocation.
    for statement in [
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token) VALUES(decode(repeat('10',32),'hex'),$1,now()+interval '1 hour',now()+interval '1 hour','reset-device',repeat('a',64))",
        "INSERT INTO oauth_authorization_codes(code_hash,account_id,client_id,redirect_uri,challenge,credential_hash) VALUES(decode(repeat('11',32),'hex'),$1,'test','https://example.invalid','test',decode('01','hex'))",
        "INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash) VALUES(uuidv7(),$1,'reset-client',decode('01','hex'))",
        "INSERT INTO oauth_tokens(id,family_id,access_hash,refresh_hash) SELECT uuidv7(),id,decode(repeat('12',32),'hex'),decode(repeat('13',32),'hex') FROM oauth_token_families WHERE account_id=$1 AND client_id='reset-client'",
        "INSERT INTO device_sessions(id,account_id,client_id,enrollment_token_id,game_generation,native_generation,absolute_expires_at,idle_expires_at) VALUES(uuidv7(),$1,uuidv7(),'reset-enrollment',1,1,extract(epoch FROM now()+interval '1 hour')::bigint,extract(epoch FROM now()+interval '1 hour')::bigint)",
        "INSERT INTO device_session_credentials(secret_hash,family_id,sequence) SELECT decode(repeat('14',32),'hex'),id,0 FROM device_sessions WHERE account_id=$1 AND enrollment_token_id='reset-enrollment'",
        "INSERT INTO game_login_tickets(ticket_hash,account_id,game_generation,native_generation,audience,expires_at) VALUES(decode(repeat('15',32),'hex'),$1,'1','1','oteryn-native-game-gateway',now()+interval '1 hour')",
        "UPDATE account_password_resets SET used_at=NULL WHERE account_id=$1",
        "INSERT INTO passkey_ceremonies(token_hash,session_hash,account_id,purpose,state) VALUES(decode(repeat('16',32),'hex'),decode(repeat('17',32),'hex'),$1,'authenticate','{}')",
        "INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) VALUES(decode(repeat('18',32),'hex'),$1,uuidv7(),decode('01','hex'),'trusted',now()+interval '1 hour')",
    ] {
        sqlx::query(statement)
            .bind(db.target)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    assert_eq!(
        staff_security_post(
            &app,
            &path,
            &host,
            &cookie,
            "wrong",
            &format!("action=verify-identity&ticket={ticket}")
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        staff_security_post(
            &app,
            &format!("/admin/players/{}", db.approver),
            &host,
            &cookie,
            csrf,
            &format!("action=verify-identity&ticket={ticket}")
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM support_mfa_reset_evidence")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    let response = app
        .clone()
        .oneshot(
            Request::post(&path)
                .header("host", &host)
                .header("origin", format!("https://{host}"))
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&action=verify-identity&ticket={ticket}"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let evidence: Uuid = response.headers()["location"]
        .to_str()
        .unwrap()
        .split("?evidence=")
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let issued_metadata: (Uuid,Uuid,Uuid,bool) = sqlx::query_as("SELECT ticket_id,account_id,verified_by,expires_at>clock_timestamp() AND consumed_at IS NULL FROM support_mfa_reset_evidence WHERE id=$1").bind(evidence).fetch_one(&db.pool).await.unwrap();
    assert_eq!(issued_metadata, (ticket, db.target, db.support, true));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE action='players.mfa_reset.identity_verified'"
        )
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        1
    );
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("{path}?evidence={evidence}"))
                .header("host", &host)
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let issued = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(issued.contains(&format!("name=\"evidence\" value=\"{evidence}\"")));
    assert!(
        service
            .request_reset(context(db.support), db.target, Uuid::now_v7(), "Unverified")
            .await
            .is_err()
    );
    sqlx::query("UPDATE support_mfa_reset_evidence SET expires_at=clock_timestamp()-interval '1 second' WHERE id=$1").bind(evidence).execute(&db.pool).await.unwrap();
    assert!(
        service
            .request_reset(context(db.support), db.target, evidence, "Expired")
            .await
            .is_err()
    );
    sqlx::query("UPDATE support_mfa_reset_evidence SET expires_at=clock_timestamp()+interval '1 hour' WHERE id=$1").bind(evidence).execute(&db.pool).await.unwrap();
    let response = staff_security_post(
        &app,
        &path,
        &host,
        &cookie,
        csrf,
        &format!("action=request-reset&evidence={evidence}&reason=Verified"),
    )
    .await;
    assert_eq!(response, StatusCode::SEE_OTHER);
    let request: Uuid =
        sqlx::query_scalar("SELECT id FROM player_mfa_reset_requests WHERE account_id=$1")
            .bind(db.target)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        staff_security_post(
            &app,
            &path,
            &host,
            &cookie,
            csrf,
            &format!("action=approve-reset&request={request}")
        )
        .await,
        StatusCode::FORBIDDEN
    );
    let response = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("host", &host)
                .header("cookie", &approver_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let approval_body = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let approval_csrf = approval_body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    assert_eq!(
        staff_security_post(
            &app,
            &path,
            &host,
            &approver_cookie,
            approval_csrf,
            &format!("action=approve-reset&request={request}")
        )
        .await,
        StatusCode::SEE_OTHER
    );
    assert!(
        service
            .request_reset(context(db.support), db.target, evidence, "Replay")
            .await
            .is_err()
    );
    for statement in [
        "SELECT count(*) FROM account_mfa_totp WHERE account_id=$1",
        "SELECT count(*) FROM account_recovery_codes WHERE account_id=$1",
    ] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(statement)
                .bind(db.target)
                .fetch_one(&db.pool)
                .await
                .unwrap(),
            0
        );
    }
    for statement in active_credentials {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(statement)
                .bind(db.target)
                .fetch_one(&db.pool)
                .await
                .unwrap(),
            0
        );
    }
    db.close().await;
    eprintln!(
        "postgres_identity_adapter_sessions_logout_and_two_person_reset duration: {:?}",
        started.elapsed()
    );
}

async fn email_change_presence(pool: &PgPool, origin: &str) -> (PgConnection, PgConnection) {
    use oteryn_identity::email_change::readiness::{Role, advertise};

    (
        advertise(pool, Role::Web, origin).await.unwrap(),
        advertise(pool, Role::Worker, origin).await.unwrap(),
    )
}

#[tokio::test]
async fn postgres_http_staff_assisted_email_change() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PORTAL_TEST_DATABASE_URL required");
    let _presence = email_change_presence(&db.pool, "https://portal.example.invalid").await;
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
         VALUES($1,'staff@example.invalid','synthetic-hash','active','en',now())",
    )
    .bind(db.approver)
    .execute(&db.pool)
    .await
    .unwrap();
    let lookup = |key: &str| match key {
        "OTERYN_ADMIN_PLAYERS"
        | "OTERYN_ADMIN_PANEL"
        | "OTERYN_ADMIN_ACCOUNT_SECURITY_EDITS_ENABLED"
        | "OTERYN_ACCOUNT_EMAIL_CHANGE" => Some("true".into()),
        "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
        "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.example.invalid".into()),
        "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
        _ => None,
    };
    let app = http::configured_router_from(db.pool.clone(), false, &lookup, |_| {
        lookup("OTERYN_PUBLIC_ORIGIN")
    })
    .unwrap();
    let cookie = staff_security_cookie(&db.pool, db.approver, 'b').await;
    let csrf = "a".repeat(64);
    for (locale, subject, intro) in [
        ("en", "Email security", "Staff proposed"),
        (
            "pl",
            "Bezpieczeństwo adresu e-mail",
            "Zespół pomocy zaproponował",
        ),
    ] {
        let owner = Uuid::now_v7();
        let old_address = format!("owner-{locale}@example.invalid");
        let new_address = format!("new-{locale}@example.invalid");
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'synthetic-hash','active',$3,now())",
        )
        .bind(owner)
        .bind(&old_address)
        .bind(locale)
        .execute(&db.pool)
        .await
        .unwrap();
        let path = format!("/admin/players/{owner}");
        let post = |body| {
            app.clone().oneshot(
                Request::post(&path)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("accept-language", locale)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let action = format!(
            "action=account-email&reason=support_case&submission={}",
            Uuid::now_v7()
        );
        for (body, status) in [
            (
                format!("{action}&body={new_address}"),
                StatusCode::FORBIDDEN,
            ),
            (
                format!("_csrf={csrf}&{action}&body=invalid"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            assert_eq!(post(body).await.unwrap().status(), status, "{locale}");
            let writes: (i64, i64, i64) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM account_email_changes WHERE account_id=$1),
                        (SELECT count(*) FROM account_email_change_mail m
                         JOIN account_email_changes c ON c.id=m.change_id WHERE c.account_id=$1),
                        (SELECT count(*) FROM audit_log WHERE target=$1::uuid::text)",
            )
            .bind(owner)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            assert_eq!(writes, (0, 0, 0));
            let current: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
                .bind(owner)
                .fetch_one(&db.pool)
                .await
                .unwrap();
            assert_eq!(current, old_address);
        }
        let response = post(format!("_csrf={csrf}&{action}&body={new_address}"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{locale}");
        assert_eq!(response.headers()["location"], path);

        let proposals: Vec<(Uuid, String, bool)> = sqlx::query_as(
            "SELECT id, new_email, initiated_by_staff AND owner_approved_at IS NULL
                    AND confirmed_at IS NULL AND applied_at IS NULL AND cancelled_at IS NULL
             FROM account_email_changes WHERE account_id=$1",
        )
        .bind(owner)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        let [(proposal, proposed_address, pending)] = proposals.as_slice() else {
            panic!("expected one proposal for {locale}, got {proposals:?}");
        };
        assert_eq!(proposed_address, &new_address);
        assert!(pending);
        let current: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
            .bind(owner)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(current, old_address);

        let notices: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT recipient,subject,body FROM account_email_change_mail WHERE change_id=$1",
        )
        .bind(proposal)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        let [(recipient, notice_subject, body)] = notices.as_slice() else {
            panic!("expected one owner notice for {locale}");
        };
        assert_eq!(recipient, &old_address);
        assert_eq!(notice_subject, subject);
        let parts: Vec<_> = body.split("\n\n").collect();
        let link = format!("https://portal.example.invalid/{locale}/account/security/email");
        assert_eq!(parts.len(), 3);
        assert!(parts[0].starts_with(intro), "{locale}");
        assert_eq!(parts[1..], [new_address.as_str(), link.as_str()]);

        let audits: Vec<(Uuid, String, serde_json::Value, String)> =
            sqlx::query_as("SELECT actor,action,after,staff_reason FROM audit_log WHERE target=$1")
                .bind(owner.to_string())
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            audits,
            [(
                db.approver,
                "players.email.change_requested".into(),
                json!({"pending": true, "request": proposal}),
                "support_case".into(),
            )]
        );
    }
    db.close().await;
}

async fn staff_security_cookie(pool: &PgPool, account: Uuid, marker: char) -> String {
    let bearer = marker.to_string().repeat(64);
    let grant = oteryn_identity::mfa::random_token().unwrap();
    let generation: Uuid = sqlx::query_scalar("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,decode('01','hex'),true) RETURNING generation").bind(account).fetch_one(pool).await.unwrap();
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) VALUES($1,$2,$3,$4,'grant',now()+interval '1 hour')").bind(oteryn_identity::mfa::digest(&grant)).bind(account).bind(generation).bind(oteryn_identity::mfa::digest("synthetic-hash")).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,data,authorization_generation) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',repeat('a',64),$3,(SELECT native_security_generation FROM accounts WHERE id=$2))").bind(oteryn_identity::mfa::digest(&bearer)).bind(account).bind(json!({"mfa_grant":grant})).execute(pool).await.unwrap();
    format!("__Host-oteryn_session={bearer}")
}
async fn staff_security_post(
    app: &axum::Router,
    path: &str,
    host: &str,
    cookie: &str,
    csrf: &str,
    action: &str,
) -> StatusCode {
    app.clone()
        .oneshot(
            Request::post(path)
                .header("host", host)
                .header("origin", format!("https://{host}"))
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&{action}")))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

fn staff_email_submission(html: &str) -> Uuid {
    html.split_once("id=\"account-email\"")
        .unwrap()
        .0
        .rsplit_once("<form")
        .unwrap()
        .1
        .split_once("name=\"submission\" value=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
        .parse()
        .unwrap()
}

#[tokio::test]
async fn postgres_staff_email_requires_worker_delivery() {
    const CASE: &str = "OTERYN_TEST_STAFF_EMAIL_CASE";
    const HOST: &str = "staff.test";
    const ORIGIN: &str = "https://portal.example.invalid";
    const WORKER_ORIGIN: &str = "OTERYN_ADMIN_ACCOUNT_EMAIL_WORKER_ORIGIN";
    let Ok(case) = std::env::var(CASE) else {
        for (case, worker_origin) in [
            ("missing-smtp", None),
            ("invalid-tls", None),
            ("invalid-origin", None),
            ("worker-absent", None),
            ("disabled", None),
            ("split-host", Some("https://localhost:18443")),
            ("matched-worker", Some(ORIGIN)),
            ("invalid-worker-origin", Some("")),
            ("ready", None),
        ] {
            let mut test = std::process::Command::new(std::env::current_exe().unwrap());
            test.args([
                "--exact",
                "players::tests::postgres_staff_email_requires_worker_delivery",
                "--nocapture",
            ])
            .env(CASE, case)
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_PLAYERS", "true")
            .env("OTERYN_ADMIN_HOST", HOST)
            .env("OTERYN_ADMIN_ACCOUNT_SECURITY_EDITS_ENABLED", "true")
            .env(
                "OTERYN_ACCOUNT_EMAIL_CHANGE",
                if case == "disabled" { "false" } else { "true" },
            )
            .env("OTERYN_MFA_KEY", "ab".repeat(32))
            .env(
                "OTERYN_PUBLIC_ORIGIN",
                if case == "invalid-origin" {
                    "https://other@portal.example.invalid"
                } else {
                    ORIGIN
                },
            )
            .env("OTERYN_SMTP_HOST", "localhost")
            .env("OTERYN_SMTP_USERNAME", "fixture")
            .env("OTERYN_SMTP_PASSWORD", "fixture")
            .env("OTERYN_SMTP_FROM", "sender@example.invalid")
            .env(
                "OTERYN_SMTP_TLS_MODE",
                if case == "invalid-tls" {
                    "plain"
                } else {
                    "starttls"
                },
            )
            .env_remove("OTERYN_SMTP_PORT")
            .env_remove(WORKER_ORIGIN);
            if let Some(worker_origin) = worker_origin {
                test.env(WORKER_ORIGIN, worker_origin);
            }
            if case == "missing-smtp" {
                test.env_remove("OTERYN_SMTP_HOST");
            }
            assert!(test.status().unwrap().success(), "delivery case {case}");
        }
        return;
    };

    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PORTAL_TEST_DATABASE_URL required");
    for (id, email, locale) in [
        (db.approver, "admin@example.invalid", "en"),
        (db.target, "player@example.invalid", "pl"),
    ] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'synthetic-hash','active',$3,now())")
            .bind(id).bind(email).bind(locale).execute(&db.pool).await.unwrap();
    }
    let _presence = if matches!(
        case.as_str(),
        "ready" | "matched-worker" | "split-host" | "invalid-worker-origin"
    ) {
        Some(email_change_presence(&db.pool, ORIGIN).await)
    } else {
        None
    };
    let _web_only = if case == "worker-absent" {
        Some(
            oteryn_identity::email_change::readiness::advertise(
                &db.pool,
                oteryn_identity::email_change::readiness::Role::Web,
                ORIGIN,
            )
            .await
            .unwrap(),
        )
    } else {
        None
    };
    let cookie = staff_security_cookie(&db.pool, db.approver, 'c').await;
    let app = http::configured_router(db.pool.clone(), false).unwrap();
    let path = format!("/admin/players/{}", db.target);
    let page = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("host", HOST)
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let html = to_bytes(page.into_body(), 100_000).await.unwrap();
    let html = std::str::from_utf8(&html).unwrap();
    let ready = matches!(case.as_str(), "ready" | "matched-worker");
    assert_eq!(html.contains("value=\"account-email\""), ready, "{case}");
    assert!(html.contains("value=\"account-status\""), "{case}");
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let submission = if ready {
        staff_email_submission(html)
    } else {
        Uuid::now_v7()
    };
    let form = "action=account-email&reason=support_case&body=NEXT%40example.invalid";
    let action = format!("{form}&submission={submission}");
    let status = staff_security_post(&app, &path, HOST, &cookie, csrf, &action).await;
    assert_eq!(
        status,
        if ready {
            StatusCode::SEE_OTHER
        } else {
            StatusCode::FORBIDDEN
        },
        "{case}"
    );

    if ready {
        let bad = format!(
            "action=account-email&reason=support_case&body=invalid&submission={submission}"
        );
        assert_eq!(
            staff_security_post(&app, &path, HOST, &cookie, csrf, &bad).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            staff_security_post(&app, &path, HOST, &cookie, "invalid-csrf", &action).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            staff_security_post(&app, &path, HOST, &cookie, csrf, &action).await,
            StatusCode::SEE_OTHER
        );
        let another = format!("{form}&submission={}", Uuid::now_v7());
        assert_eq!(
            staff_security_post(&app, &path, HOST, &cookie, csrf, &another).await,
            StatusCode::CONFLICT
        );
    }

    if case == "split-host" {
        let suspend = "action=account-status&reason=support_case&body=suspended";
        assert_eq!(
            staff_security_post(&app, &path, HOST, &cookie, csrf, suspend).await,
            StatusCode::SEE_OTHER
        );
    }

    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM account_email_changes),
                (SELECT count(*) FROM account_email_change_mail),
                (SELECT count(*) FROM audit_log WHERE action='players.email.change_requested')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    if ready {
        assert_eq!(counts, (1, 1, 1));
        let state: (String, bool, bool) = sqlx::query_as(
            "SELECT new_email, initiated_by_staff, owner_approved_at IS NULL
             FROM account_email_changes WHERE account_id=$1",
        )
        .bind(db.target)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(state, ("next@example.invalid".into(), true, true));

        let mut worker = oteryn_identity::email_change::Worker::configured(db.pool.clone())
            .unwrap()
            .unwrap();
        let sender = std::sync::Arc::new(oteryn_notify::CaptureSender::default());
        worker.sender = sender.clone();
        if case == "matched-worker" {
            worker.service.origin = "https://localhost:18443".into();
            worker.tick().await.unwrap();
            assert!(sender.emails.lock().unwrap().is_empty());
            let pending: bool = sqlx::query_scalar(
                "SELECT delivered_at IS NULL AND delivery_attempts = 0 AND body <> ''
                 FROM account_email_change_mail",
            )
            .fetch_one(&db.pool)
            .await
            .unwrap();
            assert!(pending);

            let changed_origin = email_change_presence(&db.pool, &worker.service.origin).await;
            worker.tick().await.unwrap();
            assert!(sender.emails.lock().unwrap().is_empty());
            drop(changed_origin);
            let deferred: bool = sqlx::query_scalar(
                "SELECT delivered_at IS NULL AND delivery_attempts = 1
                        AND next_attempt_at > now() AND body <> ''
                 FROM account_email_change_mail",
            )
            .fetch_one(&db.pool)
            .await
            .unwrap();
            assert!(deferred);
            sqlx::query("UPDATE account_email_change_mail SET next_attempt_at=now()")
                .execute(&db.pool)
                .await
                .unwrap();
            worker.service.origin = ORIGIN.into();
        }
        worker.tick().await.unwrap();
        {
            let emails = sender.emails.lock().unwrap();
            assert_eq!(emails.len(), 1);
            assert_eq!(emails[0].recipient, "player@example.invalid");
            assert!(
                emails[0]
                    .text
                    .ends_with(&format!("{ORIGIN}/pl/account/security/email"))
            );
        }
        let delivered: bool = sqlx::query_scalar(
            "SELECT delivered_at IS NOT NULL AND body = '' FROM account_email_change_mail",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(delivered);
    } else {
        assert_eq!(counts, (0, 0, 0));
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_staff_email_replay_preserves_password_reset_cancellation() {
    use oteryn_identity::{breach, email_change, export, reset, verify::token_hash};
    const HOST: &str = "staff.test";
    const OWNER_EMAIL: &str = "player@example.invalid";
    const ORIGIN: &str = "https://portal.example.invalid";
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PORTAL_TEST_DATABASE_URL required");
    let _presence = email_change_presence(&db.pool, ORIGIN).await;
    for (id, email) in [
        (db.approver, "admin@example.invalid"),
        (db.target, OWNER_EMAIL),
    ] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'synthetic-hash','active','en',now())")
            .bind(id).bind(email).execute(&db.pool).await.unwrap();
    }
    let cookie = staff_security_cookie(&db.pool, db.approver, 'c').await;
    let make_app = |pool| {
        http::configured_router_from(
            pool,
            false,
            &|key| match key {
                "OTERYN_ADMIN_PANEL"
                | "OTERYN_ADMIN_PLAYERS"
                | "OTERYN_ADMIN_ACCOUNT_SECURITY_EDITS_ENABLED" => Some("true".into()),
                "OTERYN_ADMIN_HOST" => Some(HOST.into()),
                "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
                _ => None,
            },
            |_| Some(ORIGIN.into()),
        )
        .unwrap()
    };
    let path = format!("/admin/players/{}", db.target);
    let csrf = "a".repeat(64);
    let submission = Uuid::now_v7();
    let fields = "action=account-email&reason=support_case&body=NEXT%40example.invalid";
    let form = format!("{fields}&submission={submission}");
    let app = make_app(db.pool.clone());
    assert_eq!(
        staff_security_post(&app, &path, HOST, &cookie, &csrf, &form).await,
        StatusCode::SEE_OTHER
    );
    drop(app);
    let original: Uuid = sqlx::query_scalar(
        "SELECT id FROM account_email_changes WHERE account_id=$1 AND cancelled_at IS NULL",
    )
    .bind(db.target)
    .fetch_one(&db.pool)
    .await
    .unwrap();

    let token = "b".repeat(64);
    sqlx::query("INSERT INTO account_password_resets(account_id,token_hash,expires_at,recovery_email) VALUES($1,$2,now()+interval '1 hour',$3)")
        .bind(db.target).bind(token_hash(&token)).bind(OWNER_EMAIL).execute(&db.pool).await.unwrap();
    let password = "A new password for the reset fixture";
    let digest = breach::sha1_hex(password);
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,complete,complete_xact,expires_at) VALUES($1,ARRAY[]::text[],true,pg_current_xact_id(),now()+interval '1 hour')")
        .bind(&digest[..5]).execute(&db.pool).await.unwrap();
    assert_eq!(
        reset::complete(
            &db.pool,
            reset::Input {
                email: OWNER_EMAIL.into(),
                token,
                password: password.into(),
                password_confirmation: password.into(),
            },
        )
        .await
        .unwrap(),
        reset::Completion::Completed
    );
    let cancelled_at: time::OffsetDateTime =
        sqlx::query_scalar("SELECT cancelled_at FROM account_email_changes WHERE id=$1")
            .bind(original)
            .fetch_one(&db.pool)
            .await
            .unwrap();

    let options = db
        .pool
        .connect_options()
        .as_ref()
        .clone()
        .options([("search_path", &db.schema)]);
    let restarted_pool = PgPoolOptions::new().connect_with(options).await.unwrap();
    let app = make_app(restarted_pool.clone());
    assert_eq!(
        staff_security_post(&app, &path, HOST, &cookie, &csrf, &form).await,
        StatusCode::SEE_OTHER
    );
    let proposals: Vec<(Uuid, Option<time::OffsetDateTime>)> = sqlx::query_as(
        "SELECT id,cancelled_at FROM account_email_changes WHERE account_id=$1 ORDER BY id",
    )
    .bind(db.target)
    .fetch_all(&restarted_pool)
    .await
    .unwrap();
    assert_eq!(proposals, [(original, Some(cancelled_at))]);
    let altered = form.replace("NEXT%40", "OTHER%40");
    assert_eq!(
        staff_security_post(&app, &path, HOST, &cookie, &csrf, &altered).await,
        StatusCode::CONFLICT
    );
    for invalid in [
        fields.to_owned(),
        format!("{fields}&submission={}", Uuid::nil()),
    ] {
        assert_eq!(
            staff_security_post(&app, &path, HOST, &cookie, &csrf, &invalid).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        staff_security_post(&app, &path, HOST, &cookie, "invalid-csrf", &form).await,
        StatusCode::FORBIDDEN
    );
    for statement in [
        "SELECT change_id FROM account_email_change_mail",
        "SELECT (after->>'request')::uuid FROM audit_log WHERE action='players.email.change_requested'",
    ] {
        let ids: Vec<Uuid> = sqlx::query_scalar(statement)
            .fetch_all(&restarted_pool)
            .await
            .unwrap();
        assert_eq!(ids, [original]);
    }

    let sender = std::sync::Arc::new(oteryn_notify::CaptureSender::default());
    let worker = email_change::Worker {
        service: email_change::Service {
            pool: restarted_pool.clone(),
            enabled: true,
            security: std::sync::Arc::new(email_change::DenySecurity),
            origin: ORIGIN.into(),
        },
        sender: sender.clone(),
    };
    worker.tick().await.unwrap();
    assert!(sender.emails.lock().unwrap().is_empty());

    let owner_session = "d".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until,authorization_generation) SELECT $1,id,$2,'test',now()+interval '1 hour',now()+interval '1 hour',now()+interval '5 minutes',native_security_generation FROM accounts WHERE id=$3")
        .bind(token_hash(&owner_session)).bind(&csrf).bind(db.target).execute(&restarted_pool).await.unwrap();
    let body = export::stream_download(
        &restarted_pool,
        &export::ExportConfig { enabled: true },
        &owner_session,
    )
    .await
    .unwrap();
    let export: serde_json::Value =
        serde_json::from_slice(&to_bytes(body, 1_000_000).await.unwrap()).unwrap();
    let changes = export["account_email_changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["id"], original.to_string());
    assert!(changes[0]["cancelled_at"].is_string());
    assert!(changes[0].get("staff_submission_id").is_none());
    assert!(changes[0].get("staff_submission_actor").is_none());

    let page = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("host", HOST)
                .header("cookie", &cookie)
                .header("accept-language", "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let html = to_bytes(page.into_body(), 100_000).await.unwrap();
    let html = std::str::from_utf8(&html).unwrap();
    assert!(!html.contains("An email change is awaiting owner approval"));
    let fresh_submission = staff_email_submission(html);
    assert_ne!(submission, fresh_submission);
    let fresh_form = format!("{fields}&submission={fresh_submission}");
    assert_eq!(
        staff_security_post(&app, &path, HOST, &cookie, &csrf, &fresh_form).await,
        StatusCode::SEE_OTHER
    );
    let live: (i64, bool) = sqlx::query_as(
        "SELECT count(*), bool_and(id <> $2) FROM account_email_changes
         WHERE account_id=$1 AND cancelled_at IS NULL",
    )
    .bind(db.target)
    .bind(original)
    .fetch_one(&restarted_pool)
    .await
    .unwrap();
    assert_eq!(live, (1, true));
    restarted_pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn postgres_stale_hold_form_preserves_replacement_and_receipt() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Db::open().await.expect("PORTAL_TEST_DATABASE_URL required");
    let order = coin_hold_fixture(&db).await;
    let old = hold_identity(&db).await;
    let path = format!("/admin/players/{}", db.target);
    let app = http::router(
        db.pool.clone(),
        Flags {
            players: true,
            characters: false,
            coin_holds: true,
            ..Flags::default()
        },
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        KickBrowser {
            account: db.approver,
            mfa: true,
        },
        Staff,
        Backend { id: db.target },
    );
    let (cookie, csrf, _) = kick_session(app.clone(), &path).await;
    let reviewed_form =
        format!("_csrf={csrf}&action=release-coin-hold&hold={old}&reason=Reviewed+H1");
    assert_eq!(
        coin_hold_post(app.clone(), &path, &cookie, reviewed_form.clone())
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    // Even another hold of the same order has a distinct instance identity.
    let replacement: Uuid = sqlx::query_scalar("INSERT INTO coin_purchase_holds(account_id,order_id,reason) VALUES($1,$2,'reversal_insufficient_balance') RETURNING hold_id")
        .bind(db.target).bind(order).fetch_one(&db.pool).await.unwrap();
    assert_ne!(old, replacement);
    assert_eq!(
        coin_hold_post(app.clone(), &path, &cookie, reviewed_form).await,
        (StatusCode::SEE_OTHER, format!("{path}?coin_hold=released"))
    );
    assert_eq!(hold_identity(&db).await, replacement);
    assert_eq!(coin_hold_state(&db).await, (1, 1, 1));
    let stale_unknown = format!(
        "_csrf={csrf}&action=release-coin-hold&hold={}&reason=Unreviewed",
        Uuid::now_v7()
    );
    assert_eq!(
        coin_hold_post(app, &path, &cookie, stale_unknown).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(hold_identity(&db).await, replacement);
    db.close().await;
    eprintln!(
        "postgres_stale_hold_form_preserves_replacement_and_receipt duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn drc_kick_rechecks_grant_after_revocation_counter_wait() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    let kicker = kick_fixture(&db).await;
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'kicker@example.invalid','synthetic-hash','active','en',now())").bind(kicker).execute(&db.pool).await.unwrap();
    staff_security_cookie(&db.pool, kicker, 'd').await;
    let (session_hash, grant_hash): (Vec<u8>, Vec<u8>) = sqlx::query_as("SELECT s.id_hash,t.token_hash FROM web_sessions s JOIN account_mfa_tokens t ON t.account_id=s.account_id WHERE s.account_id=$1").bind(kicker).fetch_one(&db.pool).await.unwrap();
    let mut context = context(kicker);
    context.session_proof = Some(crate::rbac::SessionProof {
        session_hash: session_hash.try_into().unwrap(),
        grant_hash: grant_hash.try_into().unwrap(),
    });
    let mut blocker = db.pool.begin().await.unwrap();
    sqlx::query("SELECT * FROM identity_security_revocation_counter FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    sqlx::query("UPDATE account_mfa_tokens SET expires_at=clock_timestamp()+interval '1500 milliseconds' WHERE account_id=$1").bind(kicker).execute(&db.pool).await.unwrap();
    let service = db.service();
    let target = db.target;
    let task = tokio::spawn(async move {
        service
            .kick(context, target, Uuid::now_v7(), "counter wait")
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid)))").bind(pid).fetch_one(&db.pool).await.unwrap();
            if waiting { break }
            tokio::task::yield_now().await;
        }
    }).await.expect("kick never waited on the revocation counter");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let expired: bool = sqlx::query_scalar(
                "SELECT expires_at<=clock_timestamp() FROM account_mfa_tokens WHERE account_id=$1",
            )
            .bind(kicker)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            if expired {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("MFA grant did not expire within the mutation budget");
    blocker.rollback().await.unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("kick did not finish after counter release")
        .unwrap();
    assert!(
        matches!(result, Err(Error::Authorization(_))),
        "expired grant authorized kick: {result:?}"
    );
    assert_eq!(kick_state(&db).await.0, 1);
    assert_eq!(kick_state(&db).await.3, 0);
    let audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='players.kick'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(audits, 0);
    db.close().await;
}
#[tokio::test]
async fn postgres_http_kick_only_moderator_sees_only_the_kick_view() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    kick_fixture(&db).await;
    let moderator = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
         VALUES($1,'moderator@example.test','test-only','active',now(),'en')",
    )
    .bind(moderator)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'")
        .bind(moderator)
        .execute(&db.pool)
        .await
        .unwrap();
    let path = format!("/admin/players/{}", db.target);
    let app = |account: Uuid, game_revocation_export| {
        http::router(
            db.pool.clone(),
            Flags {
                players: true,
                characters: false,
                coin_holds: false,
                game_revocation_export,
            },
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            KickBrowser { account, mfa: true },
            Staff,
            Backend { id: db.target },
        )
    };
    // Support staff still get the full support view.
    let response = app(db.support, true)
        .oneshot(
            Request::get(&path)
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("value=\"note\""));
    assert!(body.contains("value=\"logout\""));
    for id in [db.target, Uuid::now_v7()] {
        let disabled = app(moderator, false)
            .oneshot(
                Request::get(format!("/admin/players/{id}"))
                    .header("host", "staff.test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(disabled.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    // A kick-only moderator reaches the kick view and nothing else.
    let response = app(moderator, true)
        .oneshot(
            Request::get(&path)
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let body = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let request = body
        .split_once("name=\"request\" value=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
        .parse::<Uuid>()
        .unwrap();
    assert!(body.contains("value=\"kick\""));
    for hidden in [
        "value=\"note\"",
        "value=\"logout\"",
        "value=\"verify-identity\"",
        "value=\"request-reset\"",
        "value=\"approve-reset\"",
        "action=\"/admin/players\"",
        "kick-target@example.invalid",
    ] {
        assert!(!body.contains(hidden), "kick view leaks {hidden}");
    }
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    crate::test_staff::browser(&db.pool, moderator, &cookie)
        .await
        .unwrap();
    // Support data and actions stay refused for the moderator.
    let search = app(moderator, true)
        .oneshot(
            Request::get("/admin/players?q=kick-target")
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        kick_post(
            app(moderator, true),
            &path,
            &cookie,
            format!(
                "_csrf={csrf}&action=note&body=Note&reason=support_case&submission={}",
                Uuid::now_v7()
            )
        )
        .await,
        StatusCode::FORBIDDEN
    );
    let views: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='players.kick.view' AND actor=$1",
    )
    .bind(moderator)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(views, 1);
    assert_eq!(
        kick_post(
            app(moderator, true),
            &path,
            &cookie,
            format!("_csrf={csrf}&action=kick&request={request}&reason=Abusive+session")
        )
        .await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        kick_state(&db).await,
        (2, "active".into(), "synthetic-hash".into(), 1)
    );
    db.close().await;
}

#[tokio::test]
async fn r8_self_logout_revokes_operator_session() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.unwrap();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'self@example.invalid','fixture','active','en',now())").bind(db.support).execute(&db.pool).await.unwrap();
    let mut actor = context(db.support);
    actor.session_proof = Some(
        crate::test_staff::proof(&db.pool, db.support)
            .await
            .unwrap(),
    );
    let service = Players::new(
        db.pool.clone(),
        db.service().flags,
        Staff,
        IdentityAccounts {
            accounts: oteryn_identity::accounts::Accounts {
                pool: db.pool.clone(),
            },
            projection: None,
        },
    );
    let result = service.logout_all(actor, db.support, "Self logout").await;
    assert!(result.is_ok(), "self logout returned {result:?}");
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
            .bind(db.support)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
    db.close().await;
}

#[tokio::test]
async fn self_kick_commits_with_live_session() {
    let db = Db::open().await.expect("PostgreSQL required");
    let kicker = kick_fixture(&db).await;
    sqlx::query("UPDATE account_roles SET account_id=$1 WHERE account_id=$2")
        .bind(db.target)
        .bind(kicker)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut actor = context(db.target);
    actor.session_proof = Some(crate::test_staff::proof(&db.pool, db.target).await.unwrap());
    let before = kick_state(&db).await.0;
    let result = db
        .service()
        .kick(actor, db.target, Uuid::now_v7(), "Own native sessions")
        .await;
    assert_eq!(result.expect("authorized self kick"), before + 1);
    assert_eq!(kick_state(&db).await.0, before + 1);
    db.close().await;
}

#[test]
fn targeted_search_validates_field_and_match() {
    let id = Uuid::now_v7().to_string();
    assert!(matches!(
        SearchQuery::parse(&id, SearchField::AccountId, MatchMode::Exact),
        Ok(SearchQuery::AccountId(_))
    ));
    assert!(matches!(
        SearchQuery::parse(&id.replace('-', ""), SearchField::Auto, MatchMode::Exact),
        Ok(SearchQuery::AccountId(_))
    ));
    for value in [&id[..12], &id.replace('-', ""), &Uuid::nil().to_string()] {
        assert!(matches!(
            SearchQuery::parse(value, SearchField::AccountId, MatchMode::Exact),
            Err(Error::BadInput)
        ));
    }
    for (value, field) in [
        ("abc-def", SearchField::AccountId),
        (" A B ", SearchField::Email),
        ("ab", SearchField::Character),
        ("alice", SearchField::Auto),
    ] {
        assert!(matches!(
            SearchQuery::parse(value, field, MatchMode::Prefix),
            Err(Error::BadInput)
        ));
    }
}

#[tokio::test]
async fn postgres_targeted_search_and_account_field_edits() {
    use oteryn_identity::staff_account::Field;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let other = Uuid::now_v7();
    for (id, email) in [
        (db.target, "player_name@example.invalid"),
        (other, "playerxname@example.invalid"),
        (db.approver, "staff@example.invalid"),
    ] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active','en',now())")
            .bind(id).bind(email).execute(&db.pool).await.unwrap();
    }
    let players = Players::new(
        db.pool.clone(),
        Flags {
            players: true,
            ..Flags::default()
        },
        Staff,
        IdentityAccounts {
            accounts: oteryn_identity::accounts::Accounts {
                pool: db.pool.clone(),
            },
            projection: None,
        },
    );
    let support = context(db.support);
    let admin = context(db.approver);
    assert!(matches!(
        players
            .search(
                context(other),
                "player",
                SearchField::Email,
                MatchMode::Prefix
            )
            .await,
        Err(Error::Authorization(crate::rbac::Error::Denied))
    ));
    let rows = players
        .search(support, "PLAYER_", SearchField::Email, MatchMode::Prefix)
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.id).collect::<Vec<_>>(),
        [db.target]
    );
    assert!(matches!(
        players
            .search(support, "Player", SearchField::Character, MatchMode::Exact)
            .await,
        Err(Error::NotFound)
    ));
    sqlx::query("INSERT INTO accounts(email,password_hash,locale) SELECT 'bulk-'||n||'@example.invalid','fixture','en' FROM generate_series(1,51) AS n")
        .execute(&db.pool).await.unwrap();
    assert!(matches!(
        players
            .search(support, "bulk-", SearchField::Email, MatchMode::Prefix)
            .await,
        Err(Error::TooManyResults)
    ));
    assert!(matches!(
        players
            .edit(
                support,
                db.target,
                Field::DisplayName,
                "Alina",
                "ticket review",
                true,
            )
            .await,
        Err(Error::Authorization(crate::rbac::Error::Denied))
    ));
    sqlx::query("INSERT INTO role_permissions(role_id,permission) SELECT id,$1 FROM roles WHERE key='support'")
        .bind(Permission::EditPlayerDisplayName.as_str()).execute(&db.pool).await.unwrap();
    assert!(
        players
            .edit(
                support,
                db.target,
                Field::DisplayName,
                " Alina Żółć ",
                "ticket review",
                true,
            )
            .await
            .unwrap()
    );
    assert!(
        !players
            .edit(
                support,
                db.target,
                Field::DisplayName,
                "Alina Żółć",
                "ticket review",
                true,
            )
            .await
            .unwrap()
    );
    assert!(matches!(
        players
            .edit(
                support,
                db.target,
                Field::Locale,
                "pl",
                "ticket review",
                true
            )
            .await,
        Err(Error::Authorization(crate::rbac::Error::Denied))
    ));
    assert!(matches!(
        players
            .edit(
                admin,
                db.approver,
                Field::DisplayName,
                "Alina",
                "ticket review",
                true,
            )
            .await,
        Err(Error::Denied)
    ));
    for (field, value, reason) in [
        (Field::Email, "plain text", "ticket review"),
        (
            Field::Email,
            "Player <player@example.invalid>",
            "ticket review",
        ),
        (Field::Locale, "de", "ticket review"),
        (Field::PublicStatusVisible, "1", "ticket review"),
        (Field::DisplayName, "Alina\nNowak", "ticket review"),
        (Field::DisplayName, "Alina", " "),
    ] {
        assert!(matches!(
            players
                .edit(admin, db.target, field, value, reason, true)
                .await,
            Err(Error::BadInput)
        ));
    }
    assert!(matches!(
        players
            .edit(
                admin,
                db.target,
                Field::Email,
                "playerxname@example.invalid",
                "ticket review",
                true,
            )
            .await,
        Err(Error::Conflict)
    ));
    assert!(
        players
            .edit(
                admin,
                db.target,
                Field::PublicStatusVisible,
                "true",
                "ticket review",
                true,
            )
            .await
            .unwrap()
    );
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, db.target)
        .await
        .unwrap();
    assert!(
        oteryn_db::test_support::contend_authority_writer(
            &db.pool,
            &session,
            players.edit(
                admin,
                db.target,
                Field::Email,
                " corrected@EXAMPLE.invalid ",
                "ticket review",
                true,
            ),
        )
        .await
        .unwrap()
        .unwrap()
    );
    let state: (String, String, String, bool, i64, i64) = sqlx::query_as(
        "SELECT email,display_name,status,email_verified_at IS NOT NULL,privacy_revision,native_security_generation FROM accounts WHERE id=$1",
    ).bind(db.target).fetch_one(&db.pool).await.unwrap();
    assert_eq!(
        state,
        (
            "corrected@example.invalid".into(),
            "Alina Żółć".into(),
            "pending_verification".into(),
            false,
            1,
            2
        )
    );

    let audit: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT actor,after->>'field',after->>'reason' FROM audit_log WHERE action='players.account.edited' AND target=$1 ORDER BY created_at",
    ).bind(db.target.to_string()).fetch_all(&db.pool).await.unwrap();
    assert_eq!(
        audit,
        [
            (db.support, "display-name".into(), "ticket review".into()),
            (
                db.approver,
                "public-status-visible".into(),
                "ticket review".into()
            ),
            (db.approver, "email".into(), "ticket review".into()),
        ]
    );
    assert!(
        players
            .edit(admin, db.target, Field::Locale, "pl", "ticket review", true)
            .await
            .unwrap()
    );
    let verification: Vec<(String, bool)> = sqlx::query_as(
        "SELECT o.payload->>'locale', t.used_at IS NULL FROM outbox o
         JOIN account_email_tokens t ON t.token_hash=sha256(convert_to(o.payload->>'token','UTF8'))
         WHERE o.kind='email.verify' AND t.account_id=$1 ORDER BY t.created_at",
    )
    .bind(db.target)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(verification, [("en".into(), false), ("pl".into(), true)]);
    let privacy_revisions: Vec<i64> = sqlx::query_scalar(
        "SELECT revision FROM account_privacy_events WHERE account_id=$1 ORDER BY revision",
    )
    .bind(db.target)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(privacy_revisions, [1, 2]);

    for _ in 0..3 {
        assert!(
            !players
                .edit(admin, db.target, Field::Locale, "pl", "ticket review", true)
                .await
                .unwrap()
        );
    }
    assert!(matches!(
        players
            .edit(admin, db.target, Field::Locale, "en", "ticket review", true)
            .await,
        Err(Error::RateLimited)
    ));
    for _ in 0..28 {
        assert!(
            players
                .search(
                    support,
                    "absent@example.invalid",
                    SearchField::Email,
                    MatchMode::Exact
                )
                .await
                .unwrap()
                .is_empty()
        );
    }
    assert!(matches!(
        players
            .search(
                support,
                "absent@example.invalid",
                SearchField::Email,
                MatchMode::Exact
            )
            .await,
        Err(Error::RateLimited)
    ));
    // Each rolling denial reaches the staff rate-limit inventory.
    let denials: Vec<(String, i64, Option<i64>, bool)> = sqlx::query_as(
        "SELECT limiter_name, count, limit_threshold, denied FROM web_rate_limits
         WHERE limiter_name LIKE 'staff.players.%' ORDER BY limiter_name",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        denials,
        [
            ("staff.players.contact".into(), 7, Some(6), true),
            ("staff.players.search".into(), 31, Some(30), true),
        ]
    );
    db.close().await;
}

#[tokio::test]
async fn backlog_pg_attestation_rechecks_ticket_after_waiting_for_account() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PostgreSQL required");
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'ticket-owner@local.test','unused','active','en',now())")
        .bind(db.target).execute(&db.pool).await.unwrap();
    let ticket: Uuid = sqlx::query_scalar("INSERT INTO tickets(account_id,request_key,category,subject) VALUES($1,uuidv7(),'account','Account recovery') RETURNING id")
        .bind(db.target).fetch_one(&db.pool).await.unwrap();
    let service = db.service();
    let actor = context(db.support);
    assert!(matches!(
        service.attest_reset_evidence(actor, Uuid::nil()).await,
        Err(Error::BadInput)
    ));
    assert!(matches!(
        service
            .attest_reset_evidence_for(actor, ticket, db.approver)
            .await,
        Err(Error::Denied)
    ));
    assert!(
        service
            .attest_reset_evidence_for(actor, ticket, db.target)
            .await
            .is_ok()
    );
    let mut lock = db.pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(db.target)
        .execute(&mut *lock)
        .await
        .unwrap();
    let target = db.target;
    let pending = tokio::spawn(async move {
        service
            .attest_reset_evidence_for(actor, ticket, target)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
        )
        .bind(blocker)
        .fetch_one(&db.pool)
        .await
        .unwrap()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    sqlx::query("DELETE FROM tickets WHERE id=$1")
        .bind(ticket)
        .execute(&mut *lock)
        .await
        .unwrap();
    lock.commit().await.unwrap();
    let result = pending.await.unwrap();
    let evidence: i64 =
        sqlx::query_scalar("SELECT count(*) FROM support_mfa_reset_evidence WHERE ticket_id=$1")
            .bind(ticket)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    db.close().await;
    assert!(matches!(result, Err(Error::NotFound)));
    assert_eq!(evidence, 1);
}

#[tokio::test]
async fn backlog_pg_mfa_approval_rolls_back_when_evidence_expires_during_audit() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PostgreSQL required");
    let service = db.service();
    sqlx::query("INSERT INTO support_mfa_reset_evidence(id,ticket_id,account_id,verified_by) VALUES($1,uuidv7(),$2,$3)")
        .bind(db.evidence).bind(db.target).bind(db.support).execute(&db.pool).await.unwrap();
    let request = service
        .request_reset(context(db.support), db.target, db.evidence, "Verified")
        .await
        .unwrap();
    sqlx::query("CREATE FUNCTION wait_for_reset_evidence_deadline() RETURNS trigger LANGUAGE plpgsql AS $fn$ BEGIN IF NEW.action='players.mfa_reset.completed' THEN PERFORM pg_sleep_until(e.expires_at) FROM support_mfa_reset_evidence e JOIN player_mfa_reset_requests r ON r.evidence=e.id WHERE r.id=(NEW.after->>'request')::uuid; END IF; RETURN NEW; END $fn$")
        .execute(&db.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER wait_for_reset_evidence_deadline BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION wait_for_reset_evidence_deadline()")
        .execute(&db.pool).await.unwrap();
    sqlx::query("UPDATE support_mfa_reset_evidence SET expires_at=clock_timestamp()+interval '1 second' WHERE id=$1")
        .bind(db.evidence).execute(&db.pool).await.unwrap();
    let result = service
        .approve_reset(context(db.approver), db.target, request)
        .await;
    let (approved, reset): (Option<Uuid>, bool) = sqlx::query_as("SELECT r.approved_by,s.reset FROM player_mfa_reset_requests r JOIN test_security s ON s.account_id=r.account_id WHERE r.id=$1")
        .bind(request).fetch_one(&db.pool).await.unwrap();
    assert!(matches!(result, Err(Error::Denied)));
    assert_eq!((approved, reset), (None, false));
    sqlx::query("DROP TRIGGER wait_for_reset_evidence_deadline ON audit_log")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE support_mfa_reset_evidence SET expires_at=clock_timestamp()+interval '1 hour' WHERE id=$1")
        .bind(db.evidence).execute(&db.pool).await.unwrap();
    service
        .approve_reset(context(db.approver), db.target, request)
        .await
        .unwrap();
    db.close().await;
}

#[tokio::test]
async fn postgres_staff_releases_retained_stripe_hold_with_checkout_disabled() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PORTAL_TEST_DATABASE_URL required");
    for id in [db.target, db.support, db.approver] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'synthetic-hash','active','en',now())")
            .bind(id).bind(format!("{id}@example.invalid")).execute(&db.pool).await.unwrap();
    }
    let order = coin_hold_fixture(&db).await;
    sqlx::query("UPDATE coin_purchase_orders SET environment='stripe:production' WHERE id=$1")
        .bind(order)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE coin_purchase_reversals SET provider='stripe' WHERE order_id=$1")
        .bind(order)
        .execute(&db.pool)
        .await
        .unwrap();
    let hold = hold_identity(&db).await;
    let app = http::configured_router_from(
        db.pool.clone(),
        false,
        &|key| match key {
            "OTERYN_ADMIN_PLAYERS" | "OTERYN_ADMIN_PANEL" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_ENV" => Some("production".into()),
            "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
            _ => None,
        },
        |_| None,
    )
    .unwrap();
    let approver = staff_security_cookie(&db.pool, db.approver, 'c').await;
    let support = staff_security_cookie(&db.pool, db.support, 'b').await;
    let path = format!("/admin/players/{}", db.target);
    let page = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("host", "staff.test")
                .header("cookie", &approver)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let html =
        String::from_utf8(to_bytes(page.into_body(), 100000).await.unwrap().to_vec()).unwrap();
    let action = format!("action=release-coin-hold&hold={hold}&reason=Reviewed");
    for (cookie, csrf, expected) in [
        (&support, "a".repeat(64), StatusCode::FORBIDDEN),
        (&approver, "wrong".into(), StatusCode::FORBIDDEN),
    ] {
        assert_eq!(
            staff_security_post(&app, &path, "staff.test", cookie, &csrf, &action).await,
            expected
        );
    }
    assert!(html.contains("value=\"release-coin-hold\""));
    assert!(html.contains(&hold.to_string()));
    assert_eq!(
        staff_security_post(
            &app,
            &path,
            "staff.test",
            &approver,
            &"a".repeat(64),
            &action
        )
        .await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(coin_hold_state(&db).await, (0, 1, 1));
    let debt: i64 = sqlx::query_scalar("SELECT owed FROM coin_outstanding_debts WHERE order_id=$1")
        .bind(order)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(debt, 500);
    db.close().await;
}

#[tokio::test]
async fn postgres_configured_kick_requires_qualified_export() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PostgreSQL required");
    let staff = kick_fixture(&db).await;
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'kick-actor@example.invalid','synthetic-hash','active','en',now())")
        .bind(staff).execute(&db.pool).await.unwrap();
    let cookie = staff_security_cookie(&db.pool, staff, 'd').await;
    let path = format!("/admin/players/{}", db.target);
    let app = |reader: Option<&str>, overlap, listener| {
        http::configured_router_from(
            db.pool.clone(),
            listener,
            &|key| match key {
                "OTERYN_ADMIN_PLAYERS"
                | "OTERYN_ADMIN_PANEL"
                | "OTERYN_ACCOUNT_MFA"
                | "PORTAL_SECURITY_REVOCATION_EXPORT_ENABLED" => Some("true".into()),
                "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
                "OTERYN_MFA_KEY" => Some("07".repeat(32)),
                "PORTAL_SECURITY_REVOCATION_EXPORT_IDENTITY" => reader.map(str::to_owned),
                "OTERYN_GATEWAY_SAN" if overlap => reader.map(str::to_owned),
                _ => None,
            },
            |_| None,
        )
        .unwrap()
    };
    let get = |app: axum::Router| {
        app.oneshot(
            Request::get(&path)
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let router = app(Some("revocations.test"), false, true);
    let response = get(router.clone()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let (kick_form, _) = body.split_once("value=\"kick\"").unwrap();
    let request = kick_form
        .rsplit_once("name=\"request\" value=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0;
    let csrf = kick_form
        .rsplit_once("name=\"_csrf\" value=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0;
    let form = format!("_csrf={csrf}&action=kick&request={request}&reason=Abusive+session");
    for (san, overlap, listener) in [
        (None, false, true),
        (Some("invalid SAN"), false, true),
        (Some("revocations.test"), true, true),
        (Some("revocations.test"), false, false),
    ] {
        let disabled = app(san, overlap, listener);
        let response = get(disabled.clone()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            to_bytes(response.into_body(), 100000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!html.contains("value=\"kick\""));
        assert_eq!(
            kick_post(disabled, &path, &cookie, form.clone()).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(kick_state(&db).await.0, 1);
    assert_eq!(
        kick_post(router, &path, &cookie, form).await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        kick_state(&db).await,
        (2, "active".into(), "synthetic-hash".into(), 1)
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_account_detail_fields_for_every_built_in_role() {
    use crate::rbac::BuiltInRole;
    use oteryn_identity::staff_account::Field;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PostgreSQL required");
    let email = "visibility-target@example.invalid";
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
         VALUES($1,$2,'private-credential-marker','active','en',now())",
    )
    .bind(db.target)
    .bind(email)
    .execute(&db.pool)
    .await
    .unwrap();

    for &role in BuiltInRole::ALL {
        let actor = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'fixture','active','en',now())",
        )
        .bind(actor)
        .bind(format!("{actor}@example.invalid"))
        .execute(&db.pool)
        .await
        .unwrap();
        let assignment = sqlx::query(
            "INSERT INTO account_roles(account_id,role_id)
             SELECT $1,id FROM roles WHERE key=$2 AND built_in",
        )
        .bind(actor)
        .bind(role.key())
        .execute(&db.pool)
        .await
        .unwrap();
        assert_eq!(assignment.rows_affected(), 1, "{}", role.key());

        let app = http::router(
            db.pool.clone(),
            Flags {
                players: true,
                characters: true,
                coin_holds: true,
                game_revocation_export: true,
            },
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            KickBrowser {
                account: actor,
                mfa: true,
            },
            Staff,
            Backend { id: db.target },
        );
        let response = app
            .oneshot(
                Request::get(format!("/admin/players/{}", db.target))
                    .header("host", "staff.test")
                    .header("accept-language", "en")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let permissions = role.permissions();
        let support = permissions.contains(&Permission::ManageSupportTickets);
        let kick = permissions.contains(&Permission::KickAccountSessions);
        assert_eq!(
            response.status(),
            if support || kick {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            },
            "{}",
            role.key()
        );
        let bytes = to_bytes(response.into_body(), 100000).await.unwrap();
        let html = std::str::from_utf8(&bytes).unwrap();
        for marker in [
            format!("<h2>{}</h2>", db.target),
            "<dd>pl</dd>".into(),
            "2030-01-01".into(),
            "id=\"note\"".into(),
        ] {
            assert_eq!(html.contains(&marker), support, "{} {marker}", role.key());
        }
        assert_eq!(html.contains("value=\"kick\""), kick, "{}", role.key());
        assert_eq!(
            html.contains("id=\"request\""),
            support && permissions.contains(&Permission::ManageRoles),
            "{}",
            role.key()
        );
        assert_eq!(
            html.contains("Outstanding coin debt"),
            support && permissions.contains(&Permission::ReleaseCoinPurchaseHold),
            "{}",
            role.key()
        );
        for field in Field::ALL {
            let expected = support && permissions.contains(&edit::permission(field));
            assert_eq!(
                html.contains(&format!("id=\"edit-{}\"", field.key())),
                expected,
                "{} {}",
                role.key(),
                field.key()
            );
        }
        assert_eq!(
            html.contains(email),
            support && permissions.contains(&Permission::EditPlayerEmail),
            "{}",
            role.key()
        );
        assert!(
            !html.contains("private-credential-marker"),
            "{}",
            role.key()
        );
        assert!(!html.contains(">Example ·"), "{}", role.key());
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_staff_email_edit_waits_for_verification_delivery() {
    staff_contact_edit_waits_for_delivery(false).await;
}

#[tokio::test]
async fn postgres_pending_locale_edit_waits_for_verification_delivery() {
    staff_contact_edit_waits_for_delivery(true).await;
}

async fn staff_contact_edit_waits_for_delivery(pending: bool) {
    use axum::Extension;
    use oteryn_web::register::OnboardingAvailability;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("PostgreSQL required");
    for (id, email, verified) in [
        (db.target, "existing@example.invalid", !pending),
        (db.approver, "staff@example.invalid", true),
    ] {
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'fixture',CASE WHEN $3 THEN 'active' ELSE 'pending_verification' END,
                    'en',CASE WHEN $3 THEN now() END)",
        )
        .bind(id)
        .bind(email)
        .bind(verified)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let before = if pending {
        let mut tx = db.pool.begin().await.unwrap();
        oteryn_identity::verify::issue(&mut tx, db.target, "en")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        1
    } else {
        crate::test_staff::proof(&db.pool, db.target).await.unwrap();
        0
    };
    let app = |verification_delivery, account| {
        http::router(
            db.pool.clone(),
            Flags {
                players: true,
                ..Default::default()
            },
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            KickBrowser { account, mfa: true },
            Staff,
            IdentityAccounts {
                accounts: oteryn_identity::accounts::Accounts {
                    pool: db.pool.clone(),
                },
                projection: None,
            },
        )
        .layer(Extension(OnboardingAvailability {
            login: true,
            verification_delivery,
        }))
    };
    let path = format!("/admin/players/{}", db.target);
    let field = if pending { "locale" } else { "email" };
    let (lang, value) = if pending {
        ("pl", "pl")
    } else {
        ("en", "new%40example.invalid")
    };
    let enabled = app(true, db.approver);
    let disabled = app(false, db.approver);
    let (cookie, csrf, _) = kick_session(enabled.clone(), &path).await;
    for (app, delivery) in [(disabled.clone(), false), (enabled.clone(), true)] {
        let response = app
            .oneshot(
                Request::get(&path)
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = String::from_utf8(
            to_bytes(response.into_body(), 100000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("existing@example.invalid"));
        assert_eq!(body.contains("id=\"edit-email\""), delivery);
        assert_eq!(body.contains("id=\"edit-locale\""), delivery || !pending);
    }
    let post = |csrf, value| {
        Request::post(&path)
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("accept-language", lang)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "action=edit-{field}&value={value}&reason=Ticket+review&_csrf={csrf}"
            )))
            .unwrap()
    };
    let state = || {
        sqlx::query_scalar::<_, serde_json::Value>(
        "SELECT jsonb_build_object(
           'account',to_jsonb(a),
           'tokens',(SELECT jsonb_agg(to_jsonb(t) ORDER BY t.created_at) FROM account_email_tokens t WHERE t.account_id=$1),
           'sessions',(SELECT count(*) FROM web_sessions WHERE account_id=$1),
           'mail',(SELECT count(*) FROM outbox WHERE kind='email.verify'),
           'audit',(SELECT count(*) FROM audit_log WHERE action='players.account.edited' AND target=$1::uuid::text))
         FROM accounts a WHERE id=$1",
    ).bind(db.target).fetch_one(&db.pool)
    };
    let original = state().await.unwrap();
    for (app, csrf, value, expected) in [
        (disabled.clone(), "bad", value, StatusCode::FORBIDDEN),
        (disabled.clone(), &csrf, "invalid", StatusCode::BAD_REQUEST),
        (app(false, db.support), &csrf, value, StatusCode::FORBIDDEN),
        (disabled, &csrf, value, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let response = app.oneshot(post(csrf, value)).await.unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::SERVICE_UNAVAILABLE {
            let html = String::from_utf8(
                to_bytes(response.into_body(), 100000)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            let message = if pending {
                "Wysyłka wiadomości weryfikacyjnych jest chwilowo niedostępna."
            } else {
                "Verification email is temporarily unavailable."
            };
            assert!(html.contains(message));
        }
        assert_eq!(state().await.unwrap(), original);
    }
    sqlx::query("ALTER TABLE outbox ADD CONSTRAINT verification_fixture CHECK (kind <> 'email.verify') NOT VALID")
        .execute(&db.pool).await.unwrap();
    let response = enabled.clone().oneshot(post(&csrf, value)).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        state().await.unwrap(),
        original,
        "outbox failure must roll back the edit"
    );
    sqlx::query("ALTER TABLE outbox DROP CONSTRAINT verification_fixture")
        .execute(&db.pool)
        .await
        .unwrap();

    for expected in ["?edited=true", "?edited=false"] {
        let response = enabled.clone().oneshot(post(&csrf, value)).await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], format!("{path}{expected}"));
    }
    let result = state().await.unwrap();
    assert_eq!(result["mail"], before + 1);
    assert_eq!(result["audit"], 1);
    assert_eq!(result["account"]["status"], "pending_verification");
    assert_eq!(result["sessions"], 0);
    let mail: Vec<(String, bool)> = sqlx::query_as(
        "SELECT o.payload->>'locale',t.used_at IS NULL FROM outbox o
         JOIN account_email_tokens t ON t.token_hash=sha256(convert_to(o.payload->>'token','UTF8'))
         WHERE o.kind='email.verify' AND t.account_id=$1 ORDER BY t.created_at",
    )
    .bind(db.target)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    if pending {
        assert_eq!(result["account"]["locale"], "pl");
        assert_eq!(mail, [("en".into(), false), ("pl".into(), true)]);

        // An account verification can commit while a locale edit waits for the
        // account lock. Decide with the state read after acquiring that lock.
        let mut verification = db.pool.begin().await.unwrap();
        let writer: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *verification)
            .await
            .unwrap();
        sqlx::query("UPDATE accounts SET status='active',email_verified_at=now() WHERE id=$1")
            .bind(db.target)
            .execute(&mut *verification)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE account_email_tokens SET used_at=now() WHERE account_id=$1 AND used_at IS NULL",
        )
        .bind(db.target)
        .execute(&mut *verification)
        .await
        .unwrap();
        let edit = tokio::spawn(app(false, db.approver).oneshot(post(&csrf, "en")));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                ).bind(writer).fetch_one(&db.pool).await.unwrap();
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }).await.expect("locale edit waits for account lock");
        verification.commit().await.unwrap();
        assert_eq!(edit.await.unwrap().unwrap().status(), StatusCode::SEE_OTHER);
        let after_verification = state().await.unwrap();
        assert_eq!(after_verification["account"]["status"], "active");
        assert_eq!(after_verification["account"]["locale"], "en");
        assert_eq!(after_verification["mail"], before + 1);
        assert_eq!(after_verification["audit"], 2);
    } else {
        assert_eq!(result["account"]["email"], "new@example.invalid");
        let generation = original["account"]["native_security_generation"]
            .as_i64()
            .unwrap();
        assert_eq!(
            result["account"]["native_security_generation"],
            generation + 1
        );
        assert_eq!(mail, [("en".into(), true)]);
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_http_profile_comment_clear_permission_bad_input_stale_and_repeat() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    for (id, email) in [
        (db.target, "comment-target@example.invalid"),
        (db.support, "comment-support@example.invalid"),
        (db.approver, "comment-admin@example.invalid"),
    ] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active','en',now())")
            .bind(id).bind(email).execute(&db.pool).await.unwrap();
    }
    let character = Uuid::now_v7();
    let text = "private comment marker";
    sqlx::query("INSERT INTO character_profiles(account_id,character_id,comment) VALUES($1,$2,$3)")
        .bind(db.target)
        .bind(character)
        .bind(text)
        .execute(&db.pool)
        .await
        .unwrap();
    let app = |account: Uuid| {
        http::router(
            db.pool.clone(),
            Flags {
                players: true,
                ..Flags::default()
            },
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            KickBrowser { account, mfa: true },
            Staff,
            Backend { id: db.target },
        )
    };
    let path = format!("/admin/players/{}", db.target);
    let page = |account: Uuid| {
        let app = app(account);
        let path = path.clone();
        async move {
            let response = app
                .oneshot(
                    Request::get(path)
                        .header("host", "staff.test")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            String::from_utf8(
                to_bytes(response.into_body(), 100000)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap()
        }
    };
    // Support staff lack the enforcement permission: no text, no form.
    let html = page(db.support).await;
    assert!(!html.contains("value=\"clear-comment\""));
    assert!(!html.contains(text));
    let html = page(db.approver).await;
    assert!(html.contains("value=\"clear-comment\""));
    let seen = html
        .split("name=\"seen\" value=\"")
        .nth(1)
        .and_then(|part| part.split('"').next())
        .unwrap()
        .to_owned();
    let state = || {
        let pool = db.pool.clone();
        async move {
            let comment: String =
                sqlx::query_scalar("SELECT comment FROM character_profiles WHERE character_id=$1")
                    .bind(character)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let audits: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM audit_log WHERE action='players.profile_comment.cleared'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            (comment, audits)
        }
    };
    let session = |account: Uuid| {
        let app = app(account);
        let path = path.clone();
        let pool = db.pool.clone();
        async move {
            let (cookie, csrf, _) = kick_session(app, &path).await;
            crate::test_staff::browser(&pool, account, &cookie)
                .await
                .unwrap();
            (cookie, csrf)
        }
    };
    let form = |csrf: &str, character: Uuid, seen: &str, reason: &str| {
        format!(
            "_csrf={csrf}&action=clear-comment&character={character}&seen={seen}&reason={reason}"
        )
    };
    let (cookie, csrf) = session(db.support).await;
    assert_eq!(
        kick_post(
            app(db.support),
            &path,
            &cookie,
            form(&csrf, character, &seen, "support_case")
        )
        .await,
        StatusCode::FORBIDDEN
    );
    let (cookie, csrf) = session(db.approver).await;
    for (body, status) in [
        (
            form("wrong", character, &seen, "support_case"),
            StatusCode::FORBIDDEN,
        ),
        (
            form(&csrf, character, &seen, ""),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            form(&csrf, character, "", "support_case"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            form(&csrf, Uuid::now_v7(), &seen, "support_case"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            form(&csrf, character, &"0".repeat(64), "support_case"),
            StatusCode::CONFLICT,
        ),
    ] {
        assert_eq!(
            kick_post(app(db.approver), &path, &cookie, body).await,
            status
        );
    }
    assert_eq!(state().await, (text.to_owned(), 0));
    // A repeated submit of the same form succeeds and writes nothing more.
    for _ in 0..2 {
        assert_eq!(
            kick_post(
                app(db.approver),
                &path,
                &cookie,
                form(&csrf, character, &seen, "support_case")
            )
            .await,
            StatusCode::SEE_OTHER
        );
        assert_eq!(state().await, (String::new(), 1));
    }
    let recorded: String = sqlx::query_scalar(
        "SELECT before::text || after::text FROM audit_log
         WHERE action='players.profile_comment.cleared'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(!recorded.contains(text));
    db.close().await;
}
