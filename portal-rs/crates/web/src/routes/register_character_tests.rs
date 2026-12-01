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
    submit_form_to(app, pool, address, character, "/en/register").await
}

async fn submit_form_to(
    app: &Router,
    pool: &sqlx::PgPool,
    address: &str,
    character: &str,
    path: &str,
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
        .oneshot(Request::post(path)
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
async fn postgres_character_signup_rolls_back_oauth_binding_with_the_create()
-> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "OTERYN_CHARACTER_OAUTH_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let test = "register::character_tests::postgres_character_signup_rolls_back_oauth_binding_with_the_create";
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, "1")
            .env("PORTAL_OAUTH_CONFIG", r#"{"enabled":true,"clients":[{"client_id":"native","redirect_uris":["http://127.0.0.1/callback"]}]}"#)
            .output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }
    let (db, app) = setup(signup_settings(5)).await?;
    let fields = concat!(
        "/oauth/authorize?response_type=code&client_id=native&scope=game%3Aticket",
        "&redirect_uri=http%3A%2F%2F127.0.0.1%3A50345%2Fcallback",
        "&state=character-signup-state",
        "&code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&code_challenge_method=S256",
    );
    let oauth = app
        .clone()
        .oneshot(
            Request::get(fields)
                .header("accept-language", "en")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(oauth.status(), StatusCode::SEE_OTHER);
    let login = oauth.headers()["location"].to_str()?;
    let attempt: oteryn_identity::AccountId = login
        .strip_prefix("/en/login?oauth_attempt=")
        .ok_or("signup continuation")?
        .parse()?;
    let register = format!("/en/register?oauth_attempt={attempt}");
    sqlx::query(
        "ALTER TABLE character_commands ADD CONSTRAINT test_block_signup_create CHECK(false)",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(
        submit_form_to(&app, &db.pool, "new", CHARACTER, &register).await?,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let sql = "SELECT signup_account FROM oauth_browser_attempts WHERE id=$1";
    assert_eq!(
        sqlx::query_scalar::<_, Option<oteryn_identity::AccountId>>(sql)
            .bind(attempt)
            .fetch_one(&db.pool)
            .await?,
        None
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE kind='email.verify'")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    sqlx::query("ALTER TABLE character_commands DROP CONSTRAINT test_block_signup_create")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        submit_form_to(&app, &db.pool, "new", CHARACTER, &register).await?,
        StatusCode::SEE_OTHER
    );
    let (account, token): (oteryn_identity::AccountId, String) = sqlx::query_as(
        "SELECT c.account_id,o.payload->>'token' FROM character_commands c JOIN outbox o
         ON o.payload->>'account_id'=c.account_id::text WHERE o.kind='email.verify'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, Option<oteryn_identity::AccountId>>(sql)
            .bind(attempt)
            .fetch_one(&db.pool)
            .await?,
        Some(account)
    );

    let url = format!("/en/verify-email?token={token}");
    let confirmation = app
        .clone()
        .oneshot(Request::get(&url).body(Body::empty())?)
        .await?;
    assert_eq!(confirmation.status(), StatusCode::OK);
    let guest = confirmation.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?;
    let guest = guest.to_owned();
    let html = String::from_utf8(
        axum::body::to_bytes(confirmation.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .ok_or("csrf")?;
    let confirmed = app
        .oneshot(
            Request::post(url)
                .header("cookie", guest)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}")))?,
        )
        .await?;
    assert_eq!(confirmed.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(confirmed.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains(&format!("href=\"{login}\"")));
    db.close().await
}
