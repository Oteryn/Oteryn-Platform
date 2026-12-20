use super::*;
use crate::web::PortalIdentity;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
    response::Response,
};
use oteryn_db::outbox::{self, Job};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const REASON: &str = "Verified support staffing request";
const STAFF_HOST: &str = "staff.example.invalid";

fn request(key: Uuid) -> InviteRequest<'static> {
    InviteRequest {
        key,
        reason: REASON,
    }
}

struct Fixture {
    root: PgPool,
    schema: String,
    invites: Invites<PortalIdentity>,
    key: DeliveryKey,
    inviter: CheckContext,
    recipient: CheckContext,
    role: Uuid,
}

impl Fixture {
    async fn open() -> TestResult<Self> {
        Self::open_at(None).await
    }

    async fn open_at(version: Option<i64>) -> TestResult<Self> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPool::connect(&url).await?;
        let schema = format!("staff_invites_{}", Uuid::now_v7().simple());
        oteryn_db::test_support::create_fixture_schema(&root, &schema).await?;
        let pool = fixture_pool(&url, &schema).await?;
        if let Some(version) = version {
            oteryn_db::MIGRATOR.run_to(version, &pool).await?;
        } else {
            oteryn_db::migrate(&pool).await?;
        }

        let inviter = account(&pool, "manager@example.invalid").await?;
        let recipient = account(&pool, "recipient@example.invalid").await?;
        let role = sqlx::query_scalar("SELECT id FROM roles WHERE key='support'")
            .fetch_one(&pool)
            .await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key IN ('platform_admin','support')")
            .bind(inviter.account).execute(&pool).await?;

        let identity = PortalIdentity::configured(pool.clone());
        Ok(Self {
            root,
            schema,
            invites: Invites {
                auth: Authorizer::new(pool.clone(), identity),
                pool,
            },
            key: DeliveryKey::parse(&"ab".repeat(32)).ok_or("test delivery key")?,
            inviter,
            recipient,
            role,
        })
    }

    async fn create(&self) -> TestResult<(Uuid, String)> {
        let id = self
            .invites
            .create(
                self.inviter,
                &self.key,
                " Recipient@Example.Invalid ",
                vec![self.role],
                "en",
                request(Uuid::now_v7()),
            )
            .await?;
        let payload: String = sqlx::query_scalar(
            "SELECT payload::text FROM outbox WHERE kind=$1 AND payload->>'invite'=$2",
        )
        .bind(MAIL_KIND)
        .bind(id.to_string())
        .fetch_one(&self.invites.pool)
        .await?;
        let DeliveryDecision::Send {
            email,
            locale,
            token,
            ..
        } = delivery(&self.invites.pool, &self.key, &payload).await?
        else {
            return Err("invite should be deliverable".into());
        };
        assert_eq!(email, "recipient@example.invalid");
        assert_eq!(locale, "en");
        assert!(!payload.contains(&token), "outbox stores only ciphertext");
        Ok((id, token))
    }

    async fn memberships(&self) -> TestResult<i64> {
        Ok(
            sqlx::query_scalar("SELECT count(*) FROM account_roles WHERE account_id=$1")
                .bind(self.recipient.account)
                .fetch_one(&self.invites.pool)
                .await?,
        )
    }

    async fn actions(&self, id: Uuid) -> TestResult<Vec<(String, Uuid)>> {
        Ok(sqlx::query_as(
            "SELECT action,actor FROM audit_log WHERE target=$1 ORDER BY created_at,id",
        )
        .bind(id.to_string())
        .fetch_all(&self.invites.pool)
        .await?)
    }

    async fn close(self) -> TestResult {
        self.invites.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        Ok(())
    }
}

async fn fixture_pool(url: &str, schema: &str) -> Result<PgPool, sqlx::Error> {
    let search_path = schema.to_owned();
    PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT pg_catalog.set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(url)
        .await
}

async fn account(pool: &PgPool, email: &str) -> TestResult<CheckContext> {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,status,email_verified_at,password_hash,locale) VALUES($1,$2,'active',now(),'unused','en')")
        .bind(id).bind(email).execute(pool).await?;
    let mut context = CheckContext::new(id);
    context.mfa_verified = true;
    let proof = crate::test_staff::proof(pool, id).await?;
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '1 hour' WHERE id_hash=$1")
        .bind(proof.session_hash.as_slice())
        .execute(pool)
        .await?;
    context.session_proof = Some(proof);
    Ok(context)
}

fn management_router(pool: &PgPool, key: Option<DeliveryKey>) -> TestResult<Router> {
    web::router_from(pool.clone(), key, &|name| match name {
        "OTERYN_ADMIN_PANEL" => Some("true".into()),
        "OTERYN_ADMIN_HOST" => Some(STAFF_HOST.into()),
        "OTERYN_MFA_KEY" => Some("31".repeat(32)),
        _ => None,
    })
    .map_err(|error| error.to_string().into())
}

async fn browser_session(pool: &PgPool, account: Uuid) -> TestResult<(String, String)> {
    let (proof, cookie) = crate::test_staff::proof_with_cookie(pool, account).await?;
    let csrf = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
        .bind(proof.session_hash.as_slice())
        .fetch_one(pool)
        .await?;
    Ok((cookie, csrf))
}

async fn manage_request(
    app: &Router,
    path: &str,
    cookie: &str,
    form: Option<String>,
) -> TestResult<Response> {
    let peer: std::net::SocketAddr = "127.0.0.1:44000".parse()?;
    let request = Request::builder()
        .method(if form.is_some() { "POST" } else { "GET" })
        .uri(format!("{path}?lang=en"))
        .extension(ConnectInfo(peer))
        .header("host", STAFF_HOST)
        .header("origin", format!("https://{STAFF_HOST}"))
        .header("cookie", cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.unwrap_or_default()))?;
    Ok(app.clone().oneshot(request).await?)
}

async fn navigation_request(
    app: &Router,
    path: &str,
    cookie: &str,
    browser_lang: &str,
) -> TestResult<(StatusCode, String)> {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(path)
                .header("host", STAFF_HOST)
                .header("cookie", cookie)
                .header("accept-language", browser_lang)
                .body(Body::empty())?,
        )
        .await?;
    let status = response.status();
    let html = String::from_utf8(to_bytes(response.into_body(), 256 * 1024).await?.to_vec())?;
    Ok((status, html))
}

async fn check_invite_navigation(source: &str) -> TestResult {
    use crate::console::access;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let (invite, _) = f.create().await?;
    let (manager, _) = browser_session(pool, f.inviter.account).await?;
    let (reader, _) = browser_session(pool, f.recipient.account).await?;
    sqlx::query(
        "WITH fixtures AS (
            INSERT INTO roles(key) VALUES ('legacy_invite_reader'), ('role_manager') RETURNING id,key
        )
        INSERT INTO role_permissions(role_id,permission)
        SELECT id,'admin.access' FROM fixtures
        UNION ALL
        SELECT id,CASE key WHEN 'legacy_invite_reader' THEN 'admin.staff_invites.list'
                           ELSE 'admin.roles.manage' END FROM fixtures",
    )
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='legacy_invite_reader'")
        .bind(f.recipient.account)
        .execute(pool)
        .await?;

    let app = |enabled| -> TestResult<Router> {
        let lookup = |name: &str| match name {
            "OTERYN_ADMIN_PANEL" => Some(if enabled { "true" } else { "false" }.into()),
            "OTERYN_ADMIN_HOST" => Some(STAFF_HOST.into()),
            "OTERYN_MFA_KEY" => Some("31".repeat(32)),
            _ => None,
        };
        let panel = crate::web::config_from(&lookup).map_err(|error| error.to_string())?;
        let identity = PortalIdentity::configured_from(pool.clone(), &lookup);
        let flags = access::Flags { console: true };
        Ok(crate::web::router(
            pool.clone(),
            panel.clone(),
            identity.clone(),
            identity.clone(),
        )
        .merge(access::router(
            pool.clone(),
            flags,
            panel,
            identity.clone(),
            identity.clone(),
            access::StoredMetadata::new(pool.clone(), flags, identity, Default::default()),
        ))
        .merge(web::router_from(pool.clone(), None, &lookup).map_err(|error| error.to_string())?))
    };
    let enabled = app(true)?;
    let disabled = app(false)?;
    let legacy = r#"href="/admin/roles/invitations""#;

    for (lang, browser_lang, heading) in [
        ("pl", "en", "Zaproszenia do zespołu"),
        ("en", "pl", "Staff invitations"),
    ] {
        let path = format!("{source}?lang={lang}");
        let destination = format!("/admin/staff-invites?lang={lang}");
        let link = format!(r#"href="{destination}""#);
        let (status, html) = navigation_request(&enabled, &path, &manager, browser_lang).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(legacy), "{source} dropped the legacy link");
        assert!(html.contains(&link), "{source} is missing {link}");

        let (status, html) = navigation_request(&enabled, &path, &reader, browser_lang).await?;
        if source == "/admin" {
            assert_eq!(status, StatusCode::OK);
            assert!(html.contains(legacy));
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        assert!(!html.contains("/admin/staff-invites"));
        let (status, _) = navigation_request(&enabled, &destination, &reader, browser_lang).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);

        for path in [&path, &destination] {
            let (status, html) =
                navigation_request(&disabled, path, &manager, browser_lang).await?;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(!html.contains("/admin/staff-invites"));
        }

        let (status, html) =
            navigation_request(&enabled, &destination, &manager, browser_lang).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&format!(r#"<html lang="{lang}">"#)));
        assert!(html.contains(&format!("<h1>{heading}</h1>")));
        assert!(html.contains("recipient@example.invalid"));
        assert!(html.contains(&format!("/admin/staff-invites/{invite}/revoke")));
        let invalid = format!("{destination}&approval=invalid");
        let (status, _) = navigation_request(&enabled, &invalid, &manager, browser_lang).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // Viewing invitations needs ManageRoles without legacy permissions or GrantRoles.
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=(SELECT id FROM roles WHERE key='platform_admin')")
        .bind(f.inviter.account)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='role_manager'")
        .bind(f.inviter.account)
        .execute(pool)
        .await?;
    let (status, html) =
        navigation_request(&enabled, &format!("{source}?lang=en"), &manager, "pl").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"href="/admin/staff-invites?lang=en""#));
    assert!(!html.contains(legacy));
    let (status, html) =
        navigation_request(&enabled, "/admin/staff-invites?lang=en", &manager, "pl").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("recipient@example.invalid"));
    assert_eq!(
        f.actions(invite).await?,
        vec![("staff.invite.created".into(), f.inviter.account)],
    );
    f.close().await
}

