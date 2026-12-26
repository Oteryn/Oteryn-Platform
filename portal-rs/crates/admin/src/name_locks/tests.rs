use super::{
    Error, FLAG, IDENTITY, LIFT_REASONS, LOCK_REASONS, configured_router_from, issue, lift, list,
};
use crate::{
    rbac::{Authorizer, CheckContext, GamePermissionFlags},
    web::PortalIdentity,
};
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use oteryn_characters::services::namelock::REASONS;
use oteryn_web::ratelimit::RateLimiter;
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::net::SocketAddr;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const PAGE: &str = "/en/admin/console/name-locks";
const LOCK: (&str, Option<i32>, &str) = ("OFFENSIVE_NAME", Some(7), "case 41");
const LIFT: (&str, &str) = ("APPEAL_ACCEPTED", "case 42");

#[test]
fn every_choice_has_a_number_and_a_text() {
    for (code, key) in LOCK_REASONS.iter().chain(LIFT_REASONS) {
        assert!(REASONS.iter().any(|(_, known)| known == code), "{code}");
        for lang in ["en", "pl"] {
            let text = crate::console::text(lang, key);
            assert!(
                !text.is_empty() && !text.contains("name-lock-"),
                "{lang} {key}"
            );
        }
    }
    for (index, (number, _)) in REASONS.iter().enumerate() {
        assert_eq!(usize::from(*number), index + 1, "numbers are never reused");
    }
    assert!(IDENTITY.starts_with("OTERYN_NAME_LOCK_STREAM_"));
}

struct Db {
    _guard: oteryn_db::test_support::GlobalLockGuard,
    root: PgPool,
    pool: PgPool,
    schema: String,
}

impl Db {
    async fn open() -> TestResult<Option<Self>> {
        let (Ok(url), Some(guard)) = (
            std::env::var("PORTAL_TEST_DATABASE_URL"),
            oteryn_db::test_support::global_lock_guard().await?,
        ) else {
            eprintln!("SKIPPED: PORTAL_TEST_DATABASE_URL is not set");
            return Ok(None);
        };
        let root = PgPool::connect(&url).await?;
        let schema = format!("name_locks_{}", Uuid::now_v7().simple());
        oteryn_db::test_support::create_fixture_schema(&root, &schema).await?;
        let search_path = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(search_path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            _guard: guard,
            root,
            pool,
            schema,
        }))
    }

    /// A signed-in staff account with a cookie for the page.
    async fn staff(&self, role: Option<&str>) -> TestResult<(CheckContext, String)> {
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
             VALUES ($1,now(),'fixture','active','en') RETURNING id",
        )
        .bind(format!("{}@example.test", Uuid::now_v7().simple()))
        .fetch_one(&self.pool)
        .await?;
        if let Some(role) = role {
            let granted = sqlx::query(
                "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
            )
            .bind(account)
            .bind(role)
            .execute(&self.pool)
            .await?;
            assert_eq!(granted.rows_affected(), 1, "{role}");
        }
        let (proof, cookie) = crate::test_staff::proof_with_cookie(&self.pool, account).await?;
        let context = CheckContext {
            account,
            require_staff_mfa: true,
            mfa_verified: true,
            session_proof: Some(proof),
        };
        Ok((context, cookie))
    }

    async fn step_up(&self, context: CheckContext) -> TestResult {
        let proof = context.session_proof.ok_or("session")?;
        sqlx::query(
            "UPDATE web_sessions SET data=data || jsonb_build_object('admin_control_step_up',
               jsonb_build_object('account',$2::text,
                 'step_up_at',floor(extract(epoch FROM clock_timestamp()))::bigint))
             WHERE id_hash=$1",
        )
        .bind(proof.session_hash.as_slice())
        .bind(context.account.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Staff who may ban, with a fresh step-up.
    async fn ready(&self) -> TestResult<CheckContext> {
        let (context, _) = self.staff(Some("game_master_senior")).await?;
        self.step_up(context).await?;
        Ok(context)
    }

    fn authority(&self) -> Authorizer<PortalIdentity> {
        Authorizer::new(
            self.pool.clone(),
            PortalIdentity::configured_from(self.pool.clone(), &|_| None),
        )
        .with_game_flags(GamePermissionFlags {
            enabled: true,
            deploy: false,
        })
    }

    /// A character the Platform knows, with a snapshot of its own account.
    async fn character(&self, name: &str) -> TestResult<Uuid> {
        let (account, character) = (Uuid::now_v7(), Uuid::now_v7());
        // A feed that is long out of date does not stop staff.
        sqlx::query(
            "UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',
                    source_authority='lcfa',complete_through=1,observed_at=1",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO account_character_snapshots
               (account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
             VALUES($1,'lcfa','1','1',1,$2)",
        )
        .bind(account)
        .bind(vec![0_u8; 32])
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
             VALUES($1,$2,uuidv7(),$3,'AVAILABLE')",
        )
        .bind(account)
        .bind(character)
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(character)
    }

    async fn issue(
        &self,
        context: CheckContext,
        typed: &str,
        terms: (&str, Option<i32>, &str),
    ) -> Result<Uuid, Error> {
        issue(&self.pool, &self.authority(), context, typed, terms).await
    }

    async fn lift(
        &self,
        context: CheckContext,
        target: (Uuid, i64),
        terms: (&str, &str),
    ) -> Result<(), Error> {
        lift(&self.pool, &self.authority(), context, target, terms).await
    }

    async fn written(&self) -> TestResult<(i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT (SELECT count(*) FROM character_name_lock_revisions),
                    (SELECT count(*) FROM audit_log WHERE action LIKE 'admin.name_lock.%')",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        Ok(())
    }
}

