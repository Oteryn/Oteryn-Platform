use super::*;
use crate::auth_test_database as database;
use axum::{body::Body, extract::ConnectInfo, http::Request};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

#[tokio::test]
async fn audit02_resend_locales_share_source_budget_and_cooldown()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let id:oteryn_identity::AccountId=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale) VALUES('resend-budget@example.test','unused','en') RETURNING id").fetch_one(&db.pool).await?;
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES($1,$2,'audit',$3,now()+interval '1 hour',now()+interval '1 day')").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&db.pool).await?;
    let app = crate::router(
        AppState {
            db: db.pool.clone(),
        },
        "static",
    )
    .layer(Extension(ConnectInfo(
        "192.0.2.80:1234".parse::<std::net::SocketAddr>()?,
    )));
    for n in 0..7 {
        let response = app
            .clone()
            .oneshot(
                Request::post(if n % 2 == 0 {
                    "/en/verify-email/resend"
                } else {
                    "/pl/verify-email/resend"
                })
                .header("cookie", format!("{}={raw}", crate::session::COOKIE_NAME))
                .header("x-csrf-token", &csrf)
                .body(Body::empty())?,
            )
            .await?;
        assert_eq!(
            response.status(),
            if n < 5 {
                StatusCode::SEE_OTHER
            } else {
                StatusCode::TOO_MANY_REQUESTS
            }
        );
        if n >= 5 {
            assert!(response.headers().contains_key("retry-after"));
        }
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM account_email_tokens WHERE account_id=$1"
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE kind='email.verify'")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    db.close().await
}

#[tokio::test]
async fn verification_preserves_unrelated_session_and_logs_out_own_account()
-> Result<(), Box<dyn std::error::Error>> {
    verify_session_ownership(false).await
}

#[tokio::test]
async fn verification_preserves_concurrent_sign_in_cookie() -> Result<(), Box<dyn std::error::Error>>
{
    verify_session_ownership(true).await
}

async fn verify_session_ownership(rotated: bool) -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let a: oteryn_identity::AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale) VALUES('verify-a@example.test','unused','en') RETURNING id").fetch_one(&db.pool).await?;
    let b: oteryn_identity::AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale) VALUES('verify-b@example.test','unused','en') RETURNING id").fetch_one(&db.pool).await?;
    let raw = "c".repeat(64);
    let hash = Sha256::digest(raw.as_bytes()).to_vec();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES($1,$2,'regression',repeat('d',64),now()+interval '1 hour',now()+interval '1 day')").bind(&hash).bind((!rotated).then_some(a)).execute(&db.pool).await?;
    let app = crate::router(
        AppState {
            db: db.pool.clone(),
        },
        "static",
    )
    .layer(Extension(ConnectInfo(
        "192.0.2.81:1234".parse::<std::net::SocketAddr>()?,
    )));
    if rotated {
        // Model the committed state of a concurrent rotation at the verification boundary.
        sqlx::query(
            "CREATE FUNCTION rotate_fixture() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                UPDATE web_sessions SET id_hash=decode(repeat('12',32),'hex'),
                    account_id=(SELECT id FROM accounts WHERE id<>NEW.id),
                    sudo_until=now()+interval '1 minute';
                RETURN NEW;
            END $$",
        )
        .execute(&db.pool)
        .await?;
        sqlx::query("CREATE TRIGGER rotate_fixture AFTER UPDATE OF email_verified_at ON accounts FOR EACH ROW EXECUTE FUNCTION rotate_fixture()").execute(&db.pool).await?;
    }
    for (id, token) in [(b, "e".repeat(64)), (a, "f".repeat(64))] {
        sqlx::query("INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at) VALUES($1,$2,'verify_email',now()+interval '1 hour')").bind(id).bind(verify::token_hash(&token)).execute(&db.pool).await?;
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("/en/verify-email?token={token}"))
                    .header("x-csrf-token", "d".repeat(64))
                    .header("cookie", format!("{}={raw}", crate::session::COOKIE_NAME))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        if rotated {
            let alive: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM web_sessions WHERE account_id=$1 AND sudo_until>now())",
            )
            .bind(a)
            .fetch_one(&db.pool)
            .await?;
            assert!(
                alive,
                "verification must preserve the rotated unrelated session"
            );
            assert!(!response.headers().contains_key("set-cookie"));
            break;
        }
        let verified: bool = sqlx::query_scalar(
            "SELECT email_verified_at IS NOT NULL AND status='active' FROM accounts WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        assert!(verified);
        let survives: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE id_hash=$1 AND account_id=$2)",
        )
        .bind(&hash)
        .bind(a)
        .fetch_one(&db.pool)
        .await?;
        if id == b {
            assert!(
                survives,
                "unrelated account A session must survive verification of B"
            );
            assert!(!response.headers().contains_key("set-cookie"));
        } else {
            assert!(!survives, "own verification must revoke the old session");
            assert!(response.headers().contains_key("set-cookie"));
        }
    }
    db.close().await
}