#[tokio::test]
async fn roles_links_to_localized_staff_invites() -> TestResult {
    check_invite_navigation("/admin/roles").await
}

#[tokio::test]
async fn access_console_links_to_localized_staff_invites() -> TestResult {
    check_invite_navigation("/admin/console/access").await
}

#[tokio::test]
async fn admin_home_links_to_localized_staff_invites() -> TestResult {
    check_invite_navigation("/admin").await
}

fn retry_form(attempts: i32, csrf: &str) -> String {
    format!("_csrf={csrf}&attempts={attempts}&reason=Mail+service+restored")
}

async fn claim_mail(pool: &PgPool) -> TestResult<Job> {
    let mut jobs = outbox::claim(pool, 2, 30).await?;
    assert_eq!(jobs.len(), 1);
    let job = jobs.pop().ok_or("missing staff invite job")?;
    assert_eq!(job.kind, MAIL_KIND);
    Ok(job)
}

async fn exhaust(pool: &PgPool, invite: Uuid) -> TestResult<Job> {
    let (previous, limit): (i32, i32) = sqlx::query_as(
        "SELECT attempts,max_attempts FROM outbox WHERE kind=$1 AND idempotency_key=$2",
    )
    .bind(MAIL_KIND)
    .bind(invite.to_string())
    .fetch_one(pool)
    .await?;
    assert!(previous < limit);
    for attempt in (previous + 1)..=limit {
        sqlx::query(
            "UPDATE outbox SET run_after=clock_timestamp() WHERE kind=$1 AND idempotency_key=$2",
        )
        .bind(MAIL_KIND)
        .bind(invite.to_string())
        .execute(pool)
        .await?;
        let job = claim_mail(pool).await?;
        assert_eq!(job.attempts, attempt);
        assert!(outbox::finish(pool, &job, Some("mail unavailable"), false).await?);
        if attempt == limit {
            let state: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id=$1")
                .bind(job.id)
                .fetch_one(pool)
                .await?;
            assert_eq!(state, "dead");
            return Ok(job);
        }
    }
    Err("missing exhausted claim".into())
}

#[tokio::test]
async fn exhausted_invite_retry_preserves_original_delivery_and_fences_replays() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let (id, token) = f.create().await?;
    let job = exhaust(pool, id).await?;
    let (cookie, csrf) = browser_session(pool, f.inviter.account).await?;
    crate::test_staff::recent_password(pool, &cookie).await?;
    let app = management_router(pool, Some(f.key.clone()))?;
    let route = format!("/admin/staff-invites/{id}/retry");

    for (app, retry_visible) in [(app.clone(), true), (management_router(pool, None)?, false)] {
        let page = manage_request(&app, "/admin/staff-invites", &cookie, None).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 64 * 1024).await?.to_vec())?;
        assert!(html.contains("Email delivery exhausted"));
        assert_eq!(html.contains(&route), retry_visible);
    }

    let post = |attempts| manage_request(&app, &route, &cookie, Some(retry_form(attempts, &csrf)));
    let unconfigured = management_router(pool, None)?;
    assert_eq!(
        manage_request(
            &unconfigured,
            &route,
            &cookie,
            Some(retry_form(job.attempts, &csrf))
        )
        .await?
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (first, duplicate) = tokio::join!(post(job.attempts), post(job.attempts));
    let statuses = [first?.status(), duplicate?.status()];
    assert!(statuses.contains(&StatusCode::SEE_OTHER) && statuses.contains(&StatusCode::CONFLICT));

    let exhausted_again = exhaust(pool, id).await?;
    assert_eq!(exhausted_again.attempts, job.attempts + 5);
    assert_eq!(post(job.attempts).await?.status(), StatusCode::CONFLICT);
    assert_eq!(
        post(exhausted_again.attempts).await?.status(),
        StatusCode::SEE_OTHER
    );

    let retry = claim_mail(pool).await?;
    assert_eq!(retry.id, job.id);
    assert_eq!(retry.payload, job.payload);
    assert_eq!(retry.attempts, exhausted_again.attempts + 1);
    assert!(!outbox::renew(pool, &exhausted_again, 30).await?);
    assert!(!outbox::finish(pool, &exhausted_again, None, false).await?);
    let key: String = sqlx::query_scalar("SELECT idempotency_key FROM outbox WHERE id=$1")
        .bind(retry.id)
        .fetch_one(pool)
        .await?;
    assert_eq!(key, id.to_string());
    assert!(matches!(
        delivery(pool, &f.key, &retry.payload).await?,
        DeliveryDecision::Send { email, token: original, .. }
        if email == "recipient@example.invalid" && original == token
    ));
    assert!(outbox::finish(pool, &retry, None, false).await?);
    f.invites.accept(f.recipient, &token).await?;
    assert_eq!(
        f.actions(id).await?,
        [
            ("staff.invite.created".into(), f.inviter.account),
            ("staff.invite.delivery_retried".into(), f.inviter.account),
            ("staff.invite.delivery_retried".into(), f.inviter.account),
            ("staff.invite.accepted".into(), f.recipient.account),
        ]
    );
    f.close().await
}

