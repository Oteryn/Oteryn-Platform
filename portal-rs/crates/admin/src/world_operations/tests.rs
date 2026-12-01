#![allow(clippy::unwrap_used)]

use super::model::{Action, DraftForm, MessageLocale, check_review};
use super::*;
use crate::test_clock;
use uuid::Uuid;

fn input(action: Action) -> DraftForm {
    DraftForm {
        _csrf: "browser".into(),
        id: Uuid::now_v7(),
        world: Uuid::now_v7(),
        action,
        starts: "2026-12-01T12:00".into(),
        ends: "2026-12-01T13:00".into(),
        ticket: "OPS-41".into(),
        target: None,
        event: None,
        locale: None,
        message: None,
    }
}

#[test]
fn valid_windows_and_operation_specific_fields() {
    let mut form = input(Action::Restart);
    assert!(matches!(form.validate(), Err(Error::Invalid)));
    form.target = Some(Uuid::now_v7());
    let (start, end) = form.validate().unwrap();
    assert_eq!(end - start, 3600);
    form.starts = "2026-02-29T09:00".into();
    assert!(matches!(form.validate(), Err(Error::Invalid)));

    let mut form = input(Action::EventStop);
    assert!(matches!(form.validate(), Err(Error::Invalid)));
    form.event = Some(Uuid::now_v7());
    assert!(form.validate().is_ok());

    let mut form = input(Action::Broadcast);
    form.locale = Some(MessageLocale::Pl);
    form.message = Some("Przerwa techniczna".into());
    assert!(form.validate().is_ok());
    form.message = Some("x".repeat(501));
    assert!(matches!(form.validate(), Err(Error::Invalid)));
    form.message = Some("x\ny".into());
    assert!(matches!(form.validate(), Err(Error::Invalid)));
}

#[test]
fn window_review_requires_a_distinct_actor_and_current_window() {
    let requester = Uuid::now_v7();
    let reviewer = Uuid::now_v7();
    assert!(check_review(requester, reviewer, 100, 99, false).is_ok());
    assert!(matches!(
        check_review(requester, requester, 100, 99, false),
        Err(Error::Denied)
    ));
    assert!(matches!(
        check_review(requester, reviewer, 100, 100, false),
        Err(Error::Conflict)
    ));
    assert!(matches!(
        check_review(requester, reviewer, 100, 99, true),
        Err(Error::Conflict)
    ));
}

