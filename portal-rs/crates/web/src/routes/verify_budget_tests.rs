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

const VALID_OAUTH_RETURN: &str = concat!(
    "/oauth/authorize?response_type=code&client_id=oteryn-client",
    "&redirect_uri=http%3A%2F%2F127.0.0.1%3A50123%2Fcallback&scope=game%3Aticket",
    "&state=random-state-for-test&code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
    "&code_challenge_method=S256",
);

fn oauth_policy(enabled: bool) -> crate::OAuthReturnPolicy {
    crate::OAuthReturnPolicy {
        oauth: oteryn_gameauth::oauth::Config {
            enabled,
            clients: vec![oteryn_gameauth::oauth::Client {
                client_id: "oteryn-client".into(),
                redirect_uris: vec!["http://127.0.0.1/callback".into()],
            }],
        },
        challenge: Default::default(),
    }
}

#[tokio::test]
async fn verification_preserves_legacy_oauth_return() -> Result<(), Box<dyn std::error::Error>> {
    verify_legacy_oauth_return(
        serde_json::json!(VALID_OAUTH_RETURN),
        Some(VALID_OAUTH_RETURN),
        true,
        "en",
    )
    .await
}

#[tokio::test]
async fn verification_discards_invalid_legacy_oauth_return()
-> Result<(), Box<dyn std::error::Error>> {
    for stored in [
        serde_json::json!("//elsewhere.example.test/oauth/authorize?state=s"),
        serde_json::json!({"target": "/oauth/authorize?state=s"}),
        serde_json::json!("/oauth/authorize?state=s"),
        serde_json::json!(
            VALID_OAUTH_RETURN.replace("client_id=oteryn-client", "client_id=unknown")
        ),
    ] {
        verify_legacy_oauth_return(stored, None, true, "en").await?;
    }
    Ok(())
}

#[tokio::test]
async fn verification_discards_legacy_oauth_return_when_disabled()
-> Result<(), Box<dyn std::error::Error>> {
    verify_legacy_oauth_return(serde_json::json!(VALID_OAUTH_RETURN), None, false, "pl").await
}

async fn verify_legacy_oauth_return(
    stored: serde_json::Value,
    expected: Option<&str>,
    enabled: bool,
    locale: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let id: AccountId = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale) VALUES('verify-oauth@example.test','unused','en') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let raw = "a".repeat(64);
    let hash = Sha256::digest(raw.as_bytes()).to_vec();
    let csrf = "b".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,data)
         VALUES($1,'regression',$2,now()+interval '1 hour',now()+interval '1 day',$3)",
    )
    .bind(&hash)
    .bind(&csrf)
    .bind(serde_json::json!({
        "oauth_return": stored,
        "referral.code": "invite-code",
        "mfa_pending": "old-challenge"
    }))
    .execute(&db.pool)
    .await?;
    let token = "c".repeat(64);
    sqlx::query(
        "INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at)
         VALUES($1,$2,'verify_email',now()+interval '1 hour')",
    )
    .bind(id)
    .bind(verify::token_hash(&token))
    .execute(&db.pool)
    .await?;
    if !enabled {
        let before_restart = crate::router_with_oauth(
            AppState {
                db: db.pool.clone(),
            },
            "static",
            false,
            oauth_policy(true),
        )
        .layer(Extension(ConnectInfo(
            "192.0.2.81:1234".parse::<std::net::SocketAddr>()?,
        )));
        let response = before_restart
            .oneshot(
                Request::get(VALID_OAUTH_RETURN)
                    .header("cookie", format!("{}={raw}", crate::session::COOKIE_NAME))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
    }
    let app = crate::router_with_oauth(
        AppState {
            db: db.pool.clone(),
        },
        "static",
        false,
        oauth_policy(enabled),
    )
    .layer(Extension(ConnectInfo(
        "192.0.2.81:1234".parse::<std::net::SocketAddr>()?,
    )));
    let response = app
        .oneshot(
            Request::post(format!("/{locale}/verify-email?token={token}"))
                .header("x-csrf-token", &csrf)
                .header("cookie", format!("{}={raw}", crate::session::COOKIE_NAME))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"].to_str()?;
    let fresh = cookie
        .strip_prefix(&format!("{}=", crate::session::COOKIE_NAME))
        .and_then(|rest| rest.split_once(';'))
        .ok_or("missing replacement session cookie")?
        .0;
    assert_ne!(fresh, raw);
    let (account, fresh_csrf, data): (Option<AccountId>, String, serde_json::Value) =
        sqlx::query_as("SELECT account_id,csrf_token,data FROM web_sessions WHERE id_hash=$1")
            .bind(Sha256::digest(fresh.as_bytes()).to_vec())
            .fetch_one(&db.pool)
            .await?;
    assert!(account.is_none());
    assert_ne!(fresh_csrf, csrf);
    assert_eq!(data["referral.code"], "invite-code");
    assert!(data.get("mfa_pending").is_none());
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE id_hash=$1)"
        )
        .bind(hash)
        .fetch_one(&db.pool)
        .await?
    );
    db.close().await?;
    assert_eq!(
        data.get("oauth_return"),
        expected.map(serde_json::Value::from).as_ref()
    );
    Ok(())
}