#[tokio::test]
async fn exhausted_invite_retry_refuses_unsafe_requests() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let (id, _) = f.create().await?;
    let job = exhaust(pool, id).await?;
    let app = management_router(pool, Some(f.key.clone()))?;
    let (cookie, csrf) = browser_session(pool, f.inviter.account).await?;
    let path = format!("/admin/staff-invites/{id}/retry");
    let post = |form| manage_request(&app, &path, &cookie, Some(form));
    assert_eq!(
        post(retry_form(job.attempts, &csrf)).await?.status(),
        StatusCode::FORBIDDEN
    );
    crate::test_staff::recent_password(pool, &cookie).await?;
    assert_eq!(
        post("attempts=5&reason=Retry".into()).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(retry_form(-1, &csrf)).await?.status(),
        StatusCode::BAD_REQUEST
    );

    let other = account(pool, "other-manager@example.invalid").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key IN ('platform_admin','support')")
        .bind(other.account).execute(pool).await?;
    let (other_cookie, other_csrf) = browser_session(pool, other.account).await?;
    crate::test_staff::recent_password(pool, &other_cookie).await?;
    assert_eq!(
        manage_request(
            &app,
            &path,
            &other_cookie,
            Some(retry_form(job.attempts, &other_csrf))
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );

    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
        .bind(f.inviter.account)
        .bind(f.role)
        .execute(pool)
        .await?;
    assert_eq!(
        post(retry_form(job.attempts, &csrf)).await?.status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(f.inviter.account)
        .bind(f.role)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE staff_invites SET requires_approval=true WHERE id=$1")
        .bind(id)
        .execute(pool)
        .await?;
    f.invites.approve(other, id, REASON).await?;
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
        .bind(other.account)
        .bind(f.role)
        .execute(pool)
        .await?;
    assert_eq!(
        post(retry_form(job.attempts, &csrf)).await?.status(),
        StatusCode::FORBIDDEN
    );
    f.invites.revoke(f.inviter, id, REASON).await?;
    assert_eq!(
        post(retry_form(job.attempts, &csrf)).await?.status(),
        StatusCode::FORBIDDEN
    );

    let (expired, _) = f.create().await?;
    let expired_job = exhaust(pool, expired).await?;
    sqlx::query("UPDATE staff_invites SET created_at=now()-interval '49 hours',expires_at=now()-interval '1 hour' WHERE id=$1")
        .bind(expired).execute(pool).await?;
    let (accepted, token) = f.create().await?;
    let accepted_job = exhaust(pool, accepted).await?;
    f.invites.accept(f.recipient, &token).await?;
    for (invite, job) in [(expired, expired_job), (accepted, accepted_job)] {
        let path = format!("/admin/staff-invites/{invite}/retry");
        assert_eq!(
            manage_request(&app, &path, &cookie, Some(retry_form(job.attempts, &csrf)))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    let (dead, retries): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM outbox WHERE kind=$1 AND state='dead' AND attempts=max_attempts),
                (SELECT count(*) FROM audit_log WHERE action='staff.invite.delivery_retried')",
    )
    .bind(MAIL_KIND)
    .fetch_one(pool)
    .await?;
    assert_eq!((dead, retries), (3, 0));
    f.close().await
}

#[tokio::test]
async fn success_requires_mfa_and_consumes_once() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (id, token) = f.create().await?;
    let expiry: bool = sqlx::query_scalar(
        "SELECT expires_at-created_at=interval '48 hours' FROM staff_invites WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&f.invites.pool)
    .await?;
    assert!(expiry);
    assert_eq!(f.memberships().await?, 0);
    let mut without_mfa = f.recipient;
    without_mfa.session_proof = None;
    assert!(matches!(
        f.invites.accept(without_mfa, &token).await,
        Err(Error::Denied)
    ));

    let proof = f.recipient.session_proof.ok_or("missing proof")?;
    // Include a remembered device, pending challenges, and a grant from
    // another session, all bound to the recipient's current credentials.
    let previous_tokens = sqlx::query(
        "INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
         SELECT sha256(convert_to(credential.purpose,'UTF8')),t.account_id,t.generation,t.credential_hash,
                credential.purpose,t.expires_at
         FROM account_mfa_tokens t CROSS JOIN unnest(ARRAY['trusted','challenge','email','grant']) credential(purpose)
         WHERE t.token_hash=$1",
    )
    .bind(proof.grant_hash.as_slice())
    .execute(&f.invites.pool)
    .await?;
    assert_eq!(previous_tokens.rows_affected(), 4);
    let old_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
            .bind(proof.session_hash.as_slice())
            .fetch_one(&f.invites.pool)
            .await?;
    // Both requests race the real database mutation. Exactly one can succeed.
    let (first, second) = tokio::join!(
        f.invites.accept(f.recipient, &token),
        f.invites.accept(f.recipient, &token)
    );
    assert!(matches!(
        (first, second),
        (Ok(_), Err(Error::Denied)) | (Err(Error::Denied), Ok(_))
    ));
    let (new_id, new_csrf, same_grant): (Vec<u8>, String, bool) = sqlx::query_as(
        "SELECT id_hash,csrf_token,sha256(convert_to(data->>'mfa_grant','UTF8'))=$2
         FROM web_sessions WHERE account_id=$1",
    )
    .bind(f.recipient.account)
    .bind(proof.grant_hash.as_slice())
    .fetch_one(&f.invites.pool)
    .await?;
    assert!(new_id != proof.session_hash && new_csrf != old_csrf && same_grant);
    let surviving_tokens: Vec<(Vec<u8>, String)> =
        sqlx::query_as("SELECT token_hash,purpose FROM account_mfa_tokens WHERE account_id=$1")
            .bind(f.recipient.account)
            .fetch_all(&f.invites.pool)
            .await?;
    assert_eq!(
        surviving_tokens,
        [(proof.grant_hash.to_vec(), "grant".into())]
    );
    assert!(
        !rbac::durable_session_in(
            &mut *f.invites.pool.acquire().await?,
            f.recipient.account,
            proof
        )
        .await
        .map_err(|_| "durable session lookup failed")?
    );
    assert_eq!(f.memberships().await?, 1);
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    assert_eq!(
        f.actions(id).await?,
        [
            ("staff.invite.created".into(), f.inviter.account),
            ("staff.invite.accepted".into(), f.recipient.account),
        ]
    );
    f.close().await
}

#[tokio::test]
async fn accepted_invite_rotation_does_not_let_the_previous_cookie_recover() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (_, token) = f.create().await?;
    let proof = f.recipient.session_proof.ok_or("missing proof")?;
    f.invites.accept(f.recipient, &token).await?;
    let history: Vec<(bool, bool)> = sqlx::query_as(
        "SELECT rotated_at IS NOT NULL, recoverable FROM web_session_cookie_history
         WHERE id_hash=$1",
    )
    .bind(proof.session_hash.as_slice())
    .fetch_all(&f.invites.pool)
    .await?;
    assert_eq!(history, [(true, false)]);
    f.close().await
}

#[tokio::test]
async fn escalation_is_refused_at_issue_and_after_loss_of_role() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (admin, other): (Uuid, Uuid) = sqlx::query_as(
        "SELECT a.id,b.id FROM roles a CROSS JOIN roles b WHERE a.key='platform_admin' AND b.key='content_editor'",
    ).fetch_one(&f.invites.pool).await?;
    assert!(matches!(
        f.invites
            .create(
                f.inviter,
                &f.key,
                "recipient@example.invalid",
                vec![other],
                "en",
                request(Uuid::now_v7()),
            )
            .await,
        Err(Error::Denied)
    ));
    let (id, token) = f.create().await?;
    let payload: String =
        sqlx::query_scalar("SELECT payload::text FROM outbox WHERE kind=$1 AND idempotency_key=$2")
            .bind(MAIL_KIND)
            .bind(id.to_string())
            .fetch_one(&f.invites.pool)
            .await?;
    // The inviter retains management access but loses the requested role.
    let manager: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('invite_manager') RETURNING id")
            .fetch_one(&f.invites.pool)
            .await?;
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.manage'),($1,'admin.roles.grant'),($1,'admin.access')")
        .bind(manager).execute(&f.invites.pool).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(f.inviter.account)
        .bind(manager)
        .execute(&f.invites.pool)
        .await?;
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
        .bind(f.inviter.account)
        .bind(f.role)
        .execute(&f.invites.pool)
        .await?;
    assert!(matches!(
        delivery(&f.invites.pool, &f.key, &payload).await?,
        DeliveryDecision::AwaitingIssuerAuthority
    ));
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    // Restoring the requested role while removing management access also
    // leaves the issuer ineligible to delegate it.
    sqlx::query("UPDATE account_roles SET role_id=$2 WHERE account_id=$1 AND role_id=$3")
        .bind(f.inviter.account)
        .bind(f.role)
        .bind(admin)
        .execute(&f.invites.pool)
        .await?;
    assert!(matches!(
        delivery(&f.invites.pool, &f.key, &payload).await?,
        DeliveryDecision::Send { .. }
    ));
    assert!(matches!(
        f.invites
            .create(
                f.inviter,
                &f.key,
                "recipient@example.invalid",
                vec![admin],
                "en",
                request(Uuid::now_v7()),
            )
            .await,
        Err(Error::Denied)
    ));
    sqlx::query(
        "DELETE FROM role_permissions WHERE role_id=$1 AND permission='admin.roles.manage'",
    )
    .bind(manager)
    .execute(&f.invites.pool)
    .await?;
    assert!(matches!(
        delivery(&f.invites.pool, &f.key, &payload).await?,
        DeliveryDecision::AwaitingIssuerAuthority
    ));
    assert_eq!(f.memberships().await?, 0);
    sqlx::query("UPDATE staff_invites SET created_at=now()-interval '49 hours',expires_at=now()-interval '1 hour' WHERE id=$1")
        .bind(id).execute(&f.invites.pool).await?;
    assert!(matches!(
        delivery(&f.invites.pool, &f.key, &payload).await?,
        DeliveryDecision::Closed
    ));
    f.close().await
}

#[tokio::test]
async fn issuance_refuses_normalized_self_invite_without_side_effects() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let result = f
        .invites
        .create(
            f.inviter,
            &f.key,
            " Manager@Example.Invalid ",
            vec![f.role],
            "en",
            request(Uuid::now_v7()),
        )
        .await;
    assert!(matches!(result, Err(Error::InvalidInput)), "{result:?}");

    let effects: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM staff_invites),
                (SELECT count(*) FROM outbox WHERE kind=$1),
                (SELECT count(*) FROM audit_log WHERE action='staff.invite.created')",
    )
    .bind(MAIL_KIND)
    .fetch_one(&f.invites.pool)
    .await?;
    assert_eq!(effects, (0, 0, 0));

    let (id, _) = f.create().await?;
    assert_eq!(
        f.actions(id).await?,
        [("staff.invite.created".into(), f.inviter.account)]
    );
    f.close().await
}

#[tokio::test]
async fn invalid_delivery_mailboxes_cannot_be_issued() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    for email in [
        "Team Member <recipient@example.invalid>",
        "staff@[192.0.2.1]",
    ] {
        assert!(matches!(
            f.invites
                .create(
                    f.inviter,
                    &f.key,
                    email,
                    vec![f.role],
                    "en",
                    request(Uuid::now_v7())
                )
                .await,
            Err(Error::InvalidInput)
        ));
    }
    let (invites, jobs): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM staff_invites),(SELECT count(*) FROM outbox WHERE kind=$1)",
    )
    .bind(MAIL_KIND)
    .fetch_one(&f.invites.pool)
    .await?;
    assert_eq!((invites, jobs), (0, 0));
    f.close().await
}

