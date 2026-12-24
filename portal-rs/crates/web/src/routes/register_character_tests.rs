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
    let token: String =
        sqlx::query_scalar("SELECT payload->>'token' FROM outbox WHERE kind='email.verify'")
            .fetch_one(&db.pool)
            .await?;
    let url = format!("/en/verify-email?token={token}");
    let preview = app
        .clone()
        .oneshot(Request::get(&url).body(Body::empty())?)
        .await?;
    assert_eq!(preview.status(), StatusCode::OK);
    let cookie = preview.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("verification session")?
        .to_owned();
    let html = String::from_utf8(
        axum::body::to_bytes(preview.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    let csrf = html
        .split_once("name=\"_csrf\" value=\"")
        .and_then(|(_, text)| text.split_once('"'))
        .ok_or("verification CSRF")?
        .0;
    for (password, status) in [
        ("", StatusCode::UNPROCESSABLE_ENTITY),
        ("long-test-password99", StatusCode::OK),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(&url)
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(serde_urlencoded::to_string([
                        ("_csrf", csrf),
                        ("password", password),
                    ])?))?,
            )
            .await?;
        assert_eq!(response.status(), status);
        let verified: bool = sqlx::query_scalar(
            "SELECT a.status='active' AND a.email_verified_at IS NOT NULL AND t.used_at IS NOT NULL
             FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id
             WHERE a.id=$1 AND t.token_hash=$2",
        )
        .bind(account)
        .bind(oteryn_identity::verify::token_hash(&token))
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(verified, status == StatusCode::OK);
    }
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT intent_json FROM character_commands WHERE id=$1")
            .bind(operation)
            .fetch_one(&db.pool)
            .await?,
        raw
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
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("password=long-test-password99"))
    };
    let refused = app.clone().oneshot(verification("bad")?).await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let verified = app.oneshot(verification(&csrf)?).await?;
    assert_eq!(verified.status(), StatusCode::OK);
    let replacement = verified.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("replacement session cookie")?;
    assert_ne!(replacement, registered);
    let (_, old_token) = registered.split_once('=').ok_or("signup session token")?;
    let (remembered, old_is_live, csrf_rotated): (bool, bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT FROM web_session_cookie_history h
                       JOIN web_sessions s ON s.session_id=h.successor_id
                       WHERE h.id_hash=sha256($1::bytea)),
                EXISTS(SELECT FROM web_sessions WHERE id_hash=sha256($1::bytea)),
                EXISTS(SELECT FROM web_sessions WHERE csrf_token<>$2)",
    )
    .bind(old_token.as_bytes())
    .bind(&csrf)
    .fetch_one(&db.pool)
    .await?;
    assert!(remembered);
    assert!(!old_is_live);
    assert!(csrf_rotated);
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
async fn world_that_leaves_the_vocation_to_the_game_queues_create_v3()
-> Result<(), Box<dyn std::error::Error>> {
    let mut worlds = [World {
        id: WORLD.parse()?,
        name: "Test World".into(),
        pvp: String::new(),
        location: String::new(),
        vocation_in_game: true,
    }];
    let fields = |vocation: &str| character::Fields {
        character_name: "aldric".into(),
        world: WORLD.into(),
        sex: "Female".into(),
        vocation: vocation.into(),
    };
    assert!(fields("Monk").selection(&worlds).is_none());
    assert!(fields("in-game").selection(&worlds).is_some());
    let selection = fields("").selection(&worlds).ok_or("in-game selection")?;
    worlds[0].vocation_in_game = false;
    for vocation in ["", "in-game"] {
        assert!(fields(vocation).selection(&worlds).is_none());
    }

    let (db, _) = setup(signup_settings(1)).await?;
    let mut tx = db.pool.begin().await?;
    let account =
        oteryn_identity::accounts::Accounts::create(&mut tx, "in-game@example.test", "hash", "en")
            .await?
            .ok_or("new account")?;
    character::enqueue(&mut tx, account.id, selection, 300)
        .await
        .map_err(|_| "enqueue")?;
    tx.commit().await?;
    let (raw, binding): (String, String) =
        sqlx::query_as("SELECT intent_json,binding_json FROM character_commands")
            .fetch_one(&db.pool)
            .await?;
    let intent: serde_json::Value = serde_json::from_str(&raw)?;
    let mut expected = include_str!(
        "../../../../../docs/contracts/fixtures/character-create-v3/intent-female.json"
    )
    .trim_end()
    .to_owned();
    let pinned: serde_json::Value = serde_json::from_str(&expected)?;
    for key in [
        "issuer_decision_id",
        "source_revision",
        "operation_id",
        "account_id",
        "target_world_id",
        "requested_name",
        "requested_sex",
        "issued_at_source",
        "expires_at_source",
    ] {
        expected = expected.replace(
            &format!("\"{key}\":{}", pinned[key]),
            &format!("\"{key}\":{}", intent[key]),
        );
    }
    assert_eq!(raw, expected);
    assert!(!binding.contains("requested_vocation"));
    db.close().await
}