#[tokio::test]
async fn verification_preserves_unrelated_session_and_logs_out_own_account()
-> Result<(), Box<dyn std::error::Error>> {
    verify_session_ownership(SessionCase::SignedIn).await
}

#[tokio::test]
async fn verification_preserves_rotated_unrelated_session() -> Result<(), Box<dyn std::error::Error>>
{
    verify_session_ownership(SessionCase::Rotated).await
}

#[tokio::test]
async fn verification_preserves_concurrent_sign_in_cookie() -> Result<(), Box<dyn std::error::Error>>
{
    verify_session_ownership(SessionCase::ConcurrentSignIn).await
}

#[derive(PartialEq)]
enum SessionCase {
    SignedIn,
    Rotated,
    ConcurrentSignIn,
}

async fn verify_session_ownership(case: SessionCase) -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let a: oteryn_identity::AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale) VALUES('verify-a@example.test','unused','en') RETURNING id").fetch_one(&db.pool).await?;
    let b: oteryn_identity::AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale) VALUES('verify-b@example.test','unused','en') RETURNING id").fetch_one(&db.pool).await?;
    let raw = "c".repeat(64);
    let hash = Sha256::digest(raw.as_bytes()).to_vec();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES($1,$2,'regression',repeat('d',64),now()+interval '1 hour',now()+interval '1 day')").bind(&hash).bind((case != SessionCase::ConcurrentSignIn).then_some(a)).execute(&db.pool).await?;
    let app = crate::router(
        AppState {
            db: db.pool.clone(),
        },
        "static",
    )
    .layer(Extension(ConnectInfo(
        "192.0.2.81:1234".parse::<std::net::SocketAddr>()?,
    )));
    let rotated = case != SessionCase::SignedIn;
    if rotated {
        // Model the committed state of a concurrent rotation at the verification boundary.
        sqlx::query(
            "CREATE FUNCTION rotate_fixture() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                UPDATE web_sessions SET id_hash=decode(repeat('12',32),'hex'),
                    account_id=COALESCE(account_id,(SELECT id FROM accounts WHERE id<>NEW.id)),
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

struct VerificationBrowser {
    cookie: String,
    csrf: String,
    path: String,
    account: AccountId,
}

impl VerificationBrowser {
    async fn seed(pool: &sqlx::PgPool) -> Result<Self, Box<dyn std::error::Error>> {
        let account = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale)
             VALUES ('retry-verification@example.test','unused','en') RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        let raw = "a".repeat(64);
        let csrf = "b".repeat(64);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,data)
             VALUES ($1,$2,'retry-test',now()+interval '5 minutes',now()+interval '1 hour',$3)",
        )
        .bind(Sha256::digest(raw.as_bytes()).to_vec())
        .bind(&csrf)
        .bind(serde_json::json!({"oauth_return": VALID_OAUTH_RETURN, "referral.code": "retry-invite"}))
        .execute(pool)
        .await?;
        let token = "c".repeat(64);
        sqlx::query(
            "INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at)
             VALUES ($1,$2,'verify_email',now()+interval '1 hour')",
        )
        .bind(account)
        .bind(verify::token_hash(&token))
        .execute(pool)
        .await?;
        Ok(Self {
            cookie: format!("{}={raw}", crate::session::COOKIE_NAME),
            csrf,
            path: format!("/verify-email?token={token}"),
            account,
        })
    }

    fn post(&self) -> Result<Request<Body>, axum::http::Error> {
        Request::post(&self.path)
            .header("cookie", &self.cookie)
            .header("x-csrf-token", &self.csrf)
            .body(Body::empty())
    }

    async fn verified_times(
        &self,
        pool: &sqlx::PgPool,
    ) -> Result<
        (
            Option<sqlx::types::time::OffsetDateTime>,
            Option<sqlx::types::time::OffsetDateTime>,
        ),
        sqlx::Error,
    > {
        sqlx::query_as(
            "SELECT a.email_verified_at,t.used_at
             FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id WHERE a.id=$1",
        )
        .bind(self.account)
        .fetch_one(pool)
        .await
    }
}

fn retry_app(pool: &sqlx::PgPool, port: u16) -> Router {
    crate::router_with_oauth(
        AppState { db: pool.clone() },
        "static",
        false,
        oauth_policy(true),
    )
    .layer(Extension(ConnectInfo(std::net::SocketAddr::from((
        [192, 0, 2, 84],
        port,
    )))))
}

#[tokio::test]
async fn verification_rolls_back_if_replacement_cannot_be_written()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let browser = VerificationBrowser::seed(&db.pool).await?;
    sqlx::raw_sql(
        "CREATE FUNCTION fail_guest_replacement() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'guest session insertion failed'; END $$;
         CREATE TRIGGER fail_guest_replacement BEFORE INSERT ON web_sessions
         FOR EACH ROW EXECUTE FUNCTION fail_guest_replacement()",
    )
    .execute(&db.pool)
    .await?;
    let app = retry_app(&db.pool, 1000);
    let failed = app.clone().oneshot(browser.post()?).await?;
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!failed.headers().contains_key("set-cookie"));
    assert_eq!(browser.verified_times(&db.pool).await?, (None, None));

    sqlx::query("DROP TRIGGER fail_guest_replacement ON web_sessions")
        .execute(&db.pool)
        .await?;
    let response = app.oneshot(browser.post()?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("set-cookie"));
    let (verified, used) = browser.verified_times(&db.pool).await?;
    assert!(verified.is_some() && used.is_some());
    db.close().await
}