#[tokio::test]
async fn expired_revoked_and_wrong_account_are_refused() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (expired, expired_token) = f.create().await?;
    sqlx::query("UPDATE staff_invites SET created_at=now()-interval '49 hours',expires_at=now()-interval '1 hour' WHERE id=$1")
        .bind(expired).execute(&f.invites.pool).await?;
    assert!(matches!(
        f.invites.accept(f.recipient, &expired_token).await,
        Err(Error::Denied)
    ));

    let (revoked, revoked_token) = f.create().await?;
    f.invites.revoke(f.inviter, revoked, REASON).await?;
    assert!(matches!(
        f.invites.accept(f.recipient, &revoked_token).await,
        Err(Error::Denied)
    ));
    assert_eq!(
        f.actions(revoked).await?,
        [
            ("staff.invite.created".into(), f.inviter.account),
            ("staff.invite.revoked".into(), f.inviter.account),
        ]
    );

    let (wrong, wrong_token) = f.create().await?;
    let wrong_account = account(&f.invites.pool, "other@example.invalid").await?;
    assert!(matches!(
        f.invites.accept(wrong_account, &wrong_token).await,
        Err(Error::Denied)
    ));
    assert_eq!(
        f.actions(wrong).await?,
        [("staff.invite.created".into(), f.inviter.account)]
    );
    assert_eq!(f.memberships().await?, 0);
    f.invites.accept(f.recipient, &wrong_token).await?;
    f.close().await
}

#[tokio::test]
async fn rollback_mail_recovers_only_live_matching_invites() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let (live, original_token) = f.create().await?;
    let (revoked, _) = f.create().await?;
    let (expired, _) = f.create().await?;
    let (wrong_token, _) = f.create().await?;
    let (different_error, _) = f.create().await?;
    let platform: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(pool)
        .await?;
    let privileged = f
        .invites
        .create(
            f.inviter,
            &f.key,
            "recipient@example.invalid",
            vec![platform],
            "en",
            request(Uuid::now_v7()),
        )
        .await?;

    let mut tx = pool.begin().await?;
    let unrelated = oteryn_db::outbox::enqueue(
        &mut tx,
        "email.unrelated",
        "{}",
        &live.to_string(),
        OffsetDateTime::now_utc(),
        5,
    )
    .await?;
    tx.commit().await?;
    sqlx::query("UPDATE outbox SET run_after=clock_timestamp()")
        .execute(pool)
        .await?;
    let rollback_claims = oteryn_db::outbox::claim(pool, 16, 60).await?;
    assert_eq!(rollback_claims.len(), 7);
    for job in &rollback_claims {
        let error = if job.kind == MAIL_KIND
            && serde_json::from_str::<Delivery>(&job.payload)?.invite == different_error
        {
            "staff invite delivery failed"
        } else {
            "unknown job kind: email.staff-invite"
        };
        assert!(oteryn_db::outbox::finish(pool, job, Some(error), true).await?);
    }
    assert!(oteryn_db::outbox::claim(pool, 16, 60).await?.is_empty());

    f.invites.revoke(f.inviter, revoked, REASON).await?;
    sqlx::query("UPDATE staff_invites SET created_at=now()-interval '49 hours',expires_at=now()-interval '1 hour' WHERE id=$1")
        .bind(expired)
        .execute(pool)
        .await?;
    // A valid ciphertext for a different token must not revive the job.
    sqlx::query("UPDATE outbox SET payload=$2::text::jsonb WHERE kind=$1 AND idempotency_key=$3")
        .bind(MAIL_KIND)
        .bind(json!({"invite":wrong_token,"ciphertext":f.key.seal(&original_token)?}).to_string())
        .bind(wrong_token.to_string())
        .execute(pool)
        .await?;

    let (left, right) = tokio::join!(
        recover_rollback_mail(pool, &f.key),
        recover_rollback_mail(pool, &f.key)
    );
    assert_eq!(left? + right?, 2);
    assert_eq!(recover_rollback_mail(pool, &f.key).await?, 0);
    for invite in [revoked, expired, wrong_token, different_error] {
        let state: String =
            sqlx::query_scalar("SELECT state FROM outbox WHERE kind=$1 AND idempotency_key=$2")
                .bind(MAIL_KIND)
                .bind(invite.to_string())
                .fetch_one(pool)
                .await?;
        assert_eq!(state, "dead", "{invite}");
    }
    let unrelated_state: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id=$1")
        .bind(unrelated)
        .fetch_one(pool)
        .await?;
    assert_eq!(unrelated_state, "dead");

    let claimed = oteryn_db::outbox::claim(pool, 16, 60).await?;
    assert_eq!(claimed.len(), 2);
    for job in &claimed {
        let invite = serde_json::from_str::<Delivery>(&job.payload)?.invite;
        let (idempotency_key, last_error): (String, Option<String>) =
            sqlx::query_as("SELECT idempotency_key,last_error FROM outbox WHERE id=$1")
                .bind(job.id)
                .fetch_one(pool)
                .await?;
        assert_eq!(idempotency_key, invite.to_string());
        assert_eq!(last_error, None);
        let old = rollback_claims
            .iter()
            .find(|old| old.id == job.id)
            .ok_or("job ID changed")?;
        assert_eq!(old.payload, job.payload);
        assert_eq!(job.attempts, old.attempts + 1);
        assert!(!oteryn_db::outbox::finish(pool, old, None, false).await?);
        match delivery(pool, &f.key, &job.payload).await? {
            DeliveryDecision::Send { token, .. } => {
                assert_eq!(invite, live);
                assert_eq!(token, original_token);
            }
            DeliveryDecision::AwaitingApproval => assert_eq!(invite, privileged),
            decision => return Err(format!("unexpected delivery decision: {decision:?}").into()),
        }
    }
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
        .bind(f.inviter.account)
        .bind(f.role)
        .execute(pool)
        .await?;
    let live_payload = &claimed
        .iter()
        .find(|job| job.payload.contains(&live.to_string()))
        .ok_or("expected recovered live mail")?
        .payload;
    assert!(matches!(
        delivery(pool, &f.key, live_payload).await?,
        DeliveryDecision::AwaitingIssuerAuthority
    ));
    f.close().await
}

#[tokio::test]
async fn privileged_invite_requires_independent_current_authority() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let platform: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(pool)
        .await?;
    let id = f
        .invites
        .create(
            f.inviter,
            &f.key,
            "recipient@example.invalid",
            vec![platform],
            "en",
            request(Uuid::now_v7()),
        )
        .await?;
    let payload: String =
        sqlx::query_scalar("SELECT payload::text FROM outbox WHERE kind=$1 AND idempotency_key=$2")
            .bind(MAIL_KIND)
            .bind(id.to_string())
            .fetch_one(pool)
            .await?;
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::AwaitingApproval
    ));
    let job: Delivery = serde_json::from_str(&payload)?;
    let token = f.key.open(&job.ciphertext).ok_or("missing token")?;
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        f.invites.approve(f.inviter, id, REASON).await,
        Err(Error::Denied)
    ));
    assert_eq!(f.memberships().await?, 0);

    let second = account(pool, "approver@example.invalid").await?;
    assert!(matches!(
        f.invites.approve(second, id, REASON).await,
        Err(Error::Denied)
    ));
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2),($3,$2)")
        .bind(second.account)
        .bind(platform)
        .bind(f.recipient.account)
        .execute(pool)
        .await?;
    assert!(matches!(
        f.invites.approve(f.recipient, id, REASON).await,
        Err(Error::Denied)
    ));
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(f.recipient.account)
        .execute(pool)
        .await?;
    f.invites.approve(second, id, REASON).await?;
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::Send { .. }
    ));

    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(second.account)
        .execute(pool)
        .await?;
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(second.account)
        .bind(platform)
        .execute(pool)
        .await?;
    f.invites.accept(f.recipient, &token).await?;
    assert_eq!(f.memberships().await?, 1);
    assert_eq!(
        f.actions(id).await?,
        [
            ("staff.invite.created".into(), f.inviter.account),
            ("staff.invite.approved".into(), second.account),
            ("staff.invite.accepted".into(), f.recipient.account),
        ]
    );
    f.close().await
}

