use super::*;
use crate::auth_test_database::Database;
use axum::{body::Body, http::Request};
use oteryn_characters::create_web::Settings;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const VERSION: &str = oteryn_identity::consents::DEFAULT_LEGAL_VERSION;
const WORLD: &str = "01934f10-7c02-7001-805b-3b1122334401";
const CHARACTER: &str =
    "&character_name=aldric&world=01934f10-7c02-7001-805b-3b1122334401&sex=Female&vocation=Monk";

async fn setup(settings: Settings) -> Result<(Database, Router), Box<dyn std::error::Error>> {
    Settings::configure_exchange(signup_settings(1).commands);
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    oteryn_db::test_support::seed_final_signup_editions(&db.pool, VERSION).await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    // Empty breach-cache range for the form password below.
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES('AE9F0',ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO world_status(id,name) VALUES ($1::text::uuid,'Test World')")
        .bind(WORLD)
        .execute(&db.pool)
        .await?;
    let app = crate::router(
        AppState {
            db: db.pool.clone(),
        },
        "../../static",
    )
    .layer(Extension(settings))
    .layer(Extension(ConnectInfo(
        "192.0.2.83:1234".parse::<SocketAddr>()?,
    )));
    Ok((db, app))
}

async fn submit_form(
    app: &Router,
    pool: &sqlx::PgPool,
    address: &str,
    character: &str,
) -> Result<StatusCode, Box<dyn std::error::Error>> {
    let raw = oteryn_identity::AccountId::now_v7()
        .simple()
        .to_string()
        .repeat(2);
    let csrf = &raw;
    sqlx::query("INSERT INTO web_sessions(id_hash,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES($1,'registration-test',$2,now()+interval '1 hour',now()+interval '1 day')")
        .bind(Sha256::digest(raw.as_bytes()).to_vec())
        .bind(csrf)
        .execute(pool)
        .await?;
    let token = oteryn_identity::abuse::issue(pool, csrf).await?;
    let nonce = (0..5_000_000)
        .map(|nonce| nonce.to_string())
        .find(|nonce| oteryn_identity::abuse::valid_solution(&token, nonce))
        .ok_or("could not solve test work challenge")?;
    let response = app
        .clone()
        .oneshot(Request::post("/en/register")
            .header("cookie", format!("{}={raw}", crate::session::COOKIE_NAME))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={csrf}&work_token={token}&work_nonce={nonce}&email={address}%40example.test&password=long-test-password99&password_confirmation=long-test-password99&terms={VERSION}&privacy={VERSION}{character}")))?)
        .await?;
    if response.status() == StatusCode::SEE_OTHER {
        assert_eq!(response.headers()["location"], "/en/register/check-inbox");
    }
    Ok(response.status())
}

#[tokio::test]
async fn enabled_signup_queues_one_create_v2_for_the_new_account()
-> Result<(), Box<dyn std::error::Error>> {
    let (db, app) = setup(Settings {
        enabled: true,
        commands: oteryn_characters::commands::Settings {
            enabled: true,
            create_enabled: true,
            source_authority: "oteryn:character-authority:primary".into(),
            ..Default::default()
        },
    })
    .await?;
    assert_eq!(
        submit_form(&app, &db.pool, "new", CHARACTER).await?,
        StatusCode::SEE_OTHER
    );
    let (raw, operation, account, revision): (String, oteryn_identity::AccountId, oteryn_identity::AccountId, i64) = sqlx::query_as(
        "SELECT c.intent_json,c.id,a.id,c.source_revision FROM character_commands c JOIN accounts a ON a.id=c.account_id
         WHERE a.email='new@example.test' AND a.status='pending_verification' AND c.state='PENDING'",
    ).fetch_one(&db.pool).await?;
    assert_eq!(
        submit_form(&app, &db.pool, "new", CHARACTER).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT intent_json FROM character_commands")
            .fetch_all(&db.pool)
            .await?,
        std::slice::from_ref(&raw),
    );
    let intent: serde_json::Value = serde_json::from_str(&raw)?;
    let fixture = include_str!(
        "../../../../../docs/contracts/fixtures/character-create-v2/create-intent-monk.json"
    );
    let mut expected = fixture.trim_end().to_owned();
    for (key, placeholder) in [
        ("issuer_decision_id", "0192a000-0000-7000-8000-0000000000a1"),
        ("source_revision", "17"),
        ("operation_id", "0192a000-0000-7000-8000-000000000001"),
        ("account_id", "0190f2a1-3b4c-7d5e-8f60-718293a4b5c6"),
        ("issued_at_source", "1790000000"),
        ("expires_at_source", "1790000300"),
    ] {
        let live = intent[key].as_str().ok_or("missing intent field")?;
        expected = expected.replace(
            &format!("\"{key}\":\"{placeholder}\""),
            &format!("\"{key}\":\"{live}\""),
        );
    }
    assert_eq!(raw, expected);
    assert_eq!(intent["issuer_decision_id"], account.to_string());
    assert_eq!(intent["account_id"], account.to_string());
    assert_eq!(intent["operation_id"], operation.to_string());
    assert_eq!(intent["source_revision"], revision.to_string());
    let issued: i64 = intent["issued_at_source"]
        .as_str()
        .ok_or("missing issue time")?
        .parse()?;
    let expires: i64 = intent["expires_at_source"]
        .as_str()
        .ok_or("missing expiration time")?
        .parse()?;
    assert_eq!(expires - issued, 300);
    let without_vocation = CHARACTER.trim_end_matches("&vocation=Monk");
    assert_eq!(
        submit_form(&app, &db.pool, "incomplete", without_vocation).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM account_consents")
            .fetch_one(&db.pool)
            .await?,
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE kind='email.verify'")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    let page = app
        .clone()
        .oneshot(Request::get("/en/register").body(Body::empty())?)
        .await?;
    let html = axum::body::to_bytes(page.into_body(), 1024 * 1024).await?;
    let html = std::str::from_utf8(&html)?;
    for name in ["character_name", "world", "sex", "vocation"] {
        assert!(html.contains(&format!("name=\"{name}\"")));
    }
    // Force the command insertion to fail after the account has been created.
    sqlx::query("ALTER TABLE character_commands ADD CHECK (false) NOT VALID")
        .execute(&db.pool)
        .await?;
    let refusal = submit_form(&app, &db.pool, "rollback", CHARACTER).await?;
    assert!(refusal.is_server_error());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM accounts")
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
async fn disabled_create_gate_preserves_ordinary_signup() -> Result<(), Box<dyn std::error::Error>>
{
    let (db, app) = setup(Settings::default()).await?;
    let page = app
        .clone()
        .oneshot(Request::get("/en/register").body(Body::empty())?)
        .await?;
    let html = axum::body::to_bytes(page.into_body(), 1024 * 1024).await?;
    assert!(!std::str::from_utf8(&html)?.contains("name=\"vocation\""));
    assert_eq!(
        submit_form(&app, &db.pool, "ordinary", "").await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        submit_form(&app, &db.pool, "forged", CHARACTER).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM accounts")
            .fetch_one(&db.pool)
            .await?,
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_commands")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn signup_requires_matching_private_character_exchange()
-> Result<(), Box<dyn std::error::Error>> {
    let mut settings = signup_settings(1);
    settings.commands.source_authority = "oteryn:character-authority:other".into();
    let (db, app) = setup(settings).await?;
    let page = app
        .clone()
        .oneshot(Request::get("/en/register").body(Body::empty())?)
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = axum::body::to_bytes(page.into_body(), 1024 * 1024).await?;
    assert!(!std::str::from_utf8(&html)?.contains("name=\"character_name\""));
    assert_eq!(
        submit_form(&app, &db.pool, "unqualified", CHARACTER).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM accounts")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_commands")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn committed_signup_redirects_when_session_reissue_fails()
-> Result<(), Box<dyn std::error::Error>> {
    let (db, app) = setup(Settings::default()).await?;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_session_reissue() RETURNS trigger LANGUAGE plpgsql
         AS $$ BEGIN RAISE EXCEPTION 'test session reissue failure'; END $$;
         CREATE TRIGGER refuse_session_reissue BEFORE UPDATE OF csrf_token ON web_sessions
         FOR EACH ROW EXECUTE FUNCTION refuse_session_reissue();",
    )
    .execute(&db.pool)
    .await?;

    let status = submit_form(&app, &db.pool, "committed", "").await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM accounts WHERE email='committed@example.test'
               AND status='pending_verification'"
        )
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
    assert_eq!(status, StatusCode::SEE_OTHER);
    db.close().await
}

fn signup_settings(max_pending: u16) -> Settings {
    Settings {
        enabled: true,
        commands: oteryn_characters::commands::Settings {
            enabled: true,
            create_enabled: true,
            source_authority: "oteryn:character-authority:primary".into(),
            max_pending,
            ..Default::default()
        },
    }
}

#[tokio::test]
async fn retired_create_does_not_use_signup_capacity() -> Result<(), Box<dyn std::error::Error>> {
    let (db, app) = setup(signup_settings(1)).await?;
    let retired = oteryn_identity::AccountId::now_v7();
    sqlx::query(
        r#"INSERT INTO character_commands
             (id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
           VALUES ($1,uuidv7(),'retired-create','CreateCharacter',uuidv7(),'{}',
                   '{"contract_version":1,"command":"CreateCharacter"}')"#,
    )
    .bind(retired)
    .execute(&db.pool)
    .await?;
    assert_eq!(
        submit_form(&app, &db.pool, "new", CHARACTER).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        submit_form(&app, &db.pool, "full", CHARACTER).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let pending: Vec<String> = sqlx::query_scalar(
        "SELECT intent_json::jsonb->>'contract_version' FROM character_commands
         WHERE state='PENDING' ORDER BY source_revision",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(pending, ["1", "2"]);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM accounts")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    db.close().await
}

#[tokio::test]
async fn character_signup_skips_closed_recipient() -> Result<(), Box<dyn std::error::Error>> {
    let (db, app) = setup(signup_settings(1)).await?;
    sqlx::query(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
         VALUES ('closed@example.test','unused','en','closed',now()),
                ('active@example.test','unused','en','active',now())",
    )
    .execute(&db.pool)
    .await?;
    for address in ["closed", "active"] {
        assert_eq!(
            submit_form(&app, &db.pool, address, CHARACTER).await?,
            StatusCode::SEE_OTHER
        );
    }
    let recipients: Vec<String> = sqlx::query_scalar(
        "SELECT payload->>'email' FROM outbox WHERE kind='email.account_exists'
         ORDER BY payload->>'email'",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(recipients, ["active@example.test"]);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_commands")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn native_signup_verification_resumes_the_registered_attempt()
-> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "OTERYN_R5_LEGACY_NATIVE_SIGNUP_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "native_signup_verification_resumes_the_registered_attempt",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("PORTAL_OAUTH_CONFIG", r#"{"enabled":true,"clients":[]}"#)
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}
{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let (db, app) = setup(Settings::default()).await?;
    let selected = sqlx::types::Uuid::now_v7();
    let newer = sqlx::types::Uuid::now_v7();
    let first = "/oauth/authorize?state=first";
    let second = "/oauth/authorize?state=second";
    let data = serde_json::json!({"native_login_attempts":[{"id":selected,"target":first}], "native_oauth_return":first});
    let guest = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,data) VALUES($1,'test',$2,now()+interval '1 hour',now()+interval '1 day',$3)")
        .bind(Sha256::digest(guest.as_bytes()).to_vec()).bind(&csrf).bind(data).execute(&db.pool).await?;
    let cookie = format!("{}={guest}", crate::session::COOKIE_NAME);
    let register = format!("/en/register?native_login={selected}");
    let refused = app
        .clone()
        .oneshot(Request::get(&register).body(Body::empty())?)
        .await?;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let page = app
        .clone()
        .oneshot(
            Request::get(&register)
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(page.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains(&format!("action=\"{register}\"")));

    let work = oteryn_identity::abuse::issue(&db.pool, &csrf).await?;
    let nonce = (0..5_000_000)
        .map(|nonce| nonce.to_string())
        .find(|nonce| oteryn_identity::abuse::valid_solution(&work, nonce))
        .ok_or("work solution")?;
    let registration = app.clone().oneshot(Request::post(register)
        .header("cookie", &cookie).header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("_csrf={csrf}&work_token={work}&work_nonce={nonce}&email=native%40example.test&password=long-test-password99&password_confirmation=long-test-password99&terms={VERSION}&privacy={VERSION}")))?).await?;
    assert_eq!(registration.status(), StatusCode::SEE_OTHER);
    let registered = registration.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("signup session cookie")?;
    let (token, csrf): (String, String) = sqlx::query_as(
        "SELECT (SELECT payload->>'token' FROM outbox WHERE kind='email.verify'), csrf_token FROM web_sessions",
    ).fetch_one(&db.pool).await?;
    sqlx::query("UPDATE web_sessions SET data=data || jsonb_build_object('native_oauth_return',$2::text,
        'native_login_attempts', (data->'native_login_attempts') || jsonb_build_array(jsonb_build_object('id',$1::uuid,'target',$2::text)))")
        .bind(newer).bind(second).execute(&db.pool).await?;
    let verification = |csrf: &str| -> Result<_, axum::http::Error> {
        Request::post(format!("/en/verify-email?token={token}"))
            .header("cookie", registered)
            .header("x-csrf-token", csrf)
            .body(Body::empty())
    };
    let refused = app.clone().oneshot(verification("bad")?).await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let verified = app.oneshot(verification(&csrf)?).await?;
    assert_eq!(verified.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(verified.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    let selector = html
        .split("href=\"/en/login?native_login=")
        .nth(1)
        .and_then(|link| link.split('"').next())
        .ok_or("verification login selector")?;
    let attempts: serde_json::Value =
        sqlx::query_scalar("SELECT data->'native_login_attempts' FROM web_sessions")
            .fetch_one(&db.pool)
            .await?;
    assert!(
        attempts
            .as_array()
            .ok_or("native attempt list")?
            .iter()
            .any(|item| item["id"] == selector && item["target"] == first)
    );
    assert!(
        attempts
            .as_array()
            .ok_or("native attempt list")?
            .iter()
            .any(|item| item["id"] == newer.to_string() && item["target"] == second)
    );
    db.close().await
}

#[tokio::test]
async fn native_signup_retries_lost_signup_and_verification_responses()
-> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "OTERYN_R5_NATIVE_SIGNUP_CHILD";
    if std::env::var_os(CHILD).is_none() {
        for enabled in ["true", "false"] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["native_signup_retries_lost_signup_and_verification_responses", "--nocapture"])
                .env(CHILD, "1")
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("PORTAL_OAUTH_CONFIG", format!(
                    r#"{{"enabled":{enabled},"clients":[{{"client_id":"native-test","redirect_uris":["http://127.0.0.1:1234/callback"]}}]}}"#
                ))
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return Ok(());
    }

    let enabled = oteryn_gameauth::oauth::Config::from_env().enabled;
    for (lang, character) in [("pl", false), ("en", true)] {
        let settings = if character {
            signup_settings(1)
        } else {
            Settings::default()
        };
        let (db, app) = setup(settings.clone()).await?;
        let app = app.layer(Extension(crate::register::SignupAvailable(true)));
        let get = |uri: &str, jar: &str| {
            Request::get(uri)
                .header("cookie", jar)
                .header("accept-language", lang)
                .body(Body::empty())
        };
        let first = app
            .clone()
            .oneshot(get(&format!("/{lang}/register"), "")?)
            .await?;
        assert_eq!(first.status(), StatusCode::OK);
        let pair = |headers: &axum::http::HeaderMap| -> Result<String, Box<dyn std::error::Error>> {
            Ok(headers["set-cookie"]
                .to_str()?
                .split(';')
                .next()
                .ok_or("cookie pair")?
                .to_owned())
        };
        let guest = pair(first.headers())?;
        let target = "/oauth/authorize?response_type=code&client_id=native-test&redirect_uri=http%3A%2F%2F127.0.0.1%3A40123%2Fcallback&scope=account%3Aread&state=native-signup-client-state&code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&code_challenge_method=S256";
        let oauth = app.clone().oneshot(get(target, &guest)?).await?;
        if !enabled {
            assert_eq!(oauth.status(), StatusCode::NOT_FOUND);
            assert!(!oauth.headers().contains_key("set-cookie"));
            let url = format!(
                "/{lang}/register?native_login={}",
                sqlx::types::Uuid::now_v7()
            );
            let refused = app.clone().oneshot(get(&url, &guest)?).await?;
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
            assert!(
                !String::from_utf8_lossy(&axum::body::to_bytes(refused.into_body(), 65536).await?)
                    .contains("/login?native_login=")
            );
            // An existing browser-bound receipt stays dormant under the flag.
            let selector = sqlx::types::Uuid::now_v7();
            let token = "f".repeat(64);
            let raw = "e".repeat(64);
            let account: sqlx::types::Uuid = sqlx::query_scalar(
                "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
                 VALUES ('verified@example.test','fixture','active',now(),$1) RETURNING id",
            )
            .bind(lang)
            .fetch_one(&db.pool)
            .await?;
            let digest = oteryn_identity::verify::token_hash(&token);
            sqlx::query(
                "INSERT INTO account_email_tokens(account_id,token_hash,purpose,used_at,expires_at)
                VALUES($1,$2,'verify_email',now(),now()+interval '1 hour')",
            )
            .bind(account)
            .bind(&digest)
            .execute(&db.pool)
            .await?;
            sqlx::query(
                "INSERT INTO web_native_signup_continuations
                (account_id,selector,proof_hash,target,expires_at,verification_hash)
                VALUES($1,$2,$3,$4,now()+interval '1 hour',$5)",
            )
            .bind(account)
            .bind(selector)
            .bind(Sha256::digest(raw.as_bytes()).to_vec())
            .bind(target)
            .bind(digest)
            .execute(&db.pool)
            .await?;
            let legacy = format!("{}={raw}", crate::session::COOKIE_NAME);
            let replay = app
                .clone()
                .oneshot(get(
                    &format!("/{lang}/verify-email?token={token}"),
                    &legacy,
                )?)
                .await?;
            assert_eq!(replay.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert!(
                !String::from_utf8_lossy(&axum::body::to_bytes(replay.into_body(), 65536).await?)
                    .contains("/login?native_login=")
            );
            db.close().await?;
            continue;
        }
        assert_eq!(oauth.status(), StatusCode::SEE_OTHER);
        let login = oauth.headers()["location"].to_str()?.to_owned();
        assert!(login.starts_with(&format!("/{lang}/login?native_login=")));
        let register = login.replace("/login?", "/register?");
        let refused = app.clone().oneshot(get(&register, "")?).await?;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        // Apply the OAuth response even when the old implementation sets no
        // additional cookie. The dropped signup response below exposes the loss.
        let native = if oauth.headers().contains_key("set-cookie") {
            pair(oauth.headers())?
        } else {
            String::new()
        };
        let jar = format!("{guest}; {native}");
        let page = app.clone().oneshot(get(&register, &jar)?).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(page.into_body(), 131072)
                .await?
                .to_vec(),
        )?;
        let form_csrf = |html: &str| {
            html.split("name=\"_csrf\" value=\"")
                .nth(1)
                .and_then(|value| value.split('"').next())
                .map(str::to_owned)
                .ok_or("csrf")
        };
        let csrf = form_csrf(&html)?;
        let work = oteryn_identity::abuse::issue(&db.pool, &csrf).await?;
        let nonce = (0..5_000_000)
            .map(|nonce| nonce.to_string())
            .find(|nonce| oteryn_identity::abuse::valid_solution(&work, nonce))
            .ok_or("work solution")?;
        let character_fields = if character { CHARACTER } else { "" };
        let signup = app.clone().oneshot(Request::post(&register)
            .header("cookie", &jar).header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={csrf}&work_token={work}&work_nonce={nonce}&email=native%40example.test&password=long-test-password99&password_confirmation=long-test-password99&terms={VERSION}&privacy={VERSION}{character_fields}")))?).await?;
        assert_eq!(signup.status(), StatusCode::SEE_OTHER);
        let commands: i64 = sqlx::query_scalar("SELECT count(*) FROM character_commands")
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(commands, i64::from(character));

        // Lose the signup rotation, then rebuild the application before retrying.
        let app = crate::router(
            AppState {
                db: db.pool.clone(),
            },
            "../../static",
        )
        .layer(Extension(settings))
        .layer(Extension(ConnectInfo(
            "192.0.2.83:1234".parse::<SocketAddr>()?,
        )))
        .layer(Extension(crate::register::SignupAvailable(true)));
        let retry = app.clone().oneshot(get(&register, &jar)?).await?;
        assert_eq!(retry.status(), StatusCode::OK);
        let recovery = pair(retry.headers())?;
        let browser = format!("{jar}; {recovery}");
        let token: String =
            sqlx::query_scalar("SELECT payload->>'token' FROM outbox WHERE kind='email.verify'")
                .fetch_one(&db.pool)
                .await?;
        let verify = format!("/{lang}/verify-email?token={token}");
        let form = app.clone().oneshot(get(&verify, &browser)?).await?;
        assert_eq!(form.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(form.into_body(), 131072)
                .await?
                .to_vec(),
        )?;
        let verification_csrf = form_csrf(&html)?;
        let post = |csrf: &str| {
            Request::post(&verify)
                .header("cookie", &browser)
                .header("x-csrf-token", csrf)
                .body(Body::empty())
        };
        assert_eq!(
            app.clone().oneshot(post("wrong")?).await?.status(),
            StatusCode::FORBIDDEN
        );
        if !character {
            sqlx::query("ALTER TABLE web_native_signup_continuations ADD CONSTRAINT refuse_verification_receipt CHECK (verification_hash IS NULL)")
                .execute(&db.pool).await?;
            let failed = app.clone().oneshot(post(&verification_csrf)?).await?;
            assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let unchanged: (String, bool) = sqlx::query_as(
                "SELECT a.status,t.used_at IS NULL FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id",
            ).fetch_one(&db.pool).await?;
            assert_eq!(unchanged, ("pending_verification".into(), true));
            sqlx::query("ALTER TABLE web_native_signup_continuations DROP CONSTRAINT refuse_verification_receipt")
                .execute(&db.pool).await?;
        }
        let verified = app.clone().oneshot(post(&verification_csrf)?).await?;
        assert_eq!(verified.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(verified.into_body(), 131072)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains(&format!("href=\"{login}\"")));
        let consumed: (String, sqlx::types::time::OffsetDateTime) = sqlx::query_as(
            "SELECT a.status,t.used_at FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id"
        ).fetch_one(&db.pool).await?;
        assert_eq!(consumed.0, "active");

        // Lose the verification response too. Only this browser receives the
        // same link, and the original activation timestamp is unchanged.
        let replay = app.clone().oneshot(get(&verify, &browser)?).await?;
        assert_eq!(replay.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(replay.into_body(), 131072)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains(&format!("href=\"{login}\"")));
        let verification_from_other_browser = app.clone().oneshot(get(&verify, &guest)?).await?;
        assert_eq!(
            verification_from_other_browser.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            sqlx::query_scalar::<_, sqlx::types::time::OffsetDateTime>(
                "SELECT used_at FROM account_email_tokens"
            )
            .fetch_one(&db.pool)
            .await?,
            consumed.1
        );

        // The email token worker removes spent tokens before the original
        // deadline. The browser receipt must outlive that cleanup.
        sqlx::query("DELETE FROM account_email_tokens WHERE used_at IS NOT NULL")
            .execute(&db.pool)
            .await?;
        let after_cleanup = app.clone().oneshot(get(&verify, &browser)?).await?;
        assert_eq!(after_cleanup.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(after_cleanup.into_body(), 131072)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains(&format!(r#"href="{login}""#)));

        sqlx::query("UPDATE web_native_signup_continuations SET expires_at=clock_timestamp()")
            .execute(&db.pool)
            .await?;
        sqlx::query("UPDATE web_sessions SET idle_expires_at=clock_timestamp() WHERE data ? 'native_login_attempts'")
            .execute(&db.pool).await?;
        crate::session::SessionCleanup {
            pool: db.pool.clone(),
        }
        .clean()
        .await?;
        assert_eq!(
            app.clone().oneshot(get(&verify, &browser)?).await?.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            app.oneshot(get(&register, &browser)?).await?.status(),
            StatusCode::BAD_REQUEST
        );
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn legacy_retired_signup_recovers_only_its_bound_native_attempt()
-> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "OTERYN_R5_RETIRED_NATIVE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "legacy_retired_signup_recovers_only_its_bound_native_attempt",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("PORTAL_OAUTH_CONFIG", r#"{"enabled":true,"clients":[]}"#)
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let (db, app) = setup(Settings::default()).await?;
    let app = app.layer(Extension(crate::register::SignupAvailable(true)));
    let owner: sqlx::types::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale) VALUES('retired@example.test','unused','pl') RETURNING id",
    ).fetch_one(&db.pool).await?;
    let bound = sqlx::types::Uuid::now_v7();
    let unbound = sqlx::types::Uuid::now_v7();
    let target = "/oauth/authorize?state=committed-native-signup";
    let data = serde_json::json!({
        "native_login_attempts":[{"id":bound,"target":target},{"id":unbound,"target":"/oauth/authorize?state=other"}],
        "native_signups":[{"account":owner,"target":target}]
    });
    let raw = "a".repeat(64);
    let current = Sha256::digest("b".repeat(64).as_bytes()).to_vec();
    let session: sqlx::types::Uuid = sqlx::query_scalar(
        "INSERT INTO web_sessions(id_hash,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,data)
         VALUES($1,$2,'pre-upgrade guest',now()+interval '1 hour',now()+interval '1 day',$3) RETURNING session_id"
    ).bind(current).bind("c".repeat(64)).bind(data).fetch_one(&db.pool).await?;
    sqlx::query("INSERT INTO web_retired_session_tokens(id_hash,session_id) VALUES($1,$2)")
        .bind(Sha256::digest(raw.as_bytes()).to_vec())
        .bind(session)
        .execute(&db.pool)
        .await?;
    let token = "d".repeat(64);
    sqlx::query(
        "INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at)
        VALUES($1,$2,'verify_email',now()+interval '1 hour')",
    )
    .bind(owner)
    .bind(oteryn_identity::verify::token_hash(&token))
    .execute(&db.pool)
    .await?;
    let cookie = format!("{}={raw}", crate::session::COOKIE_NAME);
    let get = |uri: &str, jar: &str| Request::get(uri).header("cookie", jar).body(Body::empty());
    let unrelated = app
        .clone()
        .oneshot(get(
            &format!("/pl/register?native_login={unbound}"),
            &cookie,
        )?)
        .await?;
    assert_eq!(unrelated.status(), StatusCode::BAD_REQUEST);
    let original = app
        .clone()
        .oneshot(get(&format!("/pl/register?native_login={bound}"), &cookie)?)
        .await?;
    assert_eq!(original.status(), StatusCode::OK);
    let fresh = original.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("guest cookie")?;
    let jar = format!("{cookie}; {fresh}");
    let verify = format!("/pl/verify-email?token={token}");
    let confirmation = app.clone().oneshot(get(&verify, &jar)?).await?;
    assert_eq!(confirmation.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(confirmation.into_body(), 131072)
            .await?
            .to_vec(),
    )?;
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or("csrf")?;
    let success = app
        .clone()
        .oneshot(
            Request::post(&verify)
                .header("cookie", &jar)
                .header("x-csrf-token", csrf)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(success.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(success.into_body(), 131072)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains(&format!("href=\"/pl/login?native_login={bound}\"")));
    let repeat = app.clone().oneshot(get(&verify, &jar)?).await?;
    assert_eq!(repeat.status(), StatusCode::OK);
    assert_eq!(
        app.oneshot(get(&verify, "")?).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    db.close().await
}