fn page_app(pool: &PgPool, flag: &'static str) -> TestResult<Router> {
    let routes = configured_router_from(pool.clone(), &move |key| {
        Some(match key {
            FLAG => flag.to_owned(),
            "OTERYN_ADMIN_PANEL" | "OTERYN_ADMIN_CONSOLE" => "true".into(),
            "OTERYN_ADMIN_HOST" => "staff.test".into(),
            "OTERYN_MFA_KEY" => "13".repeat(32),
            _ => return None,
        })
    })
    .map_err(|error| error.to_string())?;
    Ok(routes
        .layer(Extension(ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            12345,
        )))))
        .layer(Extension(RateLimiter::new(pool.clone()))))
}

async fn send(app: &Router, request: Request<Body>) -> TestResult<(StatusCode, String)> {
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await?;
    Ok((status, String::from_utf8(body.to_vec())?))
}

fn get(path: &str, cookie: &str) -> TestResult<Request<Body>> {
    Ok(Request::get(path)
        .header("host", "staff.test")
        .header("cookie", cookie)
        .body(Body::empty())?)
}

fn form(cookie: &str, csrf: &str, body: String) -> TestResult<Request<Body>> {
    Ok(Request::post(PAGE)
        .header("host", "staff.test")
        .header("cookie", cookie)
        .header("x-csrf-token", csrf)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))?)
}

#[tokio::test]
async fn one_staff_member_locks_and_lifts_a_name() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let staff = db.ready().await?;
    let character = db.character("Aldric Vale").await?;
    let stream = db.issue(staff, " aldric vale ", LOCK).await?;
    let locks = list(&db.pool, None).await?;
    let [lock] = locks.as_slice() else {
        return Err("one lock expected".into());
    };
    assert_eq!((lock.stream_id, lock.character_id), (stream, character));
    assert_eq!(
        (lock.locked_name.as_str(), lock.running),
        ("Aldric Vale", true)
    );
    assert_eq!(
        db.issue(staff, "Aldric Vale", LOCK).await,
        Err(Error::Duplicate)
    );
    assert_eq!(
        db.lift(staff, (stream, 2), LIFT).await,
        Err(Error::Conflict)
    );
    db.lift(staff, (stream, 1), LIFT).await?;
    assert_eq!(
        db.lift(staff, (stream, 1), LIFT).await,
        Err(Error::Conflict)
    );
    let locks = list(&db.pool, None).await?;
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].state, "LIFTED");
    assert!(list(&db.pool, Some(stream)).await?.is_empty());
    assert_eq!(db.written().await?, (2, 2));
    let notes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log a WHERE action LIKE 'admin.name_lock.%'
            AND to_jsonb(a)::text LIKE '%case 4%'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(notes, 0, "the note stays out of the audit log");
    // The ID works as well, and an empty length has no end.
    db.issue(
        staff,
        &character.to_string(),
        ("NAME_RULE", None, "case 43"),
    )
    .await?;
    assert_eq!(list(&db.pool, None).await?[0].expires_at_ms, None);
    db.close().await
}

#[tokio::test]
async fn bad_input_and_missing_authority_write_nothing() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let staff = db.ready().await?;
    db.character("Aldric").await?;
    db.character("Twin").await?;
    db.character("twin").await?;
    let long = "x".repeat(501);
    let missing = Uuid::now_v7().to_string();
    for (typed, terms, error) in [
        ("", LOCK, Error::Character),
        ("Nobody", LOCK, Error::Character),
        ("Twin", LOCK, Error::Character),
        (missing.as_str(), LOCK, Error::Character),
        ("Aldric", (LOCK.0, Some(0), LOCK.2), Error::Days),
        ("Aldric", (LOCK.0, Some(366), LOCK.2), Error::Days),
        ("Aldric", ("OTHER", None, LOCK.2), Error::Reason),
        ("Aldric", ("APPEAL_ACCEPTED", None, LOCK.2), Error::Reason),
        ("Aldric", (LOCK.0, None, " "), Error::Note),
        ("Aldric", (LOCK.0, None, long.as_str()), Error::Note),
    ] {
        assert_eq!(db.issue(staff, typed, terms).await, Err(error), "{typed}");
    }
    let unknown = (Uuid::now_v7(), 1);
    assert_eq!(db.lift(staff, unknown, LIFT).await, Err(Error::NotFound));
    assert_eq!(
        db.lift(staff, unknown, ("CHARACTER_RENAMED", "case 42"))
            .await,
        Err(Error::Reason)
    );
    let (no_step_up, _) = db.staff(Some("game_master_senior")).await?;
    assert_eq!(
        db.issue(no_step_up, "Aldric", LOCK).await,
        Err(Error::StepUp)
    );
    // The second factor is read from the stored session, not from the request.
    let no_mfa = db.ready().await?;
    sqlx::query("UPDATE web_sessions SET data=data-'mfa_grant' WHERE account_id=$1")
        .bind(no_mfa.account)
        .execute(&db.pool)
        .await?;
    assert_eq!(db.issue(no_mfa, "Aldric", LOCK).await, Err(Error::Denied));
    for role in [None, Some("moderator")] {
        let (outsider, _) = db.staff(role).await?;
        db.step_up(outsider).await?;
        assert_eq!(db.issue(outsider, "Aldric", LOCK).await, Err(Error::Denied));
    }
    assert_eq!(db.written().await?, (0, 0));
    db.close().await
}