#[tokio::test]
async fn r7_anonymous_resend() -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    sqlx::query("INSERT INTO accounts(email,password_hash,locale) VALUES('resend-budget@example.test','unused','en')").execute(&db.pool).await?;
    let app = crate::router(
        AppState {
            db: db.pool.clone(),
        },
        "static",
    )
    .layer(Extension(ConnectInfo(
        "192.0.2.80:1234".parse::<std::net::SocketAddr>()?,
    )));
    let form = app
        .clone()
        .oneshot(Request::get("/en/verify-email/resend").body(Body::empty())?)
        .await?;
    let cookie = form.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing session cookie")?
        .to_owned();
    let body = axum::body::to_bytes(form.into_body(), 65536).await?;
    let html = std::str::from_utf8(&body)?;
    assert!(html.contains("name=\"email\""));
    let csrf = html
        .split_once("name=\"_csrf\" value=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing resend form CSRF token")?
        .0;

    for (attempt, email) in ["absent@example.test", "resend-budget@example.test"]
        .into_iter()
        .cycle()
        .take(6)
        .enumerate()
    {
        let response = app
            .clone()
            .oneshot(
                Request::post("/en/verify-email/resend")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("email={email}&_csrf={csrf}")))?,
            )
            .await?;
        if attempt == 5 {
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            break;
        }
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], "/en/register/check-inbox");
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE kind='email.verify'")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    db.close().await
}

const CORRECTION_FEATURE: &str = "pending-signup-email-correction";

fn correction_app(
    db: &database::Database,
    enabled: bool,
) -> Result<Router, std::net::AddrParseError> {
    let flags: oteryn_identity::consents::FeatureFlags = if enabled {
        [CORRECTION_FEATURE.to_owned()].into()
    } else {
        Default::default()
    };
    Ok(crate::router(
        AppState {
            db: db.pool.clone(),
        },
        "static",
    )
    .layer(Extension(flags))
    .layer(Extension(ConnectInfo(
        "192.0.2.82:1234".parse::<std::net::SocketAddr>()?,
    ))))
}

async fn correction_form(app: &Router) -> Result<(String, String), Box<dyn std::error::Error>> {
    let (cookie, csrf, _) = verification_form(app, "/en/verify-email/correct").await?;
    Ok((cookie, csrf))
}

async fn verification_form(
    app: &Router,
    path: &str,
) -> Result<(String, String, String), Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(Request::get(path).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing session cookie")?
        .to_owned();
    let body = axum::body::to_bytes(response.into_body(), 65536).await?;
    let html = String::from_utf8(body.to_vec())?;
    let csrf = html
        .split_once("name=\"_csrf\" value=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing correction form CSRF token")?
        .0
        .to_owned();
    Ok((cookie, csrf, html))
}

fn correction_request(
    locale: &str,
    cookie: &str,
    csrf: &str,
    email: &str,
    new_email: &str,
    password: &str,
) -> Result<Request<Body>, Box<dyn std::error::Error>> {
    send_correction(
        &format!("/{locale}/verify-email/correct"),
        cookie,
        csrf,
        email,
        new_email,
        password,
    )
}