#[tokio::test]
async fn verification_concurrent_posts_reissue_same_cookie_from_upgraded_rows()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open_at(Some(20261203101000))
        .await?
        .ok_or("PostgreSQL required")?;
    let browser = VerificationBrowser::seed(&db.pool).await?;
    oteryn_db::migrate(&db.pool).await?;

    let other_pool = db
        .pool
        .options()
        .clone()
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let first = retry_app(&db.pool, 1000);
    let second = retry_app(&other_pool, 1001);
    // Separate router instances and connection pools race on the same rows.
    let (one, two) = tokio::join!(
        first.clone().oneshot(browser.post()?),
        second.clone().oneshot(browser.post()?),
    );
    let (one, two) = (one?, two?);
    assert_eq!(one.status(), StatusCode::OK);
    assert_eq!(two.status(), StatusCode::OK);
    let cookie = &one.headers()["set-cookie"];
    assert_eq!(&two.headers()["set-cookie"], cookie);

    let (verified, used) = browser.verified_times(&db.pool).await?;
    assert!(verified.is_some() && used.is_some());
    let (sessions, receipts, data): (i64, i64, serde_json::Value) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM web_sessions),count(*),jsonb_agg(s.data)
         FROM web_verification_session_retries r JOIN web_sessions s ON s.session_id=r.successor_id",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!((sessions, receipts), (1, 1));
    assert_eq!(data[0]["oauth_return"], VALID_OAUTH_RETURN);
    assert_eq!(data[0]["referral.code"], "retry-invite");

    let cross_origin = Request::post(&browser.path)
        .header("cookie", &browser.cookie)
        .header("x-csrf-token", &browser.csrf)
        .header("origin", "https://elsewhere.example.test")
        .body(Body::empty())?;
    let bad_token = Request::post(format!("/verify-email?token={}", "d".repeat(64)))
        .header("cookie", &browser.cookie)
        .header("x-csrf-token", &browser.csrf)
        .body(Body::empty())?;
    let unrelated_endpoint = Request::post("/verify-email/resend")
        .header("cookie", &browser.cookie)
        .header("x-csrf-token", &browser.csrf)
        .body(Body::empty())?;
    for request in [cross_origin, bad_token, unrelated_endpoint] {
        let refused = second.clone().oneshot(request).await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert!(!refused.headers().contains_key("set-cookie"));
    }
    let retry = second.oneshot(browser.post()?).await?;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(&retry.headers()["set-cookie"], cookie);
    assert_eq!(browser.verified_times(&db.pool).await?, (verified, used));
    other_pool.close().await;
    db.close().await
}

#[tokio::test]
async fn verification_retry_respects_receipt_token_and_session_expiry()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let browser = VerificationBrowser::seed(&db.pool).await?;
    let previous_absolute: sqlx::types::time::OffsetDateTime = sqlx::query_scalar(
        "UPDATE web_sessions SET absolute_expires_at=clock_timestamp()+interval '5 minutes'
         RETURNING absolute_expires_at",
    )
    .fetch_one(&db.pool)
    .await?;
    let app = retry_app(&db.pool, 1000);
    let first = app.clone().oneshot(browser.post()?).await?;
    assert_eq!(first.status(), StatusCode::OK);
    let (retry_expiry, successor_absolute): (
        sqlx::types::time::OffsetDateTime,
        sqlx::types::time::OffsetDateTime,
    ) = sqlx::query_as(
        "SELECT r.expires_at,s.absolute_expires_at FROM web_verification_session_retries r
         JOIN web_sessions s ON s.session_id=r.successor_id",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(retry_expiry, previous_absolute);
    assert!(successor_absolute > previous_absolute);
    let live = app.clone().oneshot(browser.post()?).await?;
    assert_eq!(live.status(), StatusCode::OK);
    assert_eq!(live.headers()["set-cookie"], first.headers()["set-cookie"]);
    for (table, column) in [
        ("web_verification_session_retries", "expires_at"),
        ("account_email_tokens", "expires_at"),
        ("web_sessions", "idle_expires_at"),
        ("web_sessions", "absolute_expires_at"),
    ] {
        let original: sqlx::types::time::OffsetDateTime =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT {column} FROM {table}")))
                .fetch_one(&db.pool)
                .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET {column}=now()-interval '1 second'"
        )))
        .execute(&db.pool)
        .await?;
        let expired = app.clone().oneshot(browser.post()?).await?;
        assert_eq!(expired.status(), StatusCode::FORBIDDEN);
        assert!(!expired.headers().contains_key("set-cookie"));
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET {column}=$1"
        )))
        .bind(original)
        .execute(&db.pool)
        .await?;
    }
    db.close().await
}