#[tokio::test]
async fn issuance_retry_and_visibility_are_scoped_to_the_issuer() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let other = account(pool, "other-manager@example.invalid").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(other.account).execute(pool).await?;
    let request_key = Uuid::now_v7();
    let issue = || {
        f.invites.create(
            f.inviter,
            &f.key,
            "recipient@example.invalid",
            vec![f.role],
            "en",
            request(request_key),
        )
    };
    sqlx::query("UPDATE web_sessions SET sudo_until=NULL WHERE account_id=$1")
        .bind(f.inviter.account)
        .execute(pool)
        .await?;
    assert!(matches!(issue().await, Err(Error::Denied)));
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '1 hour' WHERE account_id=$1")
        .bind(f.inviter.account)
        .execute(pool)
        .await?;
    let (first, retry) = tokio::join!(issue(), issue());
    let id = first?;
    assert_eq!(retry?, id);
    assert!(matches!(
        f.invites
            .create(
                f.inviter,
                &f.key,
                "recipient@example.invalid",
                vec![f.role],
                "pl",
                request(request_key),
            )
            .await,
        Err(Error::InvalidInput)
    ));
    assert!(matches!(
        f.invites.revoke(f.inviter, id, "  ").await,
        Err(Error::InvalidInput)
    ));
    let pending = pending_for(pool, f.inviter.account, None).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, id);
    assert!(pending_for(pool, other.account, None).await?.is_empty());
    assert!(matches!(
        f.invites.revoke(other, id, REASON).await,
        Err(Error::Denied)
    ));
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox WHERE kind=$1")
        .bind(MAIL_KIND)
        .fetch_one(pool)
        .await?;
    assert_eq!(jobs, 1);
    f.invites.revoke(f.inviter, id, REASON).await?;
    let audit: Vec<(String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT action,before->>'status',after->>'status',after->>'reason'
         FROM audit_log WHERE target=$1 ORDER BY created_at,id",
    )
    .bind(id.to_string())
    .fetch_all(pool)
    .await?;
    assert_eq!(
        audit,
        [
            (
                "staff.invite.created".into(),
                None,
                "pending".into(),
                REASON.into()
            ),
            (
                "staff.invite.revoked".into(),
                Some("pending".into()),
                "revoked".into(),
                REASON.into()
            ),
        ]
    );
    assert_eq!(issue().await?, id);
    assert!(pending_for(pool, f.inviter.account, None).await?.is_empty());
    f.close().await
}

#[tokio::test]
async fn postgres_disposed_recipient_cannot_be_reinvited_by_replaying_a_request() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Method, Request, StatusCode, header},
    };
    use oteryn_db::outbox;
    use oteryn_identity::{export, termination::retention::Retention};
    use std::net::SocketAddr;
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let worker_pool = fixture_pool(&url, &f.schema).await?;
    let (proof, cookie) = crate::test_staff::proof_with_cookie(pool, f.inviter.account).await?;
    crate::test_staff::recent_password(pool, &cookie).await?;
    let csrf: String = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
        .bind(proof.session_hash.as_slice())
        .fetch_one(pool)
        .await?;
    let router = |pool: &PgPool, enabled: bool| {
        web::router_from(
            pool.clone(),
            DeliveryKey::parse(&"ab".repeat(32)),
            &|name| match name {
                "OTERYN_ADMIN_PANEL" => Some(enabled.to_string()),
                "OTERYN_ADMIN_HOST" => Some("staff.example.invalid".into()),
                "OTERYN_MFA_KEY" => Some("cd".repeat(32)),
                _ => None,
            },
        )
        .map_err(|error| error.to_string())
    };
    let browser = |method: Method, path: &str, body: String, csrf: &str| {
        Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "staff.example.invalid")
            .header(header::ORIGIN, "https://staff.example.invalid")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("x-csrf-token", csrf)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 8080))))
            .body(Body::from(body))
    };
    let request_key = Uuid::now_v7();
    let email = "recipient@example.invalid";
    let form = |email: &str, key: Uuid| {
        serde_urlencoded::to_string([
            ("email", email),
            ("role", &f.role.to_string()),
            ("request_key", &key.to_string()),
            ("reason", REASON),
        ])
    };
    let submit = |lang: &str, email: &str, key: Uuid, csrf: &str| {
        browser(
            Method::POST,
            &format!("/admin/staff-invites?lang={lang}"),
            form(email, key)?,
            csrf,
        )
        .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })
    };
    let get = |path: &str| browser(Method::GET, path, String::new(), &csrf);
    let counts = || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM staff_invites),
                    (SELECT count(*) FROM outbox WHERE kind='email.staff-invite'),
                    (SELECT count(*) FROM audit_log WHERE action='staff.invite.created')",
        )
        .fetch_one(pool)
    };

    let off = router(pool, false)?;
    for lang in ["en", "pl"] {
        for req in [
            get(&format!("/admin/staff-invites?lang={lang}"))?,
            get(&format!("/{lang}/staff-invite"))?,
            submit(lang, email, request_key, &csrf)?,
        ] {
            assert_eq!(
                off.clone().oneshot(req).await?.status(),
                StatusCode::NOT_FOUND
            );
        }
    }
    assert_eq!(counts().await?, (0, 0, 0));

    let app = router(pool, true)?;
    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(submit("en", email, request_key, &csrf)?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/admin/staff-invites?lang=en"
        );
    }
    assert_eq!(counts().await?, (1, 1, 1));
    let invite: Uuid = sqlx::query_scalar("SELECT id FROM staff_invites")
        .fetch_one(pool)
        .await?;
    let claims = outbox::claim(&worker_pool, 1, 600).await?;
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].kind, MAIL_KIND);
    let DeliveryDecision::Send { token, .. } =
        delivery(&worker_pool, &f.key, &claims[0].payload).await?
    else {
        return Err("the separate delivery claimant should see the live invitation".into());
    };

    // Start at the durable state produced by closure finalization, with the
    // retention deadline elapsed and the invite predating that closure.
    sqlx::query("UPDATE accounts SET email='closed@account.invalid',status='closed' WHERE id=$1")
        .bind(f.recipient.account)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at,disposal_addresses)
         VALUES($1,now()-interval '60 days',now()-interval '32 days',now()-interval '31 days',
                ARRAY[sha256(convert_to($2,'UTF8'))])",
    )
    .bind(f.recipient.account)
    .bind(email)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE staff_invites SET created_at=now()-interval '32 days' WHERE id=$1")
        .bind(invite)
        .execute(pool)
        .await?;
    let worker = Retention(worker_pool.clone());
    worker.run(10).await?;
    assert_eq!(counts().await?, (1, 1, 1), "a live lease defers erasure");
    assert!(outbox::finish(&worker_pool, &claims[0], None, false).await?);
    worker.run(10).await?;
    worker.run(10).await?;
    assert_eq!(counts().await?, (0, 0, 1));
    assert!(matches!(
        delivery(&worker_pool, &f.key, &claims[0].payload).await?,
        DeliveryDecision::Closed
    ));

    // Rebuild the browser router after disposal. Each replay goes through the
    // real guards and must leave all three durable effects unchanged.
    drop(app);
    let restarted_pool = fixture_pool(&url, &f.schema).await?;
    let app = router(&restarted_pool, true)?;
    for (lang, refusal) in [
        ("en", "This invitation cannot be used."),
        ("pl", "Nie można użyć tego zaproszenia."),
    ] {
        let replay = app
            .clone()
            .oneshot(submit(lang, email, request_key, &csrf)?)
            .await?;
        assert_eq!(replay.status(), StatusCode::CONFLICT);
        assert_eq!(counts().await?, (0, 0, 1));
        let body = String::from_utf8(to_bytes(replay.into_body(), 65536).await?.to_vec())?;
        assert!(body.contains(refusal));
        assert!(!body.contains(email));

        let list = app
            .clone()
            .oneshot(get(&format!("/admin/staff-invites?lang={lang}"))?)
            .await?;
        assert_eq!(list.status(), StatusCode::OK);
        let body = String::from_utf8(to_bytes(list.into_body(), 65536).await?.to_vec())?;
        assert!(!body.contains(email));
        assert!(!body.contains(&invite.to_string()));
        assert_eq!(
            app.clone()
                .oneshot(get(&format!(
                    "/admin/staff-invites?lang={lang}&approval={invite}"
                ))?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let mut link = get(&format!("/{lang}/staff-invite?token={token}"))?;
        link.headers_mut().remove(header::COOKIE);
        let response = app.clone().oneshot(link).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(body.contains(refusal));
    }
    for (req, status) in [
        (
            submit("en", "different@example.invalid", request_key, &csrf)?,
            StatusCode::CONFLICT,
        ),
        (
            submit("en", email, request_key, "bad-csrf")?,
            StatusCode::FORBIDDEN,
        ),
        (
            submit("en", email, Uuid::nil(), &csrf)?,
            StatusCode::BAD_REQUEST,
        ),
    ] {
        assert_eq!(app.clone().oneshot(req).await?.status(), status);
    }
    assert_eq!(counts().await?, (0, 0, 1));

    let (_, session) = cookie.split_once('=').ok_or("missing session cookie")?;
    let export = export::stream_download(
        &restarted_pool,
        &export::ExportConfig { enabled: true },
        session,
    )
    .await
    .map_err(|status| format!("issuer export returned {status}"))?;
    let document: serde_json::Value =
        serde_json::from_slice(&to_bytes(export, 1024 * 1024).await?)?;
    assert_eq!(document["staff_invites"], serde_json::json!([]));
    assert!(document.get("staff_invite_requests").is_none());

    let fresh = app
        .oneshot(submit(
            "pl",
            "fresh@example.invalid",
            Uuid::now_v7(),
            &csrf,
        )?)
        .await?;
    assert_eq!(fresh.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        fresh.headers()[header::LOCATION],
        "/admin/staff-invites?lang=pl"
    );
    assert_eq!(counts().await?, (1, 1, 2));
    restarted_pool.close().await;
    worker_pool.close().await;
    f.close().await
}

#[tokio::test]
async fn issuance_replays_after_recipient_redaction() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let worker_pool = fixture_pool(&std::env::var("PORTAL_TEST_DATABASE_URL")?, &f.schema).await?;
    let key = Uuid::now_v7();
    let email = "unregistered@example.invalid";
    let issue = |address, roles, locale| {
        f.invites
            .create(f.inviter, &f.key, address, roles, locale, request(key))
    };
    let id = issue(email, vec![f.role], "pl").await?;
    sqlx::query(
        "UPDATE staff_invites SET created_at=now()-interval '40 days',
         expires_at=now()-interval '38 days' WHERE id=$1",
    )
    .bind(id)
    .execute(pool)
    .await?;
    oteryn_identity::termination::retention::Retention(worker_pool.clone())
        .run(10)
        .await?;
    let (address, jobs, audits): (String, i64, i64) = sqlx::query_as(
        "SELECT email,
                (SELECT count(*) FROM outbox WHERE kind='email.staff-invite'),
                (SELECT count(*) FROM audit_log WHERE action='staff.invite.created')
         FROM staff_invites WHERE id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    assert_eq!((address.as_str(), jobs, audits), ("[redacted]", 0, 1));
    assert_eq!(
        issue(" Unregistered@Example.Invalid ", vec![f.role; 2], "pl").await?,
        id
    );
    for (address, roles, locale) in [
        ("different@example.invalid", vec![f.role], "pl"),
        (email, vec![Uuid::now_v7()], "pl"),
        (email, vec![f.role], "en"),
        ("invalid", vec![f.role], "pl"),
    ] {
        assert!(matches!(
            issue(address, roles, locale).await,
            Err(Error::InvalidInput)
        ));
    }
    let effects: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM staff_invites),
                (SELECT count(*) FROM outbox WHERE kind='email.staff-invite'),
                (SELECT count(*) FROM audit_log WHERE action='staff.invite.created')",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(effects, (1, 0, 1));
    worker_pool.close().await;
    f.close().await
}