fn send_correction(
    path: &str,
    cookie: &str,
    csrf: &str,
    email: &str,
    new_email: &str,
    password: &str,
) -> Result<Request<Body>, Box<dyn std::error::Error>> {
    let body = serde_urlencoded::to_string([
        ("_csrf", csrf),
        ("email", email),
        ("new_email", new_email),
        ("password", password),
    ])?;
    Ok(Request::post(path)
        .header("cookie", cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))?)
}

async fn latest_verification_token(
    db: &database::Database,
    id: oteryn_identity::AccountId,
) -> Result<String, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT o.payload->>'token' FROM outbox o JOIN account_email_tokens t
         ON t.token_hash=sha256(convert_to(o.payload->>'token','UTF8'))
         WHERE o.kind='email.verify' AND t.account_id=$1 AND t.used_at IS NULL",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await
}

#[tokio::test]
async fn pending_signup_email_correction_replaces_the_link()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_identity::accounts::Accounts;

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let password = "A pending signup password";
    let original = "typo@example.test";
    let corrected = "correct@example.test";
    let taken = "taken@example.test";
    let hash = oteryn_identity::password::hash(password)?;
    let mut tx = db.pool.begin().await?;
    let account = Accounts::create(&mut tx, original, &hash, "en")
        .await?
        .ok_or("could not create pending account")?;
    let other = Accounts::create(&mut tx, taken, &hash, "en")
        .await?
        .ok_or("could not claim taken address")?;
    verify::issue(&mut tx, account.id, "en").await?;
    tx.commit().await?;
    let old_token = latest_verification_token(&db, account.id).await?;
    let reset_key = oteryn_identity::reset::DeliveryKey::parse(&"d".repeat(64))
        .ok_or("invalid test delivery key")?;
    oteryn_identity::reset::request(&db.pool, original, &reset_key).await?;
    let reset_is_live = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT used_at IS NULL FROM account_password_resets WHERE account_id=$1",
        )
        .bind(account.id)
        .fetch_one(&db.pool)
    };

    let app = correction_app(&db, true)?;
    let (cookie, csrf) = correction_form(&app).await?;
    for (form_csrf, target, proof, status) in [
        ("", corrected, password, StatusCode::FORBIDDEN),
        (
            &csrf,
            corrected,
            "wrong password",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (&csrf, taken, password, StatusCode::UNPROCESSABLE_ENTITY),
        (
            &csrf,
            "invalid-address",
            password,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            &csrf,
            "owner@[192.0.2.1]",
            password,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(correction_request(
                "en", &cookie, form_csrf, original, target, proof,
            )?)
            .await?;
        assert_eq!(response.status(), status);
    }

    // Force the final write to fail and prove the old address and link both survive.
    sqlx::query("ALTER TABLE outbox ADD CONSTRAINT reject_verification_mail CHECK (kind <> 'email.verify') NOT VALID")
        .execute(&db.pool)
        .await?;
    let request = || {
        correction_request(
            "en",
            &cookie,
            &csrf,
            original,
            " Correct@Example.Test ",
            password,
        )
    };
    let failed = app.clone().oneshot(request()?).await?;
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let accounts = Accounts {
        pool: db.pool.clone(),
    };
    assert!(accounts.find_by_email(original).await?.is_some());
    assert!(accounts.find_by_email(corrected).await?.is_none());
    assert!(verify::available(&db.pool, &old_token).await?);
    assert!(reset_is_live().await?);
    sqlx::query("ALTER TABLE outbox DROP CONSTRAINT reject_verification_mail")
        .execute(&db.pool)
        .await?;

    let success = app.clone().oneshot(request()?).await?;
    assert_eq!(success.status(), StatusCode::SEE_OTHER);
    assert_eq!(success.headers()["location"], "/en/register/check-inbox");
    assert!(!success.headers().contains_key("set-cookie"));
    let pending = accounts
        .find_by_email(corrected)
        .await?
        .ok_or("missing corrected account")?;
    assert_eq!(pending.id, account.id);
    assert_eq!(pending.status, "pending_verification");
    assert!(pending.email_verified_at.is_none());
    assert!(accounts.find_by_email(original).await?.is_none());
    assert!(!reset_is_live().await?);

    let new_token = latest_verification_token(&db, account.id).await?;
    for (token, status) in [
        (old_token, StatusCode::UNPROCESSABLE_ENTITY),
        (new_token, StatusCode::OK),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("/en/verify-email?token={token}"))
                    .header("cookie", &cookie)
                    .header("x-csrf-token", &csrf)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), status);
    }
    let (cookie, csrf) = correction_form(&app).await?;
    let response = app
        .clone()
        .oneshot(correction_request(
            "en", &cookie, &csrf, corrected, original, password,
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let verified = accounts
        .find_by_email(corrected)
        .await?
        .ok_or("missing verified account")?;
    assert_eq!(verified.id, account.id);
    assert_eq!(verified.status, "active");
    assert!(verified.email_verified_at.is_some());
    assert!(accounts.find_by_email(original).await?.is_none());

    // Staff-directed reverification also uses pending_verification, with an email
    // change hold that remains set after expiry.
    sqlx::query(
        "UPDATE accounts SET email_change_blocked_until=now()-interval '1 day' WHERE id=$1",
    )
    .bind(other.id)
    .execute(&db.pool)
    .await?;
    let response = app
        .oneshot(correction_request(
            "en", &cookie, &csrf, taken, original, password,
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(accounts.find_by_email(original).await?.is_none());
    db.close().await
}

#[tokio::test]
async fn pending_signup_email_correction_shares_rate_limits_across_locales()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = correction_app(&db, true)?;
    let (cookie, csrf) = correction_form(&app).await?;
    let disabled = correction_app(&db, false)?;
    for request in [
        Request::get("/en/verify-email/correct").body(Body::empty())?,
        correction_request(
            "en",
            &cookie,
            &csrf,
            "old@example.test",
            "new@example.test",
            "wrong password",
        )?,
    ] {
        assert_eq!(
            disabled.clone().oneshot(request).await?.status(),
            StatusCode::NOT_FOUND
        );
    }

    for attempt in 0..12 {
        let locale = if attempt % 2 == 0 { "en" } else { "pl" };
        let email = if attempt < 6 {
            "old@example.test"
        } else {
            "other@example.test"
        };
        let response = app
            .clone()
            .oneshot(correction_request(
                locale,
                &cookie,
                &csrf,
                email,
                "new@example.test",
                "wrong password",
            )?)
            .await?;
        if attempt == 5 || attempt >= 10 {
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(response.headers().contains_key("retry-after"));
        } else {
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        }
    }
    db.close().await
}

#[tokio::test]
async fn verification_carries_only_valid_anonymous_native_return()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = crate::router(
        AppState {
            db: db.pool.clone(),
        },
        "static",
    )
    .layer(Extension(ConnectInfo(
        "192.0.2.82:1234".parse::<std::net::SocketAddr>()?,
    )));
    let target = "/oauth/authorize?response_type=code&state=signup";
    for (index, saved, authenticated, expected) in [
        (1, target, false, Some(target)),
        (
            2,
            "//other.example.test/oauth/authorize?state=signup",
            false,
            None,
        ),
        (3, target, true, None),
    ] {
        let account: oteryn_identity::AccountId = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale) VALUES($1,'unused','en') RETURNING id",
        )
        .bind(format!("oauth-signup-{index}@example.test"))
        .fetch_one(&db.pool).await?;
        let token = format!("{index:064x}");
        let raw = format!("{index:064x}").chars().rev().collect::<String>();
        let csrf = "f".repeat(64);
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,data)
          VALUES($1,$2,'oauth verification',$3,now()+interval '1 hour',now()+interval '1 day',jsonb_build_object('oauth_return',$4::text,'discard',true))")
            .bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(authenticated.then_some(account))
            .bind(&csrf).bind(saved).execute(&db.pool).await?;
        sqlx::query("INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at) VALUES($1,$2,'verify_email',now()+interval '1 hour')")
            .bind(account).bind(verify::token_hash(&token)).execute(&db.pool).await?;
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("/en/verify-email?token={token}"))
                    .header("x-csrf-token", &csrf)
                    .header("cookie", format!("{}={raw}", crate::session::COOKIE_NAME))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response
            .headers()
            .get("set-cookie")
            .ok_or("verification must reissue a cookie")?
            .to_str()?;
        let next = cookie
            .split(';')
            .next()
            .and_then(|s| s.split_once('='))
            .ok_or("missing cookie value")?
            .1;
        let (target, discard, owner): (Option<String>, bool, Option<oteryn_identity::AccountId>) = sqlx::query_as(
            "SELECT data->>'oauth_return', data ? 'discard', account_id FROM web_sessions WHERE id_hash=$1",
        ).bind(Sha256::digest(next.as_bytes()).to_vec()).fetch_one(&db.pool).await?;
        assert_eq!(target.as_deref(), expected);
        assert!(!discard);
        assert!(owner.is_none());
    }
    db.close().await
}

