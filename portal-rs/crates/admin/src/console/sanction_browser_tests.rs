use super::*;
use crate::{
    console::access::{self, Flags, StoredMetadata},
    web::{PanelConfig, PortalIdentity},
};
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Method, Request},
};
use oteryn_identity::credentials;
use oteryn_web::session::COOKIE_NAME;
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use tower::ServiceExt;

const STAFF: &str = "staff.example.test";
const PUBLIC: &str = "public.example.test";
const CONFIRM: &str = "/admin/console/sanction-confirmation";
const PASSWORD: &str = "test staff password";

fn child(test: &str, enabled: bool) -> Result<bool, Box<dyn std::error::Error>> {
    const CHILD: &str = "SANCTION_REVIEW_BROWSER_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return Ok(true);
    }
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([test, "--nocapture"])
        .env(CHILD, "1")
        .env("OTERYN_ACCOUNT_CREDENTIALS", enabled.to_string())
        .status()?;
    assert!(status.success());
    Ok(false)
}

fn app(pool: &PgPool, console: bool, panel: bool) -> Router {
    let flags = Flags { console };
    let identity = PortalIdentity::configured_from(pool.clone(), &|name| {
        (name == "OTERYN_MFA_KEY").then(|| "07".repeat(32))
    });
    access::router(
        pool.clone(),
        flags,
        PanelConfig {
            admin_panel: panel,
            host: STAFF.to_owned(),
        },
        identity.clone(),
        identity.clone(),
        StoredMetadata::new(
            pool.clone(),
            flags,
            identity,
            crate::control::Config::from_env(),
        ),
    )
}

async fn request(
    app: &Router,
    method: Method,
    host: &str,
    origin: &str,
    path: &str,
    cookie: &str,
    fields: &[(&str, &str)],
) -> TestResult<Response> {
    Ok(app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, host)
                .header(header::ORIGIN, format!("https://{origin}"))
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1234))))
                .body(Body::from(serde_urlencoded::to_string(fields)?))?,
        )
        .await?)
}

async fn get(app: &Router, path: &str, cookie: &str) -> TestResult<Response> {
    request(app, Method::GET, STAFF, STAFF, path, cookie, &[]).await
}

async fn post(
    app: &Router,
    path: &str,
    cookie: &str,
    fields: &[(&str, &str)],
) -> TestResult<Response> {
    request(app, Method::POST, STAFF, STAFF, path, cookie, fields).await
}

async fn html(response: Response, status: StatusCode) -> TestResult<String> {
    assert_eq!(response.status(), status);
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 128 * 1024).await?.to_vec(),
    )?)
}

fn csrf(html: &str) -> TestResult<&str> {
    html.split_once("name=\"_csrf\" value=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(value, _)| value)
        .ok_or_else(|| "missing CSRF field".into())
}

fn confirmation_link(html: &str, lang: &str) -> TestResult<String> {
    let text = tr(lang, "sanctions-confirm");
    html.split_once(&format!("\">{text}</a>"))
        .and_then(|(link, _)| link.rsplit_once("href=\""))
        .map(|(_, url)| url.replace("&amp;", "&").replace("&#38;", "&"))
        .ok_or_else(|| "missing confirmation link".into())
}

fn cookie_from(response: &Response) -> TestResult<&str> {
    response.headers()[header::SET_COOKIE]
        .to_str()?
        .split_once(';')
        .map(|(cookie, _)| cookie)
        .ok_or_else(|| "missing rotated session cookie".into())
}

fn token(cookie: &str) -> TestResult<&str> {
    cookie
        .split_once('=')
        .map(|(_, value)| value)
        .ok_or_else(|| "missing session token".into())
}

fn session_hash(cookie: &str) -> TestResult<Vec<u8>> {
    Ok(Sha256::digest(token(cookie)?).to_vec())
}

async fn session(pool: &PgPool, actor: Uuid, mfa: bool) -> TestResult<String> {
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    let cookie = format!("{COOKIE_NAME}={token}");
    let grant = mfa.then(|| format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple()));
    if let Some(grant) = grant.as_ref() {
        let grant_hash: [u8; 32] = Sha256::digest(grant.as_bytes()).into();
        sqlx::query(
            "INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
             SELECT $2,a.id,m.generation,sha256(convert_to(a.password_hash,'UTF8')),'grant',clock_timestamp()+interval '1 hour'
             FROM accounts a JOIN account_mfa_totp m ON m.account_id=a.id WHERE a.id=$1",
        )
        .bind(actor)
        .bind(grant_hash.as_slice())
        .execute(pool)
        .await?;
    }
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,data,authorization_generation)
         SELECT $2,id,'review-browser-test',$3,clock_timestamp()+interval '1 hour',clock_timestamp()+interval '1 hour',
           jsonb_build_object('mfa_grant',$4::text),native_security_generation FROM accounts WHERE id=$1",
    )
    .bind(actor)
    .bind(session_hash(&cookie)?)
    .bind(token)
    .bind(grant)
    .execute(pool)
    .await?;
    Ok(cookie)
}