#[tokio::test]
async fn postgres_request_keys_survive_upgrade_and_verified_legacy_erasure() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open_at(Some(20261207100130)).await?;
    let pool = &f.invites.pool;
    let key = Uuid::now_v7();
    let email = "recipient@example.invalid";
    let old_invite = Uuid::now_v7();
    let keyless_invite = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO staff_invites
             (id,email,role_ids,invited_by,token_hash,locale,created_at,expires_at,request_key)
         VALUES ($1,$3,ARRAY[$4::uuid],$5,sha256(uuid_send($1)),'en',
                 now()-interval '33 days',now()-interval '31 days',$6),
                ($2,$3,ARRAY[$4::uuid],$5,sha256(uuid_send($2)),'pl',
                 now()-interval '33 days',now()-interval '31 days',NULL)",
    )
    .bind(old_invite)
    .bind(keyless_invite)
    .bind(email)
    .bind(f.role)
    .bind(f.inviter.account)
    .bind(key)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(f.recipient.account)
        .execute(pool)
        .await?;
    let closure: Uuid = sqlx::query_scalar(
        "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at,disposed_at)
         VALUES($1,now()-interval '60 days',now()-interval '33 days',now()-interval '32 days',now())
         RETURNING id",
    )
    .bind(f.recipient.account)
    .fetch_one(pool)
    .await?;

    oteryn_db::migrate(pool).await?;
    let issue = || {
        f.invites
            .create(f.inviter, &f.key, email, vec![f.role], "en", request(key))
    };
    assert_eq!(issue().await?, old_invite);
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT platform_erase_legacy_staff_invites($1,$2)")
            .bind(closure)
            .bind([old_invite, keyless_invite].as_slice())
            .fetch_one(pool)
            .await?
    );
    assert!(matches!(issue().await, Err(Error::Conflict)));
    let keys: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT invited_by,request_key FROM staff_invite_requests")
            .fetch_all(pool)
            .await?;
    assert_eq!(keys, [(f.inviter.account, key)]);

    // Exercise the insert-side fence in the state left by versions that
    // removed the invitation row and kept its separate request key.
    let mut legacy = pool.begin().await?;
    sqlx::query("DELETE FROM staff_invites WHERE id=$1")
        .bind(old_invite)
        .execute(&mut *legacy)
        .await?;
    let duplicate = sqlx::query(
        "INSERT INTO staff_invites
             (id,email,role_ids,invited_by,token_hash,locale,created_at,expires_at,request_key)
         VALUES ($1,$2,ARRAY[$3::uuid],$4,sha256(uuid_send($1)),'en',now(),now()+interval '48 hours',$5)",
    )
    .bind(Uuid::now_v7())
    .bind(email)
    .bind(f.role)
    .bind(f.inviter.account)
    .bind(key)
    .execute(&mut *legacy)
    .await;
    assert!(matches!(
        duplicate,
        Err(sqlx::Error::Database(error))
            if error.is_unique_violation()
                && error.constraint() == Some("staff_invite_requests_pkey")
    ));
    legacy.rollback().await?;
    let retained: Vec<(Uuid, String, Option<Uuid>)> =
        sqlx::query_as("SELECT id,email,request_key FROM staff_invites")
            .fetch_all(pool)
            .await?;
    assert_eq!(retained, [(old_invite, "[redacted]".into(), Some(key))]);

    let delivery_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE kind=$1 AND idempotency_key=ANY($2)")
            .bind(MAIL_KIND)
            .bind([old_invite.to_string(), keyless_invite.to_string()].as_slice())
            .fetch_one(pool)
            .await?;
    assert_eq!(delivery_count, 0);

    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(f.inviter.account)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at)
         VALUES($1,now()-interval '60 days',now()-interval '32 days',now()-interval '31 days')",
    )
    .bind(f.inviter.account)
    .execute(pool)
    .await?;
    oteryn_identity::termination::retention::Retention(pool.clone())
        .run(10)
        .await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM staff_invite_requests")
        .fetch_one(pool)
        .await?;
    assert_eq!(count, 0, "disposing the issuer removes their saved keys");
    f.close().await
}

#[tokio::test]
async fn redemption_bounds_the_first_invitation_read() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (_, token) = f.create().await?;
    let mut ddl = f.invites.pool.begin().await?;
    sqlx::query("LOCK TABLE staff_invites IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *ddl)
        .await?;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        f.invites.accept(f.recipient, &token),
    )
    .await?;
    assert!(
        matches!(result, Err(Error::Storage(sqlx::Error::Database(error)))
        if matches!(error.code().as_deref(), Some("55P03" | "57014")))
    );
    ddl.rollback().await?;
    assert_eq!(f.memberships().await?, 0);
    f.invites.accept(f.recipient, &token).await?;
    f.close().await
}

#[tokio::test]
async fn pending_invite_follows_role_reclassification() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (id, token) = f.create().await?;
    let pool = &f.invites.pool;
    let payload: String =
        sqlx::query_scalar("SELECT payload::text FROM outbox WHERE kind=$1 AND idempotency_key=$2")
            .bind(MAIL_KIND)
            .bind(id.to_string())
            .fetch_one(pool)
            .await?;
    assert!(!pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.manage'),($1,'admin.roles.grant')")
        .bind(f.role)
        .execute(pool)
        .await?;
    assert!(pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::AwaitingApproval
    ));
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    let second = account(pool, "approver@example.invalid").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(second.account)
        .bind(f.role)
        .execute(pool)
        .await?;
    f.invites.approve(second, id, REASON).await?;
    assert!(!pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::Send { .. }
    ));
    f.invites.accept(f.recipient, &token).await?;
    assert_eq!(f.memberships().await?, 1);
    f.close().await
}