async fn verification_test_app(
    db: &database::Database,
) -> Result<(Router, String, String, AccountId, String), Box<dyn std::error::Error>> {
    let app = crate::router(
        AppState {
            db: db.pool.clone(),
        },
        "static",
    )
    .layer(Extension(ConnectInfo(
        "192.0.2.83:1234".parse::<std::net::SocketAddr>()?,
    )));
    let id = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale) VALUES('verify-target@example.test','unused','en') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let raw = "a".repeat(64);
    let csrf = "c".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at)
        VALUES($1,'verification regression',$2,now()+interval '1 hour',now()+interval '1 day')")
        .bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(&csrf).execute(&db.pool).await?;
    let token = "b".repeat(64);
    sqlx::query(
        "INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at)
        VALUES($1,$2,'verify_email',now()+interval '1 hour')",
    )
    .bind(id)
    .bind(verify::token_hash(&token))
    .execute(&db.pool)
    .await?;
    Ok((
        app,
        format!("{}={raw}", crate::session::COOKIE_NAME),
        csrf,
        id,
        token,
    ))
}

#[tokio::test]
async fn verification_accepts_browser_origin_with_configured_trailing_slash()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (app, cookie, csrf, _, token) = verification_test_app(&db).await?;
    let app = super::super::register::configured_with_origin(
        app,
        Some("https://PORTAL.example.test:443/"),
    );
    for (origin, csrf, status) in [
        (
            "https://untrusted.example.test",
            csrf.as_str(),
            StatusCode::FORBIDDEN,
        ),
        (
            "https://portal.example.test:444",
            csrf.as_str(),
            StatusCode::FORBIDDEN,
        ),
        ("https://portal.example.test", "", StatusCode::FORBIDDEN),
        ("https://portal.example.test", csrf.as_str(), StatusCode::OK),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("/en/verify-email?token={token}"))
                    .header("cookie", &cookie)
                    .header("x-csrf-token", csrf)
                    .header("origin", origin)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), status, "{origin}");
        assert_eq!(
            verify::available(&db.pool, &token).await?,
            status != StatusCode::OK
        );
    }
    db.close().await
}

