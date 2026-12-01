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
    let other = "/oauth/authorize?response_type=code&state=other-tab";
    for (index, saved, authenticated, expected) in [
        (1, target, false, None),
        (
            2,
            "//other.example.test/oauth/authorize?state=signup",
            false,
            None,
        ),
        (3, target, true, None),
        (4, other, false, Some(target)),
        (5, other, false, None),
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
        if index >= 4 {
            let owner = if index == 4 {
                account
            } else {
                oteryn_identity::AccountId::now_v7()
            };
            sqlx::query(
                "UPDATE web_sessions SET data=data||jsonb_build_object('native_signups',
                jsonb_build_array(jsonb_build_object('account',$2::uuid,'target',$3::text)))
                WHERE id_hash=$1",
            )
            .bind(Sha256::digest(raw.as_bytes()).to_vec())
            .bind(owner)
            .bind(target)
            .execute(&db.pool)
            .await?;
        }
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
            "SELECT COALESCE(data->>'native_oauth_return',data->>'oauth_return'), data ? 'discard', account_id FROM web_sessions WHERE id_hash=$1",
        ).bind(Sha256::digest(next.as_bytes()).to_vec()).fetch_one(&db.pool).await?;
        assert_eq!(target.as_deref(), expected);
        assert!(!discard);
        assert!(owner.is_none());
    }
    db.close().await
}