#[tokio::test]
async fn stale_approval_blocks_delivery_and_can_be_replaced() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (id, token) = f.create().await?;
    let pool = &f.invites.pool;
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.manage'),($1,'admin.roles.grant')")
        .bind(f.role)
        .execute(pool)
        .await?;

    let original = account(pool, "original-approver@example.invalid").await?;
    let replacement = account(pool, "replacement-approver@example.invalid").await?;
    // Both approvers also hold a separate role that keeps their management
    // permissions when the original approver loses the invited support role.
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT manager.id,r.id FROM unnest($1::uuid[]) AS manager(id)
         CROSS JOIN roles r WHERE r.key='platform_admin'",
    )
    .bind([original.account, replacement.account].as_slice())
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$3),($2,$3)")
        .bind(original.account)
        .bind(replacement.account)
        .bind(f.role)
        .execute(pool)
        .await?;
    f.invites.approve(original, id, REASON).await?;
    assert!(matches!(
        f.invites.approve(replacement, id, REASON).await,
        Err(Error::Denied)
    ));

    let payload: String =
        sqlx::query_scalar("SELECT payload::text FROM outbox WHERE kind=$1 AND idempotency_key=$2")
            .bind(MAIL_KIND)
            .bind(id.to_string())
            .fetch_one(pool)
            .await?;
    assert!(!pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::Send { .. }
    ));

    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
        .bind(original.account)
        .bind(f.role)
        .execute(pool)
        .await?;
    assert!(pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::AwaitingApproval
    ));
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    assert_eq!(f.memberships().await?, 0);

    // The original 48-hour window has only one hour remaining at reapproval.
    let expiry: OffsetDateTime = sqlx::query_scalar(
        "UPDATE staff_invites SET created_at=statement_timestamp()-interval '47 hours',
         expires_at=statement_timestamp()+interval '1 hour' WHERE id=$1 RETURNING expires_at",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    sqlx::query("UPDATE outbox SET run_after=$3 WHERE kind=$1 AND idempotency_key=$2")
        .bind(MAIL_KIND)
        .bind(id.to_string())
        .bind(expiry)
        .execute(pool)
        .await?;
    let (first, second) = tokio::join!(
        f.invites.approve(replacement, id, REASON),
        f.invites.approve(replacement, id, REASON),
    );
    assert!(matches!(
        (first, second),
        (Ok(()), Err(Error::Denied)) | (Err(Error::Denied), Ok(()))
    ));

    assert!(!pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    assert!(
        matches!(delivery(pool, &f.key, &payload).await?, DeliveryDecision::Send { expires_at, .. } if expires_at == expiry)
    );
    let ready: bool = sqlx::query_scalar(
        "SELECT state='pending' AND run_after<=clock_timestamp() FROM outbox WHERE kind=$1 AND idempotency_key=$2",
    ).bind(MAIL_KIND).bind(id.to_string()).fetch_one(pool).await?;
    assert!(ready);
    f.invites.accept(f.recipient, &token).await?;
    assert_eq!(f.memberships().await?, 1);
    assert_eq!(
        f.actions(id).await?,
        [
            ("staff.invite.created".into(), f.inviter.account),
            ("staff.invite.approved".into(), original.account),
            ("staff.invite.approved".into(), replacement.account),
            ("staff.invite.accepted".into(), f.recipient.account),
        ],
    );
    f.close().await
}

#[test]
fn invitation_mail_localizes_the_actual_utc_expiry() -> TestResult {
    let expires_at = OffsetDateTime::parse(
        "2026-11-24T14:42:00+02:00",
        &time::format_description::well_known::Rfc3339,
    )?;
    let (_, en) = mail_text("en", expires_at);
    let (_, pl) = mail_text("pl", expires_at);
    assert!(en.starts_with("This invitation expires on "));
    assert!(en.contains("2026-11-24 12:42:00 UTC"));
    assert!(pl.starts_with("Zaproszenie wygasa "));
    assert!(pl.contains("24.11.2026 12:42:00 UTC"));
    assert!(!en.contains("48 hours") && !pl.contains("48 godzin"));
    Ok(())
}

#[tokio::test]
async fn disposal_clears_only_the_approver_link_and_keeps_approval_required() -> TestResult {
    approver_disposal(None).await
}

#[tokio::test]
async fn migration_clears_approver_links_left_by_older_disposals() -> TestResult {
    // The last migration before the approver repair.
    approver_disposal(Some(20261218130002)).await
}

async fn approver_disposal(previous_version: Option<i64>) -> TestResult {
    use oteryn_db::outbox::Cleanup;
    use oteryn_identity::termination::retention::Retention;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open_at(previous_version).await?;
    let pool = &f.invites.pool;
    let database_url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let worker = Retention(fixture_pool(&database_url, &f.schema).await?);
    let original = account(pool, "closing-approver@example.invalid").await?;
    let replacement = account(pool, "replacement-approver@example.invalid").await?;
    for manager in [original, replacement] {
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
            .bind(manager.account).execute(pool).await?;
    }
    let platform: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(pool)
        .await?;

    let make_invite = async |email, locale| {
        let id = if previous_version.is_some() {
            // Write the pending invitation in the format used by the previous binary.
            let id = Uuid::now_v7();
            let token = new_token()?;
            let mut tx = pool.begin().await?;
            let expires: OffsetDateTime = sqlx::query_scalar(
                "INSERT INTO staff_invites
                    (id,email,role_ids,invited_by,token_hash,locale,created_at,expires_at,
                     request_key,requires_approval)
                 VALUES ($1,$2,ARRAY[$3],$4,$5,$6,statement_timestamp(),
                         statement_timestamp()+interval '48 hours',$7,true)
                 RETURNING expires_at",
            )
            .bind(id)
            .bind(email)
            .bind(platform)
            .bind(f.inviter.account)
            .bind(token_hash(&token))
            .bind(locale)
            .bind(Uuid::now_v7())
            .fetch_one(&mut *tx)
            .await?;
            outbox::enqueue(
                &mut tx,
                MAIL_KIND,
                &json!({"invite":id,"ciphertext":f.key.seal(&token)?}).to_string(),
                &id.to_string(),
                expires,
                DELIVERY_ATTEMPT_BUDGET,
            )
            .await?;
            assert_eq!(
                sqlx::query("UPDATE staff_invites SET approved_by=$2 WHERE id=$1")
                    .bind(id)
                    .bind(original.account)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected(),
                1,
            );
            assert_eq!(
                sqlx::query(
                    "UPDATE outbox SET run_after=clock_timestamp()
                     WHERE kind=$1 AND idempotency_key=$2 AND state='pending'",
                )
                .bind(MAIL_KIND)
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?
                .rows_affected(),
                1,
            );
            record(
                &mut tx,
                original.account,
                id,
                "staff.invite.approved",
                json!({"approved_by":null}),
                json!({"approved_by":original.account,"roles":[platform],"reason":REASON}),
            )
            .await?;
            tx.commit().await?;
            id
        } else {
            let id = f
                .invites
                .create(
                    f.inviter,
                    &f.key,
                    email,
                    vec![platform],
                    locale,
                    request(Uuid::now_v7()),
                )
                .await?;
            f.invites.approve(original, id, REASON).await?;
            id
        };
        let payload: String = sqlx::query_scalar(
            "SELECT payload::text FROM outbox WHERE kind=$1 AND idempotency_key=$2",
        )
        .bind(MAIL_KIND)
        .bind(id.to_string())
        .fetch_one(pool)
        .await?;
        let DeliveryDecision::Send {
            token,
            locale: delivered,
            ..
        } = delivery(pool, &f.key, &payload).await?
        else {
            return Err("approved invite should be deliverable".into());
        };
        assert_eq!(delivered, locale);
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((id, payload, token))
    };
    let (accepted, _, accepted_token) = make_invite("recipient@example.invalid", "pl").await?;
    f.invites.accept(f.recipient, &accepted_token).await?;
    let pending_recipient = account(pool, "pending@example.invalid").await?;
    let (pending, pending_payload, pending_token) =
        make_invite("pending@example.invalid", "en").await?;

    let read_invites = || {
        sqlx::query_as::<_, (Uuid, Option<Uuid>, serde_json::Value, serde_json::Value)>(
            "SELECT i.id,i.approved_by,to_jsonb(i)-'approved_by',to_jsonb(o)
             FROM staff_invites i JOIN outbox o ON o.idempotency_key=i.id::text
             WHERE i.id=ANY($1) AND o.kind=$2 ORDER BY i.id",
        )
        .bind(vec![accepted, pending])
        .bind(MAIL_KIND)
        .fetch_all(pool)
    };
    let before = read_invites().await?;
    assert_eq!(before.len(), 2);
    assert!(before.iter().all(|row| row.1 == Some(original.account)));

    // Move the closure clock forward independently of the pending link
    // so the test can exercise live redemption after disposal.
    let closure: Uuid = sqlx::query_scalar(
        "WITH subject AS (
            UPDATE accounts SET status='closed' WHERE id=$1 RETURNING id
         )
         INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at)
         SELECT id,now()-interval '60 days',now()-interval '29 days',now()-interval '29 days'
         FROM subject RETURNING id",
    )
    .bind(original.account)
    .fetch_one(pool)
    .await?;
    let marker = || {
        sqlx::query_as::<_, (Option<OffsetDateTime>, Option<Uuid>)>(
            "SELECT disposed_at,disposal_audit_id FROM account_terminations WHERE id=$1",
        )
        .bind(closure)
        .fetch_one(pool)
    };
    // An older schema is processed by the disposal its worker called.
    let sweep = async || -> TestResult {
        if previous_version.is_some() {
            sqlx::query("SELECT platform_dispose_account_with_staff_invites($1,NULL)")
                .bind(closure)
                .execute(pool)
                .await?;
        } else {
            worker.clean().await?;
        }
        Ok(())
    };
    sweep().await?;
    assert_eq!(marker().await?, (None, None));
    assert_eq!(read_invites().await?, before);

    sqlx::query(
        "UPDATE account_terminations SET finalized_at=now()-interval '31 days' WHERE id=$1",
    )
    .bind(closure)
    .execute(pool)
    .await?;
    if previous_version.is_none() {
        let mut locked = pool.begin().await?;
        sqlx::query("SELECT id FROM staff_invites WHERE id=$1 FOR UPDATE")
            .bind(pending)
            .execute(&mut *locked)
            .await?;
        assert!(matches!(
            worker.run(100).await,
            Err(oteryn_identity::termination::Error::Database(sqlx::Error::Database(error)))
                if error.code().as_deref() == Some("55P03")
        ));
        assert_eq!(marker().await?, (None, None));
        assert_eq!(read_invites().await?, before);
        locked.rollback().await?;
    }
    sweep().await?;
    worker.0.close().await;
    let disposed = marker().await?;
    assert!(disposed.0.is_some() && disposed.1.is_some());
    if previous_version.is_some() {
        assert_eq!(read_invites().await?, before);
        oteryn_db::migrate(pool).await?;
    }

    let mut detached = before;
    for row in &mut detached {
        row.1 = None;
        if previous_version.is_some() {
            row.2["legacy_recipient_verified"] = serde_json::Value::Bool(false);
            row.2["request_proof"] = serde_json::Value::Null;
            row.3["mail_attempts_credited"] = json!(0);
            row.3["mail_delivery_attempt"] = serde_json::Value::Null;
            row.3["mail_wake_attempt"] = serde_json::Value::Null;
        }
    }
    let actual = read_invites().await?;
    assert!(
        actual.iter().all(|row| row.1.is_none()),
        "disposal left a closed approver linked to a surviving invite"
    );
    assert_eq!(actual, detached);
    assert_eq!(marker().await?, disposed);
    let listing = pending_for(pool, f.inviter.account, None).await?;
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].id, pending);
    assert!(listing[0].awaiting_approval);
    check_approval_views(&f, pending, &pending_token, replacement.account).await?;
    assert!(matches!(
        delivery(pool, &f.key, &pending_payload).await?,
        DeliveryDecision::AwaitingApproval
    ));
    assert!(matches!(
        f.invites.accept(pending_recipient, &pending_token).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        f.invites.approve(f.inviter, pending, REASON).await,
        Err(Error::Denied)
    ));
    f.invites.approve(replacement, pending, REASON).await?;
    let restarted = Retention(fixture_pool(&database_url, &f.schema).await?);
    restarted.clean().await?;
    restarted.0.close().await;
    assert_eq!(marker().await?, disposed);
    let mut connection = pool.acquire().await?;
    let approval = Pending::by_id(&mut connection, pending).await?;
    assert_eq!(approval.approved_by, Some(replacement.account));
    drop(connection);
    f.invites.accept(pending_recipient, &pending_token).await?;
    assert!(matches!(
        f.invites.accept(pending_recipient, &pending_token).await,
        Err(Error::Denied)
    ));
    f.close().await
}

