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
    let response = app
        .clone()
        .oneshot(Request::get("/en/verify-email/correct").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing session cookie")?
        .to_owned();
    let body = axum::body::to_bytes(response.into_body(), 65536).await?;
    let csrf = std::str::from_utf8(&body)?
        .split_once("name=\"_csrf\" value=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing correction form CSRF token")?
        .0
        .to_owned();
    Ok((cookie, csrf))
}

fn correction_request(
    locale: &str,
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
    Ok(Request::post(format!("/{locale}/verify-email/correct"))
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

#[tokio::test]
async fn verification_language_switch_keeps_pending_confirmation()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let account: oteryn_identity::AccountId = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale) VALUES('verify-switch@example.test','unused','pl') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let token = "a1".repeat(32);
    sqlx::query("INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at) VALUES($1,$2,'verify_email',now()+interval '1 hour')")
        .bind(account).bind(verify::token_hash(&token)).execute(&db.pool).await?;
    let raw = "c".repeat(64);
    let csrf = "d".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES($1,'regression',$2,now()+interval '1 hour',now()+interval '1 day')")
        .bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(&csrf).execute(&db.pool).await?;
    let cookie = format!("{}={raw}", crate::session::COOKIE_NAME);
    let origin = "https://portal.example.test";
    let app = verification_app(&db.pool, origin, "192.0.2.82:1234".parse()?);
    let pl = format!("/pl/verify-email?token={token}");
    let en = format!("/en/verify-email?token={token}");
    for (lang, current, other, alternate) in [("pl", &pl, "en", &en), ("en", &en, "pl", &pl)] {
        let response = app
            .clone()
            .oneshot(
                Request::get(current)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers().clone();
        let html = axum::body::to_bytes(response.into_body(), 100_000).await?;
        let html = std::str::from_utf8(&html)?;
        assert!(html.contains(&format!(
            r#"href="{alternate}" lang="{other}" hreflang="{other}""#
        )));
        assert!(html.contains(&format!(r#"action="{current}""#)));
        assert!(html.contains(&format!(r#"<html lang="{lang}""#)));
        assert_eq!(headers["referrer-policy"], "strict-origin");
        assert_eq!(headers["cache-control"], "no-store");
        assert!(verify::available(&db.pool, &token).await?);
    }
    let blocked = app
        .clone()
        .oneshot(
            Request::post(&en)
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    assert_eq!(blocked.headers()["referrer-policy"], "no-referrer");
    assert!(verify::available(&db.pool, &token).await?);
    for (origin, csrf) in [
        ("null", csrf.as_str()),
        ("https://other.example.test", csrf.as_str()),
        (origin, "wrong"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(&en)
                    .header("cookie", &cookie)
                    .header("origin", origin)
                    .header("sec-fetch-site", "same-origin")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={csrf}")))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(verify::available(&db.pool, &token).await?);
    }
    let expired = "a4".repeat(32);
    sqlx::query("INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at) VALUES($1,$2,'verify_email',now()-interval '1 hour')")
        .bind(account).bind(verify::token_hash(&expired)).execute(&db.pool).await?;
    let refusal = app
        .clone()
        .oneshot(
            Request::post(format!("/pl/verify-email?token={expired}"))
                .header("cookie", &cookie)
                .header("origin", origin)
                .header("sec-fetch-site", "same-origin")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}")))?,
        )
        .await?;
    assert_eq!(refusal.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(refusal.headers()["referrer-policy"], "no-referrer");
    assert!(verify::available(&db.pool, &token).await?);
    let accepted = app
        .clone()
        .oneshot(
            Request::post(&en)
                .header("cookie", &cookie)
                .header("x-csrf-token", &csrf)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(accepted.status(), StatusCode::OK);
    assert!(!verify::available(&db.pool, &token).await?);
    let verified: bool = sqlx::query_scalar(
        "SELECT email_verified_at IS NOT NULL AND status='active' FROM accounts WHERE id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert!(verified);
    let replay = verification_app(&db.pool, origin, "192.0.2.82:1234".parse()?)
        .oneshot(
            Request::get(&pl)
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(replay.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(replay.headers()["referrer-policy"], "no-referrer");
    let html = axum::body::to_bytes(replay.into_body(), 100_000).await?;
    assert!(!std::str::from_utf8(&html)?.contains(&token));
    if let Ok(playwright) = std::env::var("PORTAL_VERIFICATION_PLAYWRIGHT_MODULE") {
        native_verification_form(&db.pool, &playwright).await?;
    }
    db.close().await
}

async fn native_verification_form(
    pool: &sqlx::PgPool,
    playwright: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let cases = [("en", "a2".repeat(32)), ("pl", "a3".repeat(32))];
    let mut accounts = Vec::new();
    for (lang, token) in &cases {
        let account: oteryn_identity::AccountId = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale) VALUES($1,'unused',$2) RETURNING id",
        )
        .bind(format!("verify-form-{lang}@example.test"))
        .bind(lang)
        .fetch_one(pool)
        .await?;
        sqlx::query("INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at) VALUES($1,$2,'verify_email',now()+interval '1 hour')")
            .bind(account).bind(verify::token_hash(token)).execute(pool).await?;
        accounts.push(account);
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://localhost:{}", listener.local_addr()?.port());
    let app = verification_app(pool, &origin, "192.0.2.83:1234".parse()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let playwright = playwright.to_owned();
    let status = tokio::task::spawn_blocking(move || {
        std::process::Command::new("node")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/src/routes/verify_browser.mjs"
            ))
            .env("PORTAL_VERIFICATION_PLAYWRIGHT_MODULE", playwright)
            .arg(origin)
            .args(cases.iter().map(|(_, token)| token))
            .status()
    })
    .await;
    server.abort();
    assert!(status??.success());
    for account in accounts {
        let verified: bool = sqlx::query_scalar(
            "SELECT a.email_verified_at IS NOT NULL AND a.status='active' AND t.used_at IS NOT NULL
             FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id WHERE a.id=$1",
        )
        .bind(account)
        .fetch_one(pool)
        .await?;
        assert!(verified);
    }
    Ok(())
}

fn verification_app(pool: &sqlx::PgPool, origin: &str, source: std::net::SocketAddr) -> Router {
    crate::router(AppState { db: pool.clone() }, "static")
        .layer(axum::middleware::from_fn_with_state(
            crate::chrome::Shell {
                registry: oteryn_ui::Registry::default(),
                sessions: crate::session::SessionLayer::new(pool.clone()),
            },
            crate::chrome::middleware,
        ))
        .layer(Extension(crate::csrf::CsrfConfig {
            trusted_origins: vec![origin.into()],
            ..Default::default()
        }))
        .layer(Extension(ConnectInfo(source)))
}