#[tokio::test]
async fn a_name_from_an_older_projection_is_not_locked() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let staff = db.ready().await?;
    let character = db.character("Aldric").await?.to_string();
    for stale in [
        "UPDATE account_character_feed SET highest_epoch='2',watermark_epoch='2'",
        "UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='other'",
        "UPDATE account_character_feed SET watermark_epoch=NULL,source_authority=NULL,
                complete_through=NULL,observed_at=NULL",
    ] {
        sqlx::query(stale).execute(&db.pool).await?;
        for typed in ["Aldric", character.as_str()] {
            assert_eq!(
                db.issue(staff, typed, LOCK).await,
                Err(Error::Character),
                "{stale}"
            );
        }
    }
    assert_eq!(db.written().await?, (0, 0));
    db.close().await
}

#[tokio::test]
async fn concurrent_decisions_have_one_winner() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let (first, second) = (db.ready().await?, db.ready().await?);
    db.character("Aldric").await?;
    let (a, b) = tokio::join!(
        db.issue(first, "Aldric", LOCK),
        db.issue(second, "Aldric", LOCK)
    );
    let stream = match (a, b) {
        (Ok(stream), Err(Error::Duplicate)) | (Err(Error::Duplicate), Ok(stream)) => stream,
        other => return Err(format!("{other:?}").into()),
    };
    let (a, b) = tokio::join!(
        db.lift(first, (stream, 1), LIFT),
        db.lift(second, (stream, 1), LIFT)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    assert_eq!(a.and(b), Err(Error::Conflict));
    assert_eq!(db.written().await?, (2, 2));
    db.close().await
}

#[tokio::test]
async fn the_page_is_absent_while_the_flag_is_off() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")?;
    let app = page_app(&pool, "false")?;
    for path in [PAGE, "/pl/admin/console/name-locks"] {
        assert_eq!(send(&app, get(path, "")?).await?.0, StatusCode::NOT_FOUND);
    }
    Ok(())
}

#[tokio::test]
async fn staff_use_the_page_from_step_up_to_the_list() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let app = page_app(&db.pool, "true")?;
    db.character("Aldric").await?;
    let (staff, cookie) = db.staff(Some("game_master_senior")).await?;
    let (status, html) = send(&app, get(PAGE, &cookie)?).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("works only after the game server has read it"));
    assert!(html.contains("name-locks/step-up") && !html.contains("name=\"character\""));
    db.step_up(staff).await?;
    let (_, html) = send(&app, get(PAGE, &cookie)?).await?;
    assert!(html.contains("name=\"character\""));
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .ok_or("csrf")?
        .to_owned();
    let issue = |days: &str| {
        format!("action=issue&character=Aldric&days={days}&reason=OFFENSIVE_NAME&note=case+41")
    };
    let (status, _) = send(&app, form(&cookie, &csrf, issue("seven"))?).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send(&app, form(&cookie, "wrong", issue(""))?).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&app, form(&cookie, &csrf, issue(""))?).await?;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (status, _) = send(&app, form(&cookie, &csrf, issue(""))?).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, html) = send(&app, get("/pl/admin/console/name-locks", &cookie)?).await?;
    assert!(html.contains("<h3>Aldric</h3>") && html.contains("Do zdjęcia"));
    let stream = list(&db.pool, None).await?[0].stream_id;
    let lift = format!("action=lift&lock={stream}&revision=1&reason=APPEAL_ACCEPTED&note=case+42");
    let (status, _) = send(&app, form(&cookie, &csrf, lift)?).await?;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(list(&db.pool, None).await?[0].state, "LIFTED");

    // Seeing the list is not the right to change it.
    let (viewer, viewer_cookie) = db.staff(Some("game_operator")).await?;
    db.step_up(viewer).await?;
    let (status, html) = send(&app, get(PAGE, &viewer_cookie)?).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("name=\"character\""));
    let (_, outsider) = db.staff(None).await?;
    let (status, _) = send(&app, get(PAGE, &outsider)?).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    db.close().await
}