#[tokio::test]
async fn verification_reports_committed_success_when_session_flash_write_fails()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (app, cookie, csrf, id, token) = verification_test_app(&db).await?;
    sqlx::query(
        "ALTER TABLE web_sessions ADD CONSTRAINT reject_verification_flash
        CHECK (NOT data ? 'identity.verification_flash')",
    )
    .execute(&db.pool)
    .await?;
    for (token, csrf, expected) in [
        ("invalid", csrf.as_str(), StatusCode::UNPROCESSABLE_ENTITY),
        (token.as_str(), "", StatusCode::FORBIDDEN),
        (token.as_str(), csrf.as_str(), StatusCode::OK),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("/en/verify-email?token={token}"))
                    .header("cookie", &cookie)
                    .header("x-csrf-token", csrf)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), expected);
        if expected == StatusCode::OK {
            let html = axum::body::to_bytes(response.into_body(), crate::MAX_BODY_BYTES).await?;
            assert!(std::str::from_utf8(&html)?.contains("Your e-mail has been verified."));
        }
    }
    let committed: bool = sqlx::query_scalar("SELECT a.status='active' AND a.email_verified_at IS NOT NULL AND t.used_at IS NOT NULL
        FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id WHERE a.id=$1 AND t.token_hash=$2")
        .bind(id).bind(verify::token_hash(&token)).fetch_one(&db.pool).await?;
    assert!(committed);
    let replay = app
        .oneshot(Request::get(format!("/en/verify-email?token={token}")).body(Body::empty())?)
        .await?;
    assert_eq!(replay.status(), StatusCode::UNPROCESSABLE_ENTITY);
    db.close().await
}