#[tokio::test]
async fn deployed_verification_offers_safe_native_restart_for_legacy_signups()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_gameauth::oauth::{Client, Config};
    use serde_json::json;

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let valid_target = "/oauth/authorize?response_type=code&client_id=desktop&redirect_uri=http%3A%2F%2F127.0.0.1%3A5791%2Fcallback&scope=game%3Aticket&state=signup-before-deploy&code_challenge=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&code_challenge_method=S256";
    let fresh_target = valid_target.replace("before-deploy", "after-deploy");
    let english_hint = "Return to the game client and start sign-in again.";
    let polish_hint = "Wróć do klienta gry i rozpocznij logowanie ponownie.";
    let cases = [
        ("en", true, true, json!(valid_target), Some(english_hint)),
        ("pl", true, true, json!(valid_target), Some(polish_hint)),
        ("en", false, true, json!(valid_target), None),
        ("pl", true, false, json!(valid_target), None),
        ("en", true, true, json!("//other.example.test"), None),
        ("pl", true, true, json!({"target": valid_target}), None),
        ("en", true, true, serde_json::Value::Null, None),
    ];
    let older_cases = [
        ("en", false, true, json!(valid_target), None),
        ("pl", false, true, json!(valid_target), None),
        ("en", true, true, json!(valid_target), Some(english_hint)),
        ("pl", true, true, json!(valid_target), Some(polish_hint)),
        ("pl", true, false, json!(valid_target), None),
        ("en", true, true, json!("//other.example.test"), None),
        ("pl", true, true, json!({"target": valid_target}), None),
    ];

    let cases = cases
        .into_iter()
        .map(|case| (false, case))
        .chain(older_cases.into_iter().map(|case| (true, case)));
    for (index, (oauth_return_only, (locale, oauth_enabled, login_enabled, legacy, hint))) in
        cases.enumerate()
    {
        let account: AccountId = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale) VALUES($1,'unused',$2) RETURNING id",
        )
        .bind(format!("pending-native-{index}@example.test"))
        .bind(locale)
        .fetch_one(&db.pool)
        .await?;
        let mut tx = db.pool.begin().await?;
        verify::issue(&mut tx, account, locale).await?;
        tx.commit().await?;
        let token = latest_verification_token(&db, account).await?;

        // The previous authorize adapter wrote an attempt and a browser-wide
        // return. The pending account and its email token had no link to either.
        let raw = format!("{:064x}", index + 1);
        let old_hash = Sha256::digest(raw.as_bytes()).to_vec();
        let csrf = "a".repeat(64);
        let mut data = if oauth_return_only {
            json!({"oauth_return": legacy})
        } else if legacy.is_null() {
            json!({})
        } else {
            json!({
                "native_oauth_return": legacy,
                "native_login_attempts": [{"id": sqlx::types::Uuid::now_v7(), "target": legacy}],
            })
        };
        if index == 0 {
            data["oauth_return"] = json!("/oauth/authorize?state=unrelated");
        }
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,data)
             VALUES($1,'legacy signup',$2,now()+interval '1 hour',now()+interval '1 day',$3)",
        )
        .bind(&old_hash)
        .bind(&csrf)
        .bind(data)
        .execute(&db.pool)
        .await?;

        let app = crate::router_with_oauth(
            AppState {
                db: db.pool.clone(),
            },
            "static",
            false,
            Config {
                enabled: oauth_enabled,
                clients: vec![Client {
                    client_id: "desktop".into(),
                    redirect_uris: vec!["http://127.0.0.1/callback".into()],
                }],
            },
            login_enabled,
        )
        .layer(Extension(ConnectInfo(std::net::SocketAddr::from((
            [192, 0, 2, 90 + u8::try_from(index)?],
            1234,
        )))));
        let path = format!("/{locale}/verify-email?token={token}");
        let cookie = format!("{}={raw}", crate::session::COOKIE_NAME);
        let confirmation = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(confirmation.status(), StatusCode::OK);
        let confirm = |cookie: &str, csrf: &str| {
            Request::post(&path)
                .header("cookie", cookie)
                .header("x-csrf-token", csrf)
                .body(Body::empty())
        };
        let refused = app.clone().oneshot(confirm(&cookie, "wrong csrf")?).await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert!(verify::available(&db.pool, &token).await?);

        let verified = app.clone().oneshot(confirm(&cookie, &csrf)?).await?;
        assert_eq!(verified.status(), StatusCode::OK);
        assert!(!verified.headers().contains_key("location"));
        let new_cookie = verified.headers()["set-cookie"]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing replacement browser cookie")?
            .to_owned();
        let (_, new_raw) = new_cookie.split_once('=').ok_or("malformed cookie")?;
        let html = axum::body::to_bytes(verified.into_body(), 100_000).await?;
        let html = std::str::from_utf8(&html)?;
        assert_eq!(
            html.contains(english_hint),
            hint == Some(english_hint),
            "unexpected English native restart guidance for case {index}"
        );
        assert_eq!(
            html.contains(polish_hint),
            hint == Some(polish_hint),
            "unexpected Polish native restart guidance for case {index}"
        );
        assert!(!html.contains("/oauth/authorize"));
        assert!(!html.contains("before-deploy"));

        let activated: bool = sqlx::query_scalar(
            "SELECT email_verified_at IS NOT NULL AND status='active' FROM accounts WHERE id=$1",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
        assert!(activated);
        assert!(
            !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM web_sessions WHERE id_hash=$1)"
            )
            .bind(&old_hash)
            .fetch_one(&db.pool)
            .await?
        );
        let (new_csrf, has_stale_return): (String, bool) = sqlx::query_as(
            "SELECT csrf_token, data ?| ARRAY['native_oauth_return', 'oauth_return', 'native_login_attempts']
             FROM web_sessions WHERE id_hash=$1 AND account_id IS NULL",
        )
        .bind(Sha256::digest(new_raw.as_bytes()).to_vec())
        .fetch_one(&db.pool)
        .await?;
        assert!(
            !has_stale_return,
            "stale native request survived case {index}"
        );
        let replay = app
            .clone()
            .oneshot(confirm(&new_cookie, &new_csrf)?)
            .await?;
        assert_eq!(replay.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!replay.headers().contains_key("set-cookie"));

        if hint.is_some() || !oauth_enabled {
            let restart = app
                .oneshot(
                    Request::get(&fresh_target)
                        .header("cookie", &new_cookie)
                        .header("accept-language", locale)
                        .body(Body::empty())?,
                )
                .await?;
            if hint.is_some() {
                assert_eq!(restart.status(), StatusCode::SEE_OTHER);
                let selector = restart.headers()["location"]
                    .to_str()?
                    .strip_prefix(&format!("/{locale}/login?native_login="))
                    .ok_or("fresh native authorization must offer the localized sign-in")?;
                let attempt: (String, String) = sqlx::query_as(
                    "SELECT data->'native_login_attempts'->0->>'id',
                            data->'native_login_attempts'->0->>'target'
                     FROM web_sessions WHERE id_hash=$1 AND account_id IS NULL",
                )
                .bind(Sha256::digest(new_raw.as_bytes()).to_vec())
                .fetch_one(&db.pool)
                .await?;
                assert_eq!(attempt, (selector.to_owned(), fresh_target.clone()));
            } else {
                assert_eq!(restart.status(), StatusCode::NOT_FOUND);
            }
        }
    }
    db.close().await
}