async fn check_approval_views(
    f: &Fixture,
    invite: Uuid,
    token: &str,
    approver: Uuid,
) -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use std::net::SocketAddr;
    use tower::ServiceExt;

    let pool = &f.invites.pool;
    let (_, issuer_cookie) = crate::test_staff::proof_with_cookie(pool, f.inviter.account).await?;
    let (_, approver_cookie) = crate::test_staff::proof_with_cookie(pool, approver).await?;
    let app = router(pool.clone(), Some(f.key.clone())).map_err(|error| error.to_string())?;
    let enabled = std::env::var("OTERYN_ADMIN_PANEL").as_deref() == Ok("true");
    let staff_host =
        std::env::var("OTERYN_ADMIN_HOST").unwrap_or_else(|_| "staff.example.invalid".to_owned());
    for locale in ["pl", "en"] {
        let listing = format!("/admin/staff-invites?lang={locale}");
        let detail = format!("/admin/staff-invites?approval={invite}&lang={locale}");
        let recipient = format!("/{locale}/staff-invite?token={token}");
        for (path, host, cookie, message) in [
            (
                &listing,
                staff_host.as_str(),
                issuer_cookie.as_str(),
                "staff-invite-approval-link",
            ),
            (
                &detail,
                staff_host.as_str(),
                approver_cookie.as_str(),
                "staff-invite-approve",
            ),
            (
                &recipient,
                "public.example.invalid",
                "",
                "staff-invite-sign-in",
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(path.as_str())
                        .header("host", host)
                        .header("cookie", cookie)
                        .extension(ConnectInfo("127.0.0.1:12345".parse::<SocketAddr>()?))
                        .body(Body::empty())?,
                )
                .await?;
            if enabled {
                assert_eq!(response.status(), StatusCode::OK);
                let body = to_bytes(response.into_body(), 128 * 1024).await?;
                let body = std::str::from_utf8(&body)?;
                assert!(
                    body.contains(&crate::web::text(locale, message)),
                    "missing {locale} copy for {message}"
                );
            } else {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn postgres_staff_invite_recovers_interrupted_final_claim() -> TestResult {
    use oteryn_db::outbox;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let (invite, token) = f.create().await?;
    sqlx::query("UPDATE outbox SET attempts=max_attempts-1 WHERE kind=$1 AND idempotency_key=$2")
        .bind(MAIL_KIND)
        .bind(invite.to_string())
        .execute(pool)
        .await?;
    let old = outbox::claim(pool, 1, 60)
        .await?
        .pop()
        .ok_or("missing final claim")?;
    sqlx::query("UPDATE outbox SET leased_until=clock_timestamp() WHERE id=$1")
        .bind(old.id)
        .execute(pool)
        .await?;
    assert!(outbox::claim(pool, 1, 60).await?.is_empty());

    let wrong = DeliveryKey::parse(&"cd".repeat(32)).ok_or("test delivery key")?;
    assert_eq!(recover_rollback_mail(pool, &wrong).await?, 0);
    assert_eq!(recover_rollback_mail(pool, &f.key).await?, 1);
    let current = outbox::claim(pool, 1, 60)
        .await?
        .pop()
        .ok_or("missing recovered claim")?;
    assert_eq!(current.id, old.id);
    assert!(current.attempts > old.attempts);
    assert!(!outbox::finish(pool, &old, None, false).await?);
    assert!(delivery(pool, &f.key, "{}").await.is_err());
    assert!(matches!(
        delivery(pool, &wrong, &current.payload).await?,
        DeliveryDecision::KeyUnavailable
    ));
    assert!(matches!(
        delivery(pool, &f.key, &current.payload).await?,
        DeliveryDecision::Send { token: restored, .. } if restored == token
    ));
    assert!(!outbox::start_invitation_delivery(pool, &old).await?);
    assert!(outbox::start_invitation_delivery(pool, &current).await?);
    sqlx::query("UPDATE outbox SET leased_until=clock_timestamp() WHERE id=$1")
        .bind(current.id)
        .execute(pool)
        .await?;
    assert!(outbox::claim(pool, 1, 60).await?.is_empty());
    assert_eq!(recover_rollback_mail(pool, &f.key).await?, 0);
    f.close().await
}

#[tokio::test]
async fn approval_keeps_recovered_mail_due_in_both_deferral_orders() -> TestResult {
    use oteryn_db::outbox;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let approver = account(pool, "approver@example.invalid").await?;
    let platform: Uuid = sqlx::query_scalar(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='platform_admin' RETURNING role_id",
    )
    .bind(approver.account)
    .fetch_one(pool)
    .await?;

    for approval_first in [true, false] {
        let id = f
            .invites
            .create(
                f.inviter,
                &f.key,
                "recipient@example.invalid",
                vec![platform],
                "pl",
                request(Uuid::now_v7()),
            )
            .await?;
        sqlx::query("UPDATE staff_invites SET expires_at=clock_timestamp()+interval '40 seconds' WHERE id=$1")
            .bind(id).execute(pool).await?;
        sqlx::query(
            "UPDATE outbox SET run_after=clock_timestamp() WHERE idempotency_key=$1 AND kind=$2",
        )
        .bind(id.to_string())
        .bind(MAIL_KIND)
        .execute(pool)
        .await?;
        let old = outbox::claim(pool, 1, 60)
            .await?
            .pop()
            .ok_or("missing rollback claim")?;
        assert!(
            outbox::finish(
                pool,
                &old,
                Some("unknown job kind: email.staff-invite"),
                true
            )
            .await?
        );
        assert_eq!(recover_rollback_mail(pool, &f.key).await?, 1);
        let waiting = outbox::claim(pool, 1, 60)
            .await?
            .pop()
            .ok_or("missing waiting claim")?;
        assert!(matches!(
            delivery(pool, &f.key, &waiting.payload).await?,
            DeliveryDecision::AwaitingApproval
        ));
        assert!(matches!(
            f.invites.approve(f.inviter, id, REASON).await,
            Err(Error::Denied)
        ));
        assert!(matches!(
            f.invites.approve(approver, id, "").await,
            Err(Error::InvalidInput)
        ));
        if approval_first {
            f.invites.approve(approver, id, REASON).await?;
        }
        assert!(outbox::defer_invitation(pool, &waiting).await?);
        if !approval_first {
            assert!(outbox::claim(pool, 1, 60).await?.is_empty());
            f.invites.approve(approver, id, REASON).await?;
        }
        let ready = outbox::claim(pool, 1, 60)
            .await?
            .pop()
            .ok_or("approval lost the mail wake-up")?;
        assert!(ready.attempts > waiting.attempts);
        assert!(!outbox::finish(pool, &waiting, None, false).await?);
        assert!(matches!(delivery(pool, &f.key, &ready.payload).await?,
            DeliveryDecision::Send { locale, .. } if locale == "pl"));
        assert!(outbox::start_invitation_delivery(pool, &ready).await?);
        assert!(outbox::finish(pool, &ready, None, false).await?);
        assert_eq!(
            f.actions(id).await?,
            [
                ("staff.invite.created".into(), f.inviter.account),
                ("staff.invite.approved".into(), approver.account),
            ]
        );
    }
    f.close().await
}