async fn reviewer(pool: &PgPool, role: &str) -> TestResult<Uuid> {
    let actor = account(pool).await?;
    let hash = oteryn_identity::password::hash(PASSWORD)?;
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(actor)
        .bind(hash)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
        .bind(actor)
        .bind([0_u8; 32].as_slice())
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
    )
    .bind(actor)
    .bind(role)
    .execute(pool)
    .await?;
    Ok(actor)
}

async fn case(pool: &PgPool, actor: Uuid) -> Result<(Uuid, Uuid), sqlx::Error> {
    let subject = account(pool).await?;
    let target: Uuid = sqlx::query_scalar(
        "WITH w AS (INSERT INTO world_status(id,name) VALUES(uuidv7(),'Review world') RETURNING id)
         INSERT INTO admin_sanction_review_targets(world_id,account_id,character_id)
         SELECT id,$1,uuidv7() FROM w RETURNING id",
    )
    .bind(subject)
    .fetch_one(pool)
    .await?;
    let report = sqlx::query_scalar(
        "INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
         VALUES($1,uuidv7(),'player','conduct',($1::uuid)::text) RETURNING id",
    ).bind(subject).fetch_one(pool).await?;
    grant(pool, actor, target).await?;
    Ok((target, report))
}

async fn grant(pool: &PgPool, actor: Uuid, target: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO admin_sanction_review_grants(staff_id,target_id) VALUES($1,$2)")
        .bind(actor)
        .bind(target)
        .execute(pool)
        .await?;
    Ok(())
}

async fn confirmations(pool: &PgPool, actor: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed'",
    ).bind(actor).fetch_one(pool).await
}

#[tokio::test]
async fn postgres_staff_list_confirmation_rotates_one_session_and_allows_proposal() -> TestResult {
    if child(
        "postgres_staff_list_confirmation_rotates_one_session_and_allows_proposal",
        true,
    )? {
        with_review_database(list_confirmation).await?;
    }
    Ok(())
}