#[tokio::test]
async fn only_current_scoped_staff_can_record_a_window_decision()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        rbac::{Authorizer, CheckContext},
        web::{self, PanelConfig, PortalIdentity},
    };
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};
    use tower::ServiceExt;
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await? else {
        return Ok(());
    };
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("world_ops_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = format!("SET search_path TO {schema}, pg_catalog");
    let pool = PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query(AssertSqlSafe(search_path))
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let instant: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    // Keep the test clock ahead of the fixture timestamps assigned by table defaults.
    test_clock::install(&pool, instant + time::Duration::minutes(1)).await?;

    async fn staff(pool: &PgPool, email: &str) -> Result<CheckContext, sqlx::Error> {
        let account = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
             VALUES($1,'fixture','en','active',now()) RETURNING id",
        )
        .bind(email)
        .fetch_one(pool)
        .await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
            .bind(account)
            .execute(pool)
            .await?;
        Ok(CheckContext {
            account,
            require_staff_mfa: true,
            mfa_verified: true,
            session_proof: Some(crate::test_staff::proof(pool, account).await?),
        })
    }

    let outcome: Result<(), Box<dyn std::error::Error>> = async {
        let proposer = staff(&pool, "proposer@example.invalid").await?;
        let reviewer = staff(&pool, "reviewer@example.invalid").await?;
        let scoped_reader = staff(&pool, "reader@example.invalid").await?;
        let auth = Authorizer::new(pool.clone(), PortalIdentity::configured_from(pool.clone(), &|_| None));
        let world: Uuid = sqlx::query_scalar(
            "INSERT INTO world_status(id,name) VALUES (uuidv7(),'Test world') RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let grant = "INSERT INTO world_operation_planning_grants(account_id,world_id,action,can_review)
             VALUES ($1,$4,'restart',true),($2,$4,'restart',true),($3,$4,'restart',false)";
        sqlx::query(grant)
            .bind(proposer.account)
            .bind(reviewer.account)
            .bind(scoped_reader.account)
            .bind(world)
            .execute(&pool)
            .await?;

        let (starts, ends): (String, String) = sqlx::query_as(
            "SELECT to_char(timezone('UTC',now())+interval '10 minutes','YYYY-MM-DD\"T\"HH24:MI'),
                    to_char(timezone('UTC',now())+interval '20 minutes','YYYY-MM-DD\"T\"HH24:MI')",
        )
        .fetch_one(&pool)
        .await?;
        let mut draft = input(Action::Restart);
        draft.target = Some(Uuid::now_v7());
        draft.starts = starts.clone();
        draft.ends = ends.clone();
        assert!(matches!(
            store::create(&pool, &auth, proposer, draft).await,
            Err(Error::Denied)
        ));

        let identity = PortalIdentity::configured_from(pool.clone(), &|key| {
            (key == "OTERYN_MFA_KEY").then(|| "12".repeat(32))
        });
        let app = |enabled| web::router(pool.clone(), PanelConfig {
            admin_panel: enabled, host: "staff.test".into(),
        }, identity.clone(), identity.clone());
        let form_session = async |actor| {
            let (proof, cookie) = crate::test_staff::proof_with_cookie(&pool, actor).await?;
            let csrf: String = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(proof.session_hash.as_slice()).fetch_one(&pool).await?;
            Ok::<_, sqlx::Error>((cookie, csrf))
        };
        let (cookie, csrf) = form_session(proposer.account).await?;
        let (other_cookie, other_csrf) = form_session(scoped_reader.account).await?;
        let id = Uuid::now_v7();
        let target = Uuid::now_v7();
        let endpoint = "/admin/world-operations";
        let post = |cookie: &str, csrf: &str, lang: &str, ticket: &str| {
            Request::post(endpoint)
                .header(header::HOST, "staff.test")
                .header(header::ORIGIN, "https://staff.test")
                .header(header::COOKIE, cookie)
                .header(header::ACCEPT_LANGUAGE, lang)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&id={id}&world={world}&action=restart&starts={starts}&ends={ends}&target={target}&ticket={ticket}"
                )))
        };
        assert_eq!(app(false).oneshot(post(&cookie, &csrf, "en", "Ticket")?).await?.status(),
            StatusCode::NOT_FOUND);
        assert_eq!(app(true).oneshot(post(&cookie, "bad", "en", "Ticket")?).await?.status(),
            StatusCode::FORBIDDEN);
        let invalid = app(true).oneshot(post(&cookie, &csrf, "pl", "")?).await?;
        let status = invalid.status();
        let body = to_bytes(invalid.into_body(), 8192).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{}", std::str::from_utf8(&body)?);
        let (first, retry) = tokio::join!(
            app(true).oneshot(post(&cookie, &csrf, "en", "Ticket")?),
            app(true).oneshot(post(&cookie, &csrf, "pl", "Ticket")?),
        );
        let detail = format!("{endpoint}/{id}");
        for response in [first?, retry?] {
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(response.headers()[header::LOCATION], detail);
        }
        assert_eq!(app(true).oneshot(post(&cookie, &csrf, "en", "Competing")?).await?.status(),
            StatusCode::CONFLICT);
        assert_eq!(app(true).oneshot(post(&other_cookie, &other_csrf, "pl", "Ticket")?).await?.status(),
            StatusCode::CONFLICT);
        for lang in ["pl", "en"] {
            for path in [endpoint, &detail] {
                let response = app(true).oneshot(Request::get(path)
                    .header(header::HOST, "staff.test").header(header::COOKIE, &cookie)
                    .header(header::ACCEPT_LANGUAGE, lang).body(Body::empty())?).await?;
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = to_bytes(response.into_body(), 65536).await?;
                let html = std::str::from_utf8(&bytes)?;
                assert!(html.contains(if path == endpoint { &detail } else { "Ticket" }));
            }
        }
        assert!(matches!(store::review(&pool, &auth, proposer, id, true).await, Err(Error::Denied)));
        assert!(matches!(store::review(&pool, &auth, scoped_reader, id, true).await, Err(Error::Denied)));

        sqlx::query("DELETE FROM world_operation_planning_grants WHERE account_id=$1")
            .bind(proposer.account)
            .execute(&pool)
            .await?;
        assert!(matches!(store::plan(&pool, proposer.account, id).await, Err(Error::NotFound)));
        assert!(matches!(store::review(&pool, &auth, reviewer, id, true).await, Err(Error::Denied)));
        sqlx::query("INSERT INTO world_operation_planning_grants(account_id,world_id,action) VALUES ($1,$2,'restart')")
            .bind(proposer.account)
            .bind(world)
            .execute(&pool)
            .await?;

        store::review(&pool, &auth, reviewer, id, true).await?;
        assert_eq!(app(true).oneshot(post(&cookie, &csrf, "en", "Ticket")?).await?.status(),
            StatusCode::SEE_OTHER);
        assert!(matches!(store::review(&pool, &auth, reviewer, id, false).await, Err(Error::Conflict)));
        let plan = store::plan(&pool, proposer.account, id).await?;
        assert_eq!(plan.reviewer, Some(reviewer.account));
        assert_eq!(plan.status(plan.starts), "ops-approved");
        assert_eq!(plan.status(plan.ends), "ops-expired");
        let actors: Vec<Uuid> = sqlx::query_scalar(
            "SELECT actor FROM audit_log WHERE target=$1 AND action IN
             ('admin.world_operations.proposed','admin.world_operations.reviewed') ORDER BY action",
        )
        .bind(id.to_string())
        .fetch_all(&pool)
        .await?;
        assert_eq!(actors, [proposer.account, reviewer.account]);
        test_clock::set(&pool, instant + time::Duration::minutes(25)).await?;
        assert_eq!(app(true).oneshot(post(&cookie, &csrf, "pl", "Ticket")?).await?.status(),
            StatusCode::SEE_OTHER);
        let mut late = post(&cookie, &csrf, "en", "Ticket")?;
        let payload = to_bytes(std::mem::take(late.body_mut()), 8192).await?;
        *late.body_mut() = Body::from(std::str::from_utf8(&payload)?.replace(&id.to_string(), &Uuid::now_v7().to_string()));
        assert_eq!(app(true).oneshot(late).await?.status(), StatusCode::CONFLICT);
        Ok(())
    }
    .await;
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    outcome
}