#[tokio::test]
async fn expired_verification_link_allows_resend_for_a_different_account_while_signed_in()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (app, cookie, csrf, pending, token) = verification_test_app(&db).await?;
    let signed_in: AccountId = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
        VALUES('signed-in@example.test','unused','en','active',now()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    sqlx::query("UPDATE web_sessions SET account_id=$1")
        .bind(signed_in)
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE account_email_tokens SET expires_at=now()-interval '1 hour',updated_at=now()-interval '1 hour'")
        .execute(&db.pool).await?;
    let expired = app
        .clone()
        .oneshot(
            Request::get(format!("/en/verify-email?token={token}"))
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(expired.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = axum::body::to_bytes(expired.into_body(), crate::MAX_BODY_BYTES).await?;
    assert!(std::str::from_utf8(&html)?.contains("href=\"/en/verify-email/resend\""));

    let form = app
        .clone()
        .oneshot(
            Request::get("/en/verify-email/resend")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(form.status(), StatusCode::OK);
    let html = axum::body::to_bytes(form.into_body(), crate::MAX_BODY_BYTES).await?;
    let html = std::str::from_utf8(&html)?;
    assert!(html.contains("name=\"email\""));
    assert!(!html.contains("verify-target@example.test"));

    for (address, csrf, status) in [
        ("verify-target@example.test", "", StatusCode::FORBIDDEN),
        ("absent@example.test", csrf.as_str(), StatusCode::SEE_OTHER),
        (
            "signed-in@example.test",
            csrf.as_str(),
            StatusCode::SEE_OTHER,
        ),
        (
            "verify-target@example.test",
            csrf.as_str(),
            StatusCode::SEE_OTHER,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post("/en/verify-email/resend")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(serde_urlencoded::to_string([
                        ("email", address),
                        ("_csrf", csrf),
                    ])?))?,
            )
            .await?;
        assert_eq!(response.status(), status);
        assert!(!response.headers().contains_key("set-cookie"));
        if status == StatusCode::SEE_OTHER {
            assert_eq!(response.headers()["location"], "/en/register/check-inbox");
        }
    }
    let recipients: Vec<String> =
        sqlx::query_scalar("SELECT payload->>'account_id' FROM outbox WHERE kind='email.verify'")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(recipients, vec![pending.to_string()]);
    assert_eq!(
        sqlx::query_scalar::<_, AccountId>("SELECT account_id FROM web_sessions")
            .fetch_one(&db.pool)
            .await?,
        signed_in
    );
    db.close().await
}

#[tokio::test]
async fn legacy_signup_recovery_is_reachable_in_both_locales_and_keeps_general_correction_gated()
-> Result<(), Box<dyn std::error::Error>> {
    for (locale, flag, action) in [
        ("pl", false, "recover"),
        ("en", false, "recover"),
        ("pl", true, "correct"),
        ("en", true, "correct"),
    ] {
        let db = database::Database::open()
            .await?
            .ok_or("PostgreSQL required")?;
        let original = "owner@[192.0.2.1]";
        let replacement = "owner@example.test";
        let password = "A pending signup password";
        let hash = password::hash(password)?;
        let id: AccountId = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale) VALUES($1,$2,$3) RETURNING id",
        )
        .bind(original)
        .bind(&hash)
        .bind(locale)
        .fetch_one(&db.pool)
        .await?;
        let ordinary: AccountId = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale) VALUES('ordinary@example.test',$1,$2) RETURNING id",
        )
        .bind(&hash)
        .bind(locale)
        .fetch_one(&db.pool)
        .await?;

        // Persist a pre-fix token without running the current issuance path.
        let old_token = "a".repeat(64);
        sqlx::query("INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at) VALUES($1,$2,'verify_email',now()+interval '1 hour')")
            .bind(id).bind(verify::token_hash(&old_token)).execute(&db.pool).await?;
        let app = correction_app(&db, flag)?;
        let inbox = app
            .clone()
            .oneshot(Request::get(format!("/{locale}/register/check-inbox")).body(Body::empty())?)
            .await?;
        let html = String::from_utf8(
            axum::body::to_bytes(inbox.into_body(), 65536)
                .await?
                .to_vec(),
        )?;
        let optional = format!("/{locale}/verify-email/correct");
        let resend = format!("/{locale}/verify-email/resend");
        assert_eq!(html.contains(&format!("href=\"{optional}\"")), flag);
        assert!(html.contains(&format!("href=\"{resend}\"")));
        let (_, _, html) = verification_form(&app, &resend).await?;
        let recovery = format!("/{locale}/verify-email/recover");
        assert!(html.contains(&format!("href=\"{recovery}\"")));
        let path = format!("/{locale}/verify-email/{action}");
        let (cookie, csrf, html) = verification_form(&app, &path).await?;
        assert!(html.contains(&format!("action=\"{path}\"")));
        assert!(html.contains("name=\"email\" type=\"text\""));
        assert!(html.contains("name=\"new_email\" type=\"email\""));
        let title = match (locale, flag) {
            ("pl", false) => "Odzyskaj konto z nieobsługiwanym adresem e-mail",
            ("pl", true) => "Popraw adres e-mail podany przy rejestracji",
            ("en", false) => "Recover a signup with an unsupported email address",
            _ => "Correct your signup email",
        };
        assert!(html.contains(title));
        if !flag {
            for request in [
                Request::get(&optional).body(Body::empty())?,
                send_correction(&optional, &cookie, &csrf, original, replacement, password)?,
            ] {
                assert_eq!(
                    app.clone().oneshot(request).await?.status(),
                    StatusCode::NOT_FOUND
                );
            }
        }
        for (path, csrf, email, target, proof, status) in [
            (
                path.as_str(),
                "",
                original,
                replacement,
                password,
                StatusCode::FORBIDDEN,
            ),
            (
                &path,
                &csrf,
                original,
                replacement,
                "wrong password",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                &path,
                &csrf,
                original,
                "new@[192.0.2.2]",
                password,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                &recovery,
                &csrf,
                "ordinary@example.test",
                replacement,
                password,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(send_correction(path, &cookie, csrf, email, target, proof)?)
                .await?;
            assert_eq!(response.status(), status);
        }
        let accounts = oteryn_identity::accounts::Accounts {
            pool: db.pool.clone(),
        };
        assert_eq!(
            accounts.find_by_email(original).await?.map(|a| a.id),
            Some(id)
        );
        assert_eq!(
            accounts
                .find_by_email("ordinary@example.test")
                .await?
                .map(|a| a.id),
            Some(ordinary)
        );
        assert!(verify::available(&db.pool, &old_token).await?);

        if locale == "pl" && !flag {
            for (email, has_mfa, prior_change) in [
                ("staff@[192.0.2.1]", true, false),
                ("reverify@[192.0.2.1]", false, true),
            ] {
                sqlx::query("INSERT INTO accounts(email,password_hash,locale,login_mfa_required,email_change_blocked_until)
                             VALUES($1,$2,$3,$4,CASE WHEN $5 THEN now()-interval '1 day' ELSE '-infinity' END)")
                    .bind(email).bind(&hash).bind(locale).bind(has_mfa).bind(prior_change)
                    .execute(&db.pool).await?;
                let response = app
                    .clone()
                    .oneshot(send_correction(
                        &recovery,
                        &cookie,
                        &csrf,
                        email,
                        replacement,
                        password,
                    )?)
                    .await?;
                assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
                assert!(accounts.find_by_email(email).await?.is_some());
            }
        }

        let request = || {
            send_correction(
                &path,
                &cookie,
                &csrf,
                " OWNER@[192.0.2.1] ",
                replacement,
                password,
            )
        };
        let (a, b) = tokio::try_join!(
            app.clone().oneshot(request()?),
            app.clone().oneshot(request()?),
        )?;
        let mut statuses = [a.status(), b.status()];
        statuses.sort_unstable();
        assert_eq!(
            statuses,
            [StatusCode::SEE_OTHER, StatusCode::UNPROCESSABLE_ENTITY]
        );
        for response in [a, b] {
            if response.status() == StatusCode::SEE_OTHER {
                assert_eq!(
                    response.headers()["location"],
                    format!("/{locale}/register/check-inbox")
                );
                assert!(!response.headers().contains_key("set-cookie"));
            }
        }
        assert_eq!(
            app.clone().oneshot(request()?).await?.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(accounts.find_by_email(original).await?.is_none());
        let pending = accounts
            .find_by_email(replacement)
            .await?
            .ok_or("missing corrected account")?;
        assert_eq!(pending.id, id);
        assert!(pending.email_verified_at.is_none());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE kind='email.verify'")
                .fetch_one(&db.pool)
                .await?,
            1
        );
        let token = latest_verification_token(&db, id).await?;
        // A new router sees only the committed account, token and session state.
        drop(app);
        let app = correction_app(&db, flag)?;
        for (token, status) in [
            (&old_token, StatusCode::UNPROCESSABLE_ENTITY),
            (&token, StatusCode::OK),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::post(format!("/{locale}/verify-email?token={token}"))
                        .header("cookie", &cookie)
                        .header("x-csrf-token", &csrf)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), status);
        }
        let account = accounts
            .find_by_email(replacement)
            .await?
            .ok_or("missing verified account")?;
        assert_eq!(account.id, id);
        assert_eq!(account.status, "active");
        assert!(account.email_verified_at.is_some());
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn legacy_signup_resend_suppresses_both_anonymous_and_signed_in_delivery()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let original = "owner@[192.0.2.1]";
    let id: AccountId = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale) VALUES($1,'unused','pl') RETURNING id",
    )
    .bind(original)
    .fetch_one(&db.pool)
    .await?;
    let app = correction_app(&db, false)?;
    let path = "/pl/verify-email/resend";
    let (cookie, csrf, _) = verification_form(&app, path).await?;
    let request = || -> Result<Request<Body>, Box<dyn std::error::Error>> {
        Ok(Request::post(path)
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(serde_urlencoded::to_string([
                ("_csrf", csrf.as_str()),
                ("email", original),
            ])?))?)
    };
    let count = || {
        sqlx::query_as::<_, (i64, i64)>(
        "SELECT (SELECT count(*) FROM account_email_tokens), (SELECT count(*) FROM outbox WHERE kind='email.verify')",
    ).fetch_one(&db.pool)
    };
    assert_eq!(
        app.clone().oneshot(request()?).await?.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        count().await?,
        (0, 0),
        "anonymous resend queued legacy mail"
    );

    let raw = "c".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES($1,$2,'fixture',$3,now()+interval '1 hour',now()+interval '1 day')")
        .bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&db.pool).await?;
    let response = app
        .oneshot(
            Request::post(path)
                .header("cookie", format!("{}={raw}", crate::session::COOKIE_NAME))
                .header("x-csrf-token", &csrf)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        count().await?,
        (0, 0),
        "signed-in resend queued legacy mail"
    );
    db.close().await
}