async fn list_confirmation(pool: &PgPool) -> TestResult {
    let actor = reviewer(pool, "game_master_senior").await?;
    let original = session(pool, actor, true).await?;
    let other = session(pool, actor, true).await?;
    let session_id: Uuid =
        sqlx::query_scalar("SELECT session_id FROM web_sessions WHERE id_hash=$1")
            .bind(session_hash(&original)?)
            .fetch_one(pool)
            .await?;
    let (target, report) = case(pool, actor).await?;
    let reviewer_app = app(pool, true, true);
    let players = html(
        get(&reviewer_app, "/admin/console/players?lang=pl", &original).await?,
        StatusCode::OK,
    )
    .await?;
    assert!(players.contains(&format!("href=\"{PATH}?lang=pl\"")));
    let cursor = Uuid::now_v7();
    let list = format!("{PATH}?lang=pl&before={cursor}");
    let page = html(get(&reviewer_app, &list, &original).await?, StatusCode::OK).await?;
    assert!(!page.contains("id=\"review-target\""));
    let link = confirmation_link(&page, "pl")?;
    let form = html(get(&reviewer_app, &link, &original).await?, StatusCode::OK).await?;
    assert!(form.contains("<html lang=\"pl\">"));
    assert!(form.contains(&tr("pl", "sanctions-current-password")));
    let fields = [("_csrf", csrf(&form)?), ("current_password", PASSWORD)];
    let wrong = [
        ("_csrf", csrf(&form)?),
        ("current_password", "wrong password"),
    ];
    let refused = html(
        post(&reviewer_app, &link, &original, &wrong).await?,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await?;
    assert!(refused.contains(&tr("pl", "sanctions-confirm-refused")));
    assert_eq!(confirmations(pool, actor).await?, 0);

    assert_eq!(link, format!("{CONFIRM}?lang=pl&before={cursor}"));
    assert_eq!(
        request(
            &reviewer_app,
            Method::POST,
            STAFF,
            PUBLIC,
            &link,
            &original,
            &fields
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    let bad_token = [("_csrf", "invalid"), ("current_password", PASSWORD)];
    assert_eq!(
        post(&reviewer_app, &link, &original, &bad_token)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let bad_query = format!("{link}&return_to=https%3A%2F%2Fexample.invalid");
    assert_eq!(
        get(&reviewer_app, &bad_query, &original).await?.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(&reviewer_app, &bad_query, &original, &fields)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    // Fail after inserting the event to prove both writes roll back together.
    sqlx::query(
        "ALTER TABLE web_sessions ADD CONSTRAINT test_refuse_session_confirmation CHECK (sudo_until IS NULL)",
    ).execute(pool).await?;
    assert_eq!(
        post(&reviewer_app, &link, &original, &fields)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(confirmations(pool, actor).await?, 0);
    sqlx::query("ALTER TABLE web_sessions DROP CONSTRAINT test_refuse_session_confirmation")
        .execute(pool)
        .await?;

    // Two independently composed request handlers race with the same old cookie.
    let next_app = app(pool, true, true);
    let (first, second) = tokio::join!(
        post(&reviewer_app, &link, &original, &fields),
        post(&next_app, &link, &original, &fields),
    );
    let (first, second) = (first?, second?);
    let (success, stale) = if first.status() == StatusCode::SEE_OTHER {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(success.status(), StatusCode::SEE_OTHER);
    assert_eq!(success.headers()[header::LOCATION], list);
    assert_eq!(stale.status(), StatusCode::FORBIDDEN);
    let cookie = cookie_from(&success)?;
    assert_ne!(cookie, original);
    assert_eq!(confirmations(pool, actor).await?, 1);
    let rotated_id: Uuid =
        sqlx::query_scalar("SELECT session_id FROM web_sessions WHERE id_hash=$1")
            .bind(session_hash(cookie)?)
            .fetch_one(pool)
            .await?;
    assert_eq!(rotated_id, session_id);
    assert_eq!(
        credentials::sudo_account(pool, &session_hash(cookie)?).await?,
        Some(actor)
    );
    assert_eq!(
        credentials::sudo_account(pool, &session_hash(&other)?).await?,
        None
    );
    assert_eq!(
        post(&next_app, &link, &original, &fields).await?.status(),
        StatusCode::FORBIDDEN
    );

    drop(reviewer_app);
    drop(next_app);
    let next_app = app(pool, true, true);
    let page = html(get(&next_app, &list, cookie).await?, StatusCode::OK).await?;
    let second_page = html(get(&next_app, &list, &other).await?, StatusCode::OK).await?;
    assert_eq!(confirmation_link(&second_page, "pl")?, link);
    let target = target.to_string();
    let report = report.to_string();
    let propose = |token| {
        [
            ("_csrf", token),
            ("lang", "pl"),
            ("target", target.as_str()),
            ("report", report.as_str()),
            ("kind", "ban"),
            ("reason", "conduct"),
            ("expires", ""),
        ]
    };
    let other_token: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
            .bind(session_hash(&other)?)
            .fetch_one(pool)
            .await?;
    assert_eq!(
        post(&next_app, PATH, &other, &propose(&other_token))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_ne!(csrf(&page)?, csrf(&form)?);
    let proposal = post(&next_app, PATH, cookie, &propose(csrf(&page)?)).await?;
    assert_eq!(proposal.status(), StatusCode::SEE_OTHER);
    let detail = proposal.headers()[header::LOCATION].to_str()?;
    let id = Uuid::parse_str(detail.split_once("&id=").ok_or("missing review ID")?.1)?;
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>(
            "SELECT requested_by FROM admin_sanction_reviews WHERE id=$1"
        )
        .bind(id)
        .fetch_one(pool)
        .await?,
        actor
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT action FROM audit_log WHERE target=$1")
            .bind(id.to_string())
            .fetch_one(pool)
            .await?,
        "sanctions.apply_review_requested"
    );
    assert_eq!(
        post(&next_app, PATH, cookie, &propose(csrf(&page)?))
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    Ok(())
}

#[tokio::test]
async fn postgres_staff_detail_confirmation_preserves_review_and_enforces_role_and_expiry()
-> TestResult {
    if child(
        "postgres_staff_detail_confirmation_preserves_review_and_enforces_role_and_expiry",
        true,
    )? {
        with_review_database(detail_confirmation).await?;
    }
    Ok(())
}

async fn detail_confirmation(pool: &PgPool) -> TestResult {
    let proposer = reviewer(pool, "game_master_senior").await?;
    let actor = reviewer(pool, "game_master_senior").await?;
    let viewer = reviewer(pool, "game_viewer").await?;
    let support = reviewer(pool, "game_support").await?;
    let (target, report) = case(pool, proposer).await?;
    let review: Uuid = sqlx::query_scalar(
        "INSERT INTO admin_sanction_reviews(target_id,report_id,kind,reason,requested_by,created_at)
         VALUES($1,$2,'ban','conduct',$3,clock_timestamp()-interval '10 minutes') RETURNING id",
    ).bind(target).bind(report).bind(proposer).fetch_one(pool).await?;
    let original = session(pool, actor, true).await?;
    let no_mfa = session(pool, actor, false).await?;
    let staff_app = app(pool, true, true);
    let detail = review_url("en", review);
    let intended = format!("{CONFIRM}?lang=en&id={review}");
    grant(pool, actor, target).await?;
    let page = html(get(&staff_app, &detail, &original).await?, StatusCode::OK).await?;
    let link = confirmation_link(&page, "en")?;
    let page = html(get(&staff_app, &link, &original).await?, StatusCode::OK).await?;
    sqlx::query("DELETE FROM admin_sanction_review_grants WHERE staff_id=$1 AND target_id=$2")
        .bind(actor)
        .bind(target)
        .execute(pool)
        .await?;
    let proposer_session = session(pool, proposer, true).await?;
    let own_request = html(
        get(&staff_app, &detail, &proposer_session).await?,
        StatusCode::OK,
    )
    .await?;
    assert!(!own_request.contains(&tr("en", "sanctions-confirm")));
    assert_eq!(
        get(&staff_app, &intended, &original).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&staff_app, &detail, &original).await?.status(),
        StatusCode::FORBIDDEN
    );
    let out_of_scope = [("_csrf", token(&original)?), ("current_password", PASSWORD)];
    assert_eq!(
        post(&staff_app, &intended, &original, &out_of_scope)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    for restricted in [viewer, support] {
        grant(pool, restricted, target).await?;
        let cookie = session(pool, restricted, true).await?;
        let page = html(get(&staff_app, &detail, &cookie).await?, StatusCode::OK).await?;
        assert!(!page.contains(&tr("en", "sanctions-confirm")));
        assert_eq!(
            get(&staff_app, &intended, &cookie).await?.status(),
            StatusCode::FORBIDDEN
        );
        let token = token(&cookie)?;
        let fields = [("_csrf", token), ("current_password", PASSWORD)];
        assert_eq!(
            post(&staff_app, &intended, &cookie, &fields)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(confirmations(pool, restricted).await?, 0);
    }
    grant(pool, actor, target).await?;
    assert!(page.contains("<html lang=\"en\">"));
    assert_eq!(link, intended);
    assert_eq!(
        get(&staff_app, &link, &no_mfa).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(
            &staff_app,
            Method::GET,
            PUBLIC,
            PUBLIC,
            &link,
            &original,
            &[]
        )
        .await?
        .status(),
        StatusCode::NOT_FOUND
    );

    let advance = format!("{PATH}/{review}");
    let approve = |token| {
        [
            ("_csrf", token),
            ("lang", "en"),
            ("revision", "1"),
            ("action", "approve"),
        ]
    };
    assert_eq!(
        post(&staff_app, &advance, &original, &approve(csrf(&page)?))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let fields = [("_csrf", csrf(&page)?), ("current_password", PASSWORD)];
    for disabled in [app(pool, false, true), app(pool, true, false)] {
        assert_eq!(
            get(&disabled, &link, &original).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            post(&disabled, &link, &original, &fields).await?.status(),
            StatusCode::NOT_FOUND
        );
    }
    let no_mfa_fields = [("_csrf", token(&no_mfa)?), ("current_password", PASSWORD)];
    assert_eq!(
        post(&staff_app, &link, &no_mfa, &no_mfa_fields)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let confirmed = post(&staff_app, &link, &original, &fields).await?;
    assert_eq!(confirmed.status(), StatusCode::SEE_OTHER);
    assert_eq!(confirmed.headers()[header::LOCATION], detail);
    let cookie = cookie_from(&confirmed)?;

    // Keep general sudo live while the narrower five-minute review window expires.
    sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '9 minutes' WHERE id_hash=$1")
        .bind(session_hash(cookie)?).execute(pool).await?;
    let expired = html(get(&staff_app, &detail, cookie).await?, StatusCode::OK).await?;
    assert_eq!(confirmation_link(&expired, "en")?, link);
    assert!(!expired.contains("value=\"approve\""));
    let retry = html(get(&staff_app, &link, cookie).await?, StatusCode::OK).await?;
    assert_eq!(
        post(&staff_app, &advance, cookie, &approve(csrf(&retry)?))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let confirmed = post(
        &staff_app,
        &link,
        cookie,
        &[("_csrf", csrf(&retry)?), ("current_password", PASSWORD)],
    )
    .await?;
    assert_eq!(confirmed.status(), StatusCode::SEE_OTHER);
    let cookie = cookie_from(&confirmed)?;
    let page = html(get(&staff_app, &detail, cookie).await?, StatusCode::OK).await?;
    assert!(page.contains("value=\"approve\""));
    assert_eq!(
        post(&staff_app, &advance, cookie, &approve(csrf(&page)?))
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(&staff_app, &advance, cookie, &approve(csrf(&page)?))
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>(
            "SELECT apply_approved_by FROM admin_sanction_reviews WHERE id=$1"
        )
        .bind(review)
        .fetch_one(pool)
        .await?,
        actor
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT action FROM audit_log WHERE target=$1")
            .bind(review.to_string())
            .fetch_one(pool)
            .await?,
        "sanctions.apply_review_approved"
    );
    let list = html(
        get(&staff_app, &format!("{PATH}?lang=en"), cookie).await?,
        StatusCode::OK,
    )
    .await?;
    assert!(list.contains(&tr("en", "sanctions-apply-approved")));
    let other_detail = html(
        get(&staff_app, &detail, &proposer_session).await?,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(confirmation_link(&other_detail, "en")?, link);
    assert!(!other_detail.contains("value=\"lift\""));
    let approved_detail = html(get(&staff_app, &detail, cookie).await?, StatusCode::OK).await?;
    assert!(approved_detail.contains("value=\"lift\""));
    let lift = [
        ("_csrf", csrf(&approved_detail)?),
        ("lang", "en"),
        ("revision", "2"),
        ("action", "lift"),
        ("reason", "review"),
    ];
    assert_eq!(
        post(&staff_app, &advance, cookie, &lift).await?.status(),
        StatusCode::SEE_OTHER
    );
    let form = html(
        get(&staff_app, &link, &proposer_session).await?,
        StatusCode::OK,
    )
    .await?;
    let fields = [("_csrf", csrf(&form)?), ("current_password", PASSWORD)];
    let confirmation = post(&staff_app, &link, &proposer_session, &fields).await?;
    assert_eq!(confirmation.status(), StatusCode::SEE_OTHER);
    let cookie = cookie_from(&confirmation)?;
    let pending = html(get(&staff_app, &detail, cookie).await?, StatusCode::OK).await?;
    let approve_lift = [
        ("_csrf", csrf(&pending)?),
        ("lang", "en"),
        ("revision", "3"),
        ("action", "approve"),
    ];
    assert_eq!(
        post(&staff_app, &advance, cookie, &approve_lift)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let (requested, approved): (Uuid, Uuid) = sqlx::query_as(
        "SELECT lift_requested_by,lift_approved_by FROM admin_sanction_reviews WHERE id=$1",
    )
    .bind(review)
    .fetch_one(pool)
    .await?;
    assert_eq!((requested, approved), (actor, proposer));
    let detail = html(get(&staff_app, &detail, cookie).await?, StatusCode::OK).await?;
    assert!(detail.contains(&tr("en", "sanctions-lift-approved")));
    Ok(())
}

#[tokio::test]
async fn postgres_staff_confirmation_is_hidden_and_unreachable_with_flags_off() -> TestResult {
    if child(
        "postgres_staff_confirmation_is_hidden_and_unreachable_with_flags_off",
        false,
    )? {
        with_review_database(flags_off).await?;
    }
    Ok(())
}

async fn flags_off(pool: &PgPool) -> TestResult {
    let actor = reviewer(pool, "game_master_senior").await?;
    let cookie = session(pool, actor, true).await?;
    case(pool, actor).await?;
    for lang in ["pl", "en"] {
        let players_path = format!("/admin/console/players?lang={lang}");
        let reviews_path = format!("{PATH}?lang={lang}");
        let confirmation_path = format!("{CONFIRM}?lang={lang}");
        let token = token(&cookie)?;
        let fields = [("_csrf", token), ("current_password", PASSWORD)];
        for (console, panel) in [(true, true), (false, true), (true, false)] {
            let app = app(pool, console, panel);
            assert_eq!(
                get(&app, &confirmation_path, &cookie).await?.status(),
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                post(&app, &confirmation_path, &cookie, &fields)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
            let players = get(&app, &players_path, &cookie).await?;
            match (console, panel) {
                (true, true) => {
                    let players = html(players, StatusCode::OK).await?;
                    assert!(players.contains(&reviews_path));
                }
                (false, true) => assert_eq!(players.status(), StatusCode::FORBIDDEN),
                (_, false) => assert_eq!(players.status(), StatusCode::NOT_FOUND),
            }
            let reviews = get(&app, &reviews_path, &cookie).await?;
            if console && panel {
                let page = html(reviews, StatusCode::OK).await?;
                assert!(!page.contains(&tr(lang, "sanctions-confirm")));
            } else {
                assert_eq!(reviews.status(), StatusCode::NOT_FOUND);
            }
        }
    }
    assert_eq!(confirmations(pool, actor).await?, 0);
    Ok(())
}
