use super::*;
use axum::extract::ConnectInfo;
use axum::{
    body::Body,
    http::{Request, header},
};
use std::net::SocketAddr;
use tower::ServiceExt;
#[path = "credentials_test_db.rs"]
mod database;
fn request(
    method: &str,
    path: &str,
    cookie: &str,
    csrf: &str,
    body: &str,
) -> Result<Request<Body>, Box<dyn std::error::Error>> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-csrf-token", csrf)
        .body(Body::from(body.to_owned()))?;
    request
        .extensions_mut()
        .insert(ConnectInfo("192.0.2.4:1234".parse::<SocketAddr>()?));
    Ok(request)
}
#[tokio::test]
async fn security_landing_preserves_the_language() {
    for (lang, target) in [
        (Language::Pl, "/pl/password/change"),
        (Language::En, "/en/password/change"),
    ] {
        let response = security_landing(Extension(lang)).await.into_response();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], target);
    }
}

#[test]
fn postgres_sudo_requires_totp_for_enrolled_account() -> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "PORTAL_SUDO_TOTP_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(sudo_totp_flow());
    }
    // The route reads its MFA key from the environment. Keep it local to this test process.
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "credentials_http::tests::postgres_sudo_requires_totp_for_enrolled_account",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{stderr}"
    );
    Ok(())
}

async fn sudo_totp_flow() -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('sudo-mfa@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(pool)
    .await?;
    let mfa = mfa::Mfa::configured(pool.clone())?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enrollment")?;
    let totp = totp_rs::Builder::new()
        .with_secret(totp_rs::Secret::try_from_base32(&enrollment.secret)?)
        .build()?;
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let period = totp.step();
    let enrollment_step = now()?.as_secs() / period;
    let enrollment_code = totp.generate(enrollment_step * period).to_string();
    mfa.confirm(id, "test password", &enrollment_code)
        .await?
        .ok_or("confirm enrollment")?;

    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    let hash: [u8; 32] = Sha256::digest(raw.as_bytes()).into();
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
             idle_expires_at,absolute_expires_at,authorization_generation)
         SELECT $1,id,$3,'test',now()+interval '1 hour',now()+interval '1 day',
             native_security_generation FROM accounts WHERE id=$2",
    )
    .bind(hash.as_slice())
    .bind(id)
    .bind(&csrf)
    .execute(pool)
    .await?;
    let service = configured_service(pool.clone()).ok_or("credentials configuration")?;
    let app = router(service.clone(), false, true, false);
    let cookie = format!("{}={raw}", session::COOKIE_NAME);
    let path = "/en/account/sudo?return_to=export";
    let post_sudo = async |body: &str| {
        let request = request("POST", path, &cookie, &csrf, body)?;
        Ok::<_, Box<dyn std::error::Error>>(app.clone().oneshot(request).await?)
    };
    let stored_grants = async || {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM web_sessions WHERE account_id=$1 AND sudo_until IS NOT NULL),
                    (SELECT count(*) FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed')",
        )
        .bind(id)
        .fetch_one(pool)
        .await
    };

    let response = post_sudo("current_password=test+password").await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], path, "missing TOTP");
    assert_eq!(stored_grants().await?, (0, 0), "missing TOTP");

    // Exclude the verifier's adjacent counters and allow for a rollover during the request.
    let step = now()?.as_secs() / period;
    let nearby_codes: Vec<_> = (step - 1..=step + 2)
        .map(|step| totp.generate(step * period).to_string())
        .collect();
    let wrong_code = (0..=nearby_codes.len())
        .map(|code| format!("{code:06}"))
        .find(|code| !nearby_codes.contains(code))
        .ok_or("incorrect TOTP fixture")?;
    let response = post_sudo(&format!("current_password=test+password&totp={wrong_code}")).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], path, "incorrect TOTP");
    assert_eq!(stored_grants().await?, (0, 0), "incorrect TOTP");

    let response = post_sudo("current_password=test+password&totp=invalid").await?;
    assert_eq!(response.headers()[header::LOCATION], path);
    assert_eq!(stored_grants().await?, (0, 0));

    let fresh_step = (now()?.as_secs() / period).max(enrollment_step + 1);
    let code = totp.generate(fresh_step * period);
    let response = post_sudo(&format!("current_password=test+password&totp={code}")).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/en/account/privacy/export"
    );
    assert_eq!(stored_grants().await?, (1, 1));
    let rotated = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("rotated cookie")?;
    let rotated_raw = rotated.split_once('=').ok_or("invalid cookie")?.1;
    assert_eq!(
        service.require_sudo(&Sha256::digest(rotated_raw)).await?,
        Some(id)
    );
    assert_eq!(service.require_sudo(&hash).await?, None);
    let rotated_hash = Sha256::digest(rotated_raw);
    let method: String = sqlx::query_scalar(
        "SELECT data->'sudo_proof'->>'method' FROM web_sessions WHERE id_hash=$1",
    )
    .bind(rotated_hash.as_slice())
    .fetch_one(pool)
    .await?;
    assert_eq!(method, "password_totp");
    for mutation in [
        "UPDATE web_sessions SET sudo_until=sudo_until-interval '1 second' WHERE id_hash=$1",
        "UPDATE web_sessions SET data=jsonb_set(data,'{sudo_proof,method}',to_jsonb('password'::text)) WHERE id_hash=$1",
        "UPDATE web_sessions SET data=data-'sudo_proof' WHERE id_hash=$1",
    ] {
        let mut tx = pool.begin().await?;
        sqlx::query(mutation)
            .bind(rotated_hash.as_slice())
            .execute(&mut *tx)
            .await?;
        assert_eq!(
            credentials::player_sudo(&mut *tx, &rotated_hash).await?,
            None
        );
        tx.rollback().await?;
    }
    assert_eq!(service.require_sudo(&rotated_hash).await?, Some(id));
    db.close().await
}

#[test]
fn postgres_public_mfa_confirmation_returns_with_fresh_session()
-> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "PORTAL_MFA_SUDO_RETURN_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(public_mfa_confirmation_flow());
    }
    if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
        eprintln!(
            "SKIPPED public MFA confirmation PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset"
        );
        return Ok(());
    }
    // Set process-wide native device flags in an isolated child.
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "credentials_http::tests::postgres_public_mfa_confirmation_returns_with_fresh_session",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("APP_ENV", "testing")
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        .env("OTERYN_ACCOUNT_MFA", "true")
        .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .env("OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED", "true")
        .env("OTERYN_PANEL_NATIVE_DEVICES_ENABLED", "true")
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{stderr}"
    );
    Ok(())
}

async fn public_mfa_confirmation_flow() -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let service = configured_service(db.pool.clone()).ok_or("credentials configuration")?;
    let app = crate::mfa_http::configured(
        router(service.clone(), false, true, false),
        db.pool.clone(),
        None,
    )
    .await?;
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('mfa-return@example.test',$1,'active','pl',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(&db.pool)
    .await?;
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    let hash = Sha256::digest(raw.as_bytes()).to_vec();
    let cookie = format!("{}={raw}", session::COOKIE_NAME);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
             idle_expires_at,absolute_expires_at,authorization_generation)
         SELECT $1,id,$3,'test',now()+interval '1 hour',now()+interval '1 day',
             native_security_generation FROM accounts WHERE id=$2",
    )
    .bind(&hash)
    .bind(id)
    .bind(&csrf)
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO device_sessions(id,account_id,client_id,enrollment_token_id,game_generation,
             native_generation,absolute_expires_at,idle_expires_at,persistence_class)
         SELECT uuidv7(),id,uuidv7(),'mfa-return-test',game_auth_generation,native_security_generation,
             extract(epoch FROM now())::bigint+3600,extract(epoch FROM now())::bigint+1800,'remembered'
         FROM accounts WHERE id=$1",
    )
    .bind(id)
    .execute(&db.pool)
    .await?;

    let settings_path = "/pl/mfa";
    let sudo_path = "/pl/account/sudo?return_to=mfa";
    let get_page = async |path: &str, cookie: &str| -> Result<String, Box<dyn std::error::Error>> {
        let response = app
            .clone()
            .oneshot(request("GET", path, cookie, "", "")?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 32768).await?;
        Ok(String::from_utf8(bytes.to_vec())?)
    };
    let post_confirmation = async |path: &str, token: &str, password: &str| {
        let mut request = request(
            "POST",
            path,
            &cookie,
            "",
            &format!("current_password={password}&_csrf={token}"),
        )?;
        request.headers_mut().remove("x-csrf-token");
        Ok::<_, Box<dyn std::error::Error>>(app.clone().oneshot(request).await?)
    };
    let html = get_page(settings_path, &cookie).await?;
    assert!(html.contains(&format!("href=\"{sudo_path}\"")));
    let html = get_page(sudo_path, &cookie).await?;
    assert!(html.contains("href=\"/pl/mfa\""));
    assert!(html.contains(&format!("name=\"_csrf\" value=\"{csrf}\"")));

    for (path, token, password, status) in [
        (
            "/pl/account/sudo?return_to=%2Fpl%2Fmfa",
            csrf.as_str(),
            "test+password",
            StatusCode::BAD_REQUEST,
        ),
        (sudo_path, "", "test+password", StatusCode::FORBIDDEN),
        (sudo_path, csrf.as_str(), "wrong", StatusCode::FOUND),
    ] {
        let response = post_confirmation(path, token, password).await?;
        assert_eq!(response.status(), status);
        if status == StatusCode::FOUND {
            assert_eq!(response.headers()[header::LOCATION], sudo_path);
        }
        assert_eq!(service.require_sudo(&hash).await?, None);
    }
    let response = post_confirmation(sudo_path, &csrf, "test+password").await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response.headers()[header::LOCATION].to_str()?;
    assert_eq!(location, settings_path);
    let new_cookie = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("rotated cookie")?;
    assert_ne!(new_cookie, cookie);
    assert_eq!(service.require_sudo(&hash).await?, None);
    let new_hash: [u8; 32] = Sha256::digest(
        new_cookie
            .split_once('=')
            .ok_or("invalid cookie")?
            .1
            .as_bytes(),
    )
    .into();
    assert_eq!(service.require_sudo(&new_hash).await?, Some(id));
    let html = get_page(location, new_cookie).await?;
    let new_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
            .bind(new_hash.as_slice())
            .fetch_one(&db.pool)
            .await?;
    assert_ne!(new_csrf, csrf);
    let (_, native_form) = html
        .split_once("action=\"/pl/mfa/native-devices\"")
        .ok_or("missing native device form")?;
    let (native_form, _) = native_form.split_once("</form>").ok_or("unclosed form")?;
    assert!(native_form.contains(&format!("name=\"_csrf\" value=\"{new_csrf}\"")));
    db.close().await?;
    Ok(())
}

/// Cache a complete range for `password` so the change makes no range request.
async fn cache_range(
    pool: &sqlx::PgPool,
    password: &str,
    breached: bool,
) -> Result<(), sqlx::Error> {
    let digest = oteryn_identity::breach::sha1_hex(password);
    let suffixes: Vec<&str> = if breached {
        vec![&digest[5..]]
    } else {
        Vec::new()
    };
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,$2,now()+interval '1 hour',true,pg_current_xact_id()) ON CONFLICT(prefix) DO UPDATE SET suffixes=$2,expires_at=now()+interval '1 hour',complete=true,complete_xact=pg_current_xact_id()")
        .bind(&digest[..5])
        .bind(suffixes)
        .execute(pool)
        .await?;
    Ok(())
}
#[tokio::test]
async fn postgres_sudo_rotation_csrf_refusal_and_expiry() -> Result<(), Box<dyn std::error::Error>>
{
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = db.pool.clone();
    cache_range(&pool, "next password", false).await?;
    cache_range(&pool, "breached password", true).await?;
    let password = oteryn_identity::password::hash("test password")?;
    let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(format!("{}@example.test",uuid::Uuid::now_v7())).bind(password).fetch_one(&pool).await?;
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    let hash = Sha256::digest(raw.as_bytes()).to_vec();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))").bind(&hash).bind(id).bind(&csrf).execute(&pool).await?;
    let mut service = Credentials {
        pool: pool.clone(),
        enabled: true,
        revoker: Arc::new(credentials::UnavailableRevoker),
        notifications: Arc::new(oteryn_notify::Notifications {
            pool: pool.clone(),
            accounts: Arc::new(AccountState(Accounts { pool: pool.clone() })),
            unsubscribe: oteryn_notify::Unsubscribe::new(
                vec![7; 32],
                "https://example.test/unsubscribe".into(),
            )
            .map_err(|e| e.to_string())?,
        }),
    };
    let cookie = format!("{}={raw}", session::COOKIE_NAME);
    let disabled = router(
        Credentials {
            enabled: false,
            ..service.clone()
        },
        false,
        true,
        false,
    );
    for prefix in ["", "/pl", "/en"] {
        let path = format!("{prefix}/account/security/native-devices");
        for method in ["GET", "POST"] {
            let response = disabled
                .clone()
                .oneshot(request(method, &path, &cookie, &csrf, "")?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }
    // Stamp the confirmation on the database clock after a delayed write.
    sqlx::raw_sql(
        "CREATE FUNCTION stamp_sudo_confirmation() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_sleep(0.02);
             NEW.created_at = clock_timestamp();
             RETURN NEW;
         END $$;
         CREATE TRIGGER stamp_sudo_confirmation BEFORE INSERT ON credential_security_events
         FOR EACH ROW WHEN (NEW.kind='sudo_confirmed') EXECUTE FUNCTION stamp_sudo_confirmation()",
    )
    .execute(&pool)
    .await?;
    let app = router(service.clone(), false, true, false);
    let malformed = "/en/account/sudo?return_to=https%3A%2F%2Fexample.invalid";
    for method in ["GET", "POST"] {
        let response = app
            .clone()
            .oneshot(request(
                method,
                malformed,
                &cookie,
                &csrf,
                "current_password=test+password",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(service.require_sudo(&hash).await?, None);
    }
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/en/account/sudo?return_to=export",
                &cookie,
                "",
                "current_password=test+password"
            )?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/en/account/sudo?return_to=export",
                &cookie,
                &csrf,
                "current_password=wrong"
            )?)
            .await?
            .status(),
        StatusCode::FOUND
    );
    let response = app
        .clone()
        .oneshot(request("GET", "/en/password/change", &cookie, "", "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 20000)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains("Change password"));
    assert!(html.contains("name=\"_csrf\""));
    let mut rotated = cookie;
    let mut hash = hash;
    let mut next_csrf = csrf.clone();
    for (path, destination) in [
        ("/en/account/sudo", "/en/account/security"),
        (
            "/en/account/sudo?return_to=export",
            "/en/account/privacy/export",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                path,
                &rotated,
                &next_csrf,
                "current_password=test+password",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], destination);
        let new_cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .ok_or("missing cookie")?
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing cookie")?
            .to_owned();
        assert_ne!(new_cookie, rotated);
        assert_eq!(service.require_sudo(&hash).await?, None);
        rotated = new_cookie;
        let raw = rotated.split_once('=').ok_or("invalid cookie")?.1;
        hash = Sha256::digest(raw.as_bytes()).to_vec();
        assert_eq!(service.require_sudo(&hash).await?, Some(id));
        let deadline_from_db: bool = sqlx::query_scalar(
            "SELECT s.sudo_until >= e.created_at + interval '15 minutes'
             FROM web_sessions s JOIN credential_security_events e USING(account_id)
             WHERE s.id_hash=$1 AND e.kind='sudo_confirmed' ORDER BY e.created_at DESC LIMIT 1",
        )
        .bind(&hash)
        .fetch_one(&pool)
        .await?;
        assert!(deadline_from_db);
        let password_grant: bool = sqlx::query_scalar(
            "SELECT data->'sudo_proof'=jsonb_build_object('method','password',
                'verified_at',extract(epoch FROM sudo_until)-900) FROM web_sessions WHERE id_hash=$1",
        ).bind(&hash).fetch_one(&pool).await?;
        assert!(password_grant);
        let new_csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(&hash)
                .fetch_one(&pool)
                .await?;
        assert_ne!(new_csrf, next_csrf);
        next_csrf = new_csrf;
    }
    assert_eq!(app.clone().oneshot(request("POST","/en/password/change",&rotated,&next_csrf,"current_password=test+password&password=next+password&password_confirmation=next+password")?).await?.status(),StatusCode::SERVICE_UNAVAILABLE);
    sqlx::query("UPDATE web_sessions SET sudo_until=now() WHERE id_hash=$1")
        .bind(&hash)
        .execute(&pool)
        .await?;
    assert_eq!(service.require_sudo(&hash).await?, None);
    // Advance explicitly to a fresh, frozen bucket before filling its quota.
    let window = NamedPolicy::IdentitySecurityMutation.window_seconds();
    sqlx::query("UPDATE audit_rate_clock SET instant=instant+$1::bigint*interval '1 second'")
        .bind(window)
        .execute(&pool)
        .await?;
    for _ in 0..10 {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/en/account/sudo",
                &rotated,
                &next_csrf,
                "current_password=wrong",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
    }
    assert_eq!(
        app.oneshot(request(
            "POST",
            "/en/account/sudo",
            &rotated,
            &next_csrf,
            "current_password=test+password"
        )?)
        .await?
        .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    service.revoker = Arc::new(TestRevoker);
    let success = router(service, false, true, false);
    // A breached new password is refused with its own message and changes nothing.
    let response = success.clone().oneshot(request("POST","/en/password/change",&rotated,&next_csrf,"current_password=test+password&password=breached+password&password_confirmation=breached+password")?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .ok_or("missing redirect")?,
        "/en/password/change"
    );
    let response = success
        .clone()
        .oneshot(request("GET", "/en/password/change", &rotated, "", "")?)
        .await?;
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 20000)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains("This new password appears in known data breaches."));
    let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert!(oteryn_identity::password::verify("test password", &stored));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    let second: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id",
    )
    .bind(format!("{}@example.test", uuid::Uuid::now_v7()))
    .bind(&stored)
    .fetch_one(&pool)
    .await?;
    let second_raw = "c".repeat(64);
    let second_cookie = format!("{}={second_raw}", session::COOKIE_NAME);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))",
    )
    .bind(Sha256::digest(second_raw.as_bytes()).to_vec())
    .bind(second)
    .bind(&csrf)
    .execute(&pool)
    .await?;
    for (method, account, cookie, token, status) in [
        ("POST", id, &rotated, &next_csrf, StatusCode::FOUND),
        ("PUT", second, &second_cookie, &csrf, StatusCode::SEE_OTHER),
    ] {
        let response = success
            .clone()
            .oneshot(request(
                method,
                "/en/password/change",
                cookie,
                token,
                "current_password=test+password&password=next+password&password_confirmation=next+password",
            )?)
            .await?;
        assert_eq!(response.status(), status);
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .ok_or("missing redirect")?,
            "/login"
        );
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
                .bind(account)
                .fetch_one(&pool)
                .await?;
        assert_eq!(count, 0);
    }
    db.close().await?;
    Ok(())
}

// Test-only seam: no OAuth or device modules are registered in this HTTP harness.
struct TestRevoker;
impl credentials::AuthorizationRevoker for TestRevoker {
    fn revoke<'a>(
        &'a self,
        _: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        _: uuid::Uuid,
    ) -> credentials::EffectFuture<'a> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn audit02_sudo_uses_one_connection_and_preserves_retry_after()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let path: String = sqlx::query_scalar("SHOW search_path")
        .fetch_one(&db.pool)
        .await?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('sudo-audit@example.test',$1,'active','en',now()) RETURNING id").bind(oteryn_identity::password::hash("test password")?).fetch_one(&pool).await?;
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'audit',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&pool).await?;
    let service = Credentials {
        pool: pool.clone(),
        enabled: true,
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(
            oteryn_identity::sessions::security_notifications(pool.clone())
                .map_err(|e| e.to_string())?,
        ),
    };
    let app = router(service, false, true, false);
    let cookie = format!("{}={raw}", session::COOKIE_NAME);
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        app.clone().oneshot(request(
            "POST",
            "/en/account/sudo",
            &cookie,
            &csrf,
            "current_password=test+password",
        )?),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::FOUND);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let hash = Sha256::digest(cookie.split_once('=').ok_or("cookie")?.1.as_bytes()).to_vec();
    let csrf: String = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
        .bind(hash)
        .fetch_one(&pool)
        .await?;
    // Charge the same source/account policy to its boundary, then assert the real route.
    let mut keys = Keys::source("192.0.2.4".parse()?);
    keys.account = Some(id.to_string());
    let limiter = RateLimiter::new(pool.clone());
    for _ in 1..NamedPolicy::IdentitySecurityMutation.limit() {
        limiter
            .check(NamedPolicy::IdentitySecurityMutation, &[keys.clone()])
            .await
            .map_err(|_| "limiter")?;
    }
    let response = app
        .oneshot(request(
            "POST",
            "/en/account/sudo",
            &cookie,
            &csrf,
            "current_password=test+password",
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        response
            .headers()
            .get(header::RETRY_AFTER)
            .ok_or("retry")?
            .to_str()?
            .parse::<u64>()?
            > 0
    );
    pool.close().await;
    db.close().await
}

#[tokio::test]
async fn audit02_sudo_succeeds_when_sixteen_requests_fill_pool()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let path: String = sqlx::query_scalar("SHOW search_path")
        .fetch_one(&db.pool)
        .await?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(16)
        .acquire_timeout(std::time::Duration::from_secs(3))
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let service = Credentials {
        pool: pool.clone(),
        enabled: true,
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(
            oteryn_identity::sessions::security_notifications(pool.clone())
                .map_err(|e| e.to_string())?,
        ),
    };
    let app = router(service, false, true, false);
    let password = oteryn_identity::password::hash("test password")?;
    let mut requests = Vec::new();
    for n in 1..=16 {
        let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(format!("sudo-{n}@example.test")).bind(&password).fetch_one(&pool).await?;
        let raw = format!("{n:064x}");
        let csrf = "c".repeat(64);
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'audit',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&pool).await?;
        requests.push(request(
            "POST",
            "/en/account/sudo",
            &format!("{}={raw}", session::COOKIE_NAME),
            &csrf,
            "current_password=test+password",
        )?);
    }
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut tasks = Vec::new();
    for request in requests {
        let app = app.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            app.oneshot(request).await
        }));
    }
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for task in tasks {
            assert_eq!(task.await??.status(), StatusCode::FOUND);
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await??;
    pool.close().await;
    db.close().await
}

#[tokio::test]
async fn audit3_sudo_trusted_proxy_shares_client_security_budget()
-> Result<(), Box<dyn std::error::Error>> {
    let started = std::time::Instant::now();
    let db = database::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required for this regression")?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('proxy-audit@example.test',$1,'active','en',now()) RETURNING id").bind(oteryn_identity::password::hash("test password")?).fetch_one(&db.pool).await?;
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'audit',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&db.pool).await?;
    let service = Credentials {
        pool: db.pool.clone(),
        enabled: true,
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(
            oteryn_identity::sessions::security_notifications(db.pool.clone())
                .map_err(|e| e.to_string())?,
        ),
    };
    let mut limiter = RateLimiter::new(db.pool.clone());
    limiter.trusted_proxies = oteryn_web::ratelimit::TrustedProxies::parse("192.0.2.4")
        .map_err(|_| "proxy configuration")?;
    let mut keys = Keys::source("203.0.113.72".parse()?);
    keys.account = Some(id.to_string());
    // Fill adjacent fixed windows so dispatch cannot race a window rollover.
    for policy in [
        NamedPolicy::IdentitySecurityMutation,
        NamedPolicy::IdentityPasswordChange,
    ] {
        limiter
            .check(policy, &[keys.clone()])
            .await
            .map_err(|_| "charge")?;
    }
    sqlx::query("UPDATE web_rate_limits SET count=100000")
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count) SELECT limiter_name,key_hash,window_start+interval '60 seconds',count FROM web_rate_limits ON CONFLICT DO NOTHING").execute(&db.pool).await?;
    let app = router(service, false, true, false).layer(Extension(limiter));
    for (method, path, body) in [
        ("POST", "/en/account/sudo", "current_password=wrong"),
        ("POST", "/en/password/change", "current_password=wrong"),
        ("PUT", "/en/password/change", "current_password=wrong"),
        (
            "POST",
            "/en/account/security/native-devices",
            "family=invalid",
        ),
    ] {
        let mut req = request(
            method,
            path,
            &format!("{}={raw}", session::COOKIE_NAME),
            &csrf,
            body,
        )?;
        req.headers_mut()
            .insert("x-forwarded-for", "203.0.113.72".parse()?);
        assert_eq!(
            app.clone().oneshot(req).await?.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    db.close().await?;
    eprintln!(
        "PG audit3_sudo_trusted_proxy_shares_client_security_budget: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn closure_sudo_works_without_credentials_for_intake_and_pending_cancellation()
-> Result<(), Box<dyn std::error::Error>> {
    check_closure_sudo_with_credentials_mode(false).await
}

#[tokio::test]
async fn closure_sudo_keeps_the_intake_gate_with_general_credentials_enabled()
-> Result<(), Box<dyn std::error::Error>> {
    check_closure_sudo_with_credentials_mode(true).await
}

async fn check_closure_sudo_with_credentials_mode(
    credentials_enabled: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::account_lifecycle_http;
    use oteryn_identity::termination::{self, Terminations};

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let mut service = configured_service(pool.clone()).ok_or("credentials service unavailable")?;
    service.enabled = credentials_enabled;
    let closure_path = "/en/account/privacy/delete";
    let sudo_path = "/en/account/sudo?return_to=closure";
    let csrf = "b".repeat(64);

    for intake in [true, false] {
        let account: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active','en',now()) RETURNING id",
        )
        .bind(format!("closure-sudo-{intake}@example.test"))
        .bind(oteryn_identity::password::hash("test password")?)
        .fetch_one(pool)
        .await?;
        let raw = oteryn_identity::mfa::random_token()?;
        let hash = Sha256::digest(raw.as_bytes()).to_vec();
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'closure sudo',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))",
        )
        .bind(&hash)
        .bind(account)
        .bind(&csrf)
        .execute(pool)
        .await?;
        let cookie = format!("{}={raw}", session::COOKIE_NAME);
        let terminations = Terminations::new(
            pool.clone(),
            termination::Config {
                enabled: intake,
                ..Default::default()
            },
            Arc::new(account_lifecycle_http::TerminationBoundary),
        )?;
        let app = router(service.clone(), intake, true, intake).merge(
            account_lifecycle_http::router(pool.clone(), terminations.clone(), intake, intake),
        );

        if !intake {
            for (method, path, body) in [
                ("GET", closure_path, ""),
                ("GET", sudo_path, ""),
                ("POST", sudo_path, ""),
                ("POST", sudo_path, "current_password=test+password"),
            ] {
                let response = app
                    .clone()
                    .oneshot(request(method, path, &cookie, &csrf, body)?)
                    .await?;
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
            }
            sqlx::query(
                "INSERT INTO account_terminations(account_id,scheduled_for)
                 VALUES($1,now()+interval '7 days')",
            )
            .bind(account)
            .execute(pool)
            .await?;
        }

        let response = app
            .clone()
            .oneshot(request("GET", sudo_path, &cookie, &csrf, "")?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "closure sudo GET");

        let page = app
            .clone()
            .oneshot(request("GET", closure_path, &cookie, &csrf, "")?)
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = axum::body::to_bytes(page.into_body(), 65536).await?;
        assert!(std::str::from_utf8(&html)?.contains(&format!("href=\"{sudo_path}\"")));

        for (method, path, proof, body, expected) in [
            (
                "GET",
                "/en/password/change",
                csrf.as_str(),
                "",
                StatusCode::NOT_FOUND,
            ),
            (
                "GET",
                "/en/account/sudo?return_to=export",
                csrf.as_str(),
                "",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                "/en/account/sudo?return_to=export",
                csrf.as_str(),
                "current_password=test+password",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                sudo_path,
                csrf.as_str(),
                "",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "POST",
                sudo_path,
                "",
                "current_password=test+password",
                StatusCode::FORBIDDEN,
            ),
            (
                "POST",
                sudo_path,
                csrf.as_str(),
                "current_password=wrong",
                StatusCode::FOUND,
            ),
        ] {
            if credentials_enabled && path != sudo_path {
                continue;
            }
            let response = app
                .clone()
                .oneshot(request(method, path, &cookie, proof, body)?)
                .await?;
            assert_eq!(response.status(), expected, "{method} {path}");
            if body == "current_password=wrong" {
                assert_eq!(response.headers()[header::LOCATION], sudo_path);
            }
        }

        let unconfirmed: bool =
            sqlx::query_scalar("SELECT sudo_until IS NULL FROM web_sessions WHERE id_hash=$1")
                .bind(&hash)
                .fetch_one(pool)
                .await?;
        assert!(unconfirmed);
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                sudo_path,
                &cookie,
                &csrf,
                "current_password=test+password",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], closure_path);
        let (confirmed, next_csrf): (bool, String) = sqlx::query_as(
            "SELECT sudo_until>clock_timestamp() AND id_hash<>$2, csrf_token
             FROM web_sessions WHERE account_id=$1",
        )
        .bind(account)
        .bind(&hash)
        .fetch_one(pool)
        .await?;
        assert!(confirmed);
        assert_ne!(next_csrf, csrf);
        if !intake {
            let rotated = response.headers()[header::SET_COOKIE]
                .to_str()?
                .split(';')
                .next()
                .ok_or("missing rotated session cookie")?;
            let mut cancellation = request(
                "POST",
                "/en/account/privacy/delete/cancel",
                rotated,
                "",
                &format!("_csrf={next_csrf}&current_password=test+password"),
            )?;
            cancellation.headers_mut().remove("x-csrf-token");
            let response = app.oneshot(cancellation).await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert!(!terminations.has_pending(account).await?);
        }
    }
    db.close().await
}

#[tokio::test]
async fn closure_sudo_denies_credential_routes_when_only_closure_is_available()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let service = Credentials {
        pool: pool.clone(),
        enabled: false,
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(
            oteryn_identity::sessions::security_notifications(pool.clone())
                .map_err(|error| error.to_string())?,
        ),
    };
    let path = "/en/account/sudo?return_to=closure";
    let csrf = "b".repeat(64);
    for intake in [true, false] {
        let id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active','en',now()) RETURNING id",
        )
        .bind(format!("closure-sudo-{intake}@example.test"))
        .bind(oteryn_identity::password::hash("test password")?)
        .fetch_one(pool)
        .await?;
        let raw = uuid::Uuid::now_v7().simple().to_string().repeat(2);
        let hash = Sha256::digest(raw.as_bytes()).to_vec();
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'closure sudo',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))")
            .bind(&hash).bind(id).bind(&csrf).execute(pool).await?;
        let cookie = format!("{}={raw}", session::COOKIE_NAME);
        let app = router(service.clone(), intake, true, intake);
        if !intake {
            let response = app
                .clone()
                .oneshot(request("GET", path, &cookie, &csrf, "")?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '7 days')")
                .bind(id).execute(pool).await?;
        }
        for (method, path, proof, body, expected) in [
            ("GET", path, csrf.as_str(), "", StatusCode::OK),
            (
                "GET",
                "/en/password/change",
                csrf.as_str(),
                "",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                "/en/account/sudo?return_to=export",
                csrf.as_str(),
                "current_password=test+password",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                path,
                "",
                "current_password=test+password",
                StatusCode::FORBIDDEN,
            ),
            (
                "POST",
                path,
                csrf.as_str(),
                "current_password=wrong",
                StatusCode::FOUND,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(request(method, path, &cookie, proof, body)?)
                .await?;
            assert_eq!(response.status(), expected, "{method} {path}");
        }
        let unconfirmed: bool =
            sqlx::query_scalar("SELECT sudo_until IS NULL FROM web_sessions WHERE id_hash=$1")
                .bind(&hash)
                .fetch_one(pool)
                .await?;
        assert!(unconfirmed);
        let response = app
            .oneshot(request(
                "POST",
                path,
                &cookie,
                &csrf,
                "current_password=test+password",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/en/account/privacy/delete"
        );
        let confirmed: bool = sqlx::query_scalar("SELECT sudo_until>clock_timestamp() AND id_hash<>$2 FROM web_sessions WHERE account_id=$1")
            .bind(id).bind(&hash).fetch_one(pool).await?;
        assert!(confirmed);
    }
    db.close().await
}

#[test]
fn staff_invites_confirmation_returns_to_the_invites_page() -> Result<(), Box<dyn std::error::Error>>
{
    let target = |path: &str| -> Result<String, Box<dyn std::error::Error>> {
        let (target, _, reference) =
            sudo_target(&path.parse()?).map_err(|status| status.to_string())?;
        Ok(sudo_destination(target, Language::Pl, reference, None))
    };
    assert_eq!(
        SudoReturn::StaffInvites(StaffInviteReturn::default()).sudo_path("pl"),
        "/pl/admin/roles/confirm?return_to=staff-invites"
    );
    assert_eq!(
        target("/pl/admin/roles/confirm?return_to=staff-invites")?,
        "/admin/staff-invites?lang=pl"
    );
    for roles in [
        "/pl/admin/roles/confirm",
        "/en/admin/roles/confirm?view=active",
    ] {
        assert_eq!(target(roles)?, "/admin/roles");
    }
    Ok(())
}

#[test]
fn staff_invite_confirmation_preserves_validated_filters() -> Result<(), Box<dyn std::error::Error>>
{
    let approval = uuid::Uuid::now_v7();
    let before = uuid::Uuid::now_v7();
    let confirmation = format!(
        "/pl/admin/roles/confirm?return_to=staff-invites&approval={approval}&before={before}"
    );
    let (target, _, reference) =
        sudo_target(&confirmation.parse()?).map_err(|status| status.to_string())?;
    assert_eq!(target.sudo_path("pl"), confirmation);
    assert_eq!(
        sudo_destination(target, Language::Pl, reference, None),
        format!("/admin/staff-invites?lang=pl&approval={approval}&before={before}")
    );
    for query in [
        "return_to=staff-invites&approval=invalid",
        "return_to=staff-invites&before=invalid",
        "return_to=https%3A%2F%2Foutside.example.test",
    ] {
        let uri = format!("/pl/admin/roles/confirm?{query}").parse()?;
        assert!(matches!(sudo_target(&uri), Err(StatusCode::BAD_REQUEST)));
    }
    Ok(())
}

#[tokio::test]
async fn postgres_credentials_destinations_follow_login_availability()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let pool = &db.pool;
    cache_range(pool, "next password", false).await?;
    let original = oteryn_identity::password::hash("test password")?;
    let service = Credentials {
        pool: pool.clone(),
        enabled: true,
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(
            oteryn_identity::sessions::security_notifications(pool.clone())
                .map_err(|error| error.to_string())?,
        ),
    };
    for (index, (lang, changed, unavailable)) in [
        (
            "en",
            "Your password has been changed",
            "Password sign-in is currently unavailable",
        ),
        (
            "pl",
            "Twoje hasło zostało zmienione",
            "Logowanie hasłem jest obecnie niedostępne",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let app = router(service.clone(), false, false, false);
        let path = format!("/{lang}/password/change");
        for path in [path.clone(), format!("/{lang}/account/sudo")] {
            let response = app
                .clone()
                .oneshot(request("GET", &path, "", "", "")?)
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(!response.headers().contains_key(header::LOCATION));
            let html = String::from_utf8(
                axum::body::to_bytes(response.into_body(), 200_000)
                    .await?
                    .to_vec(),
            )?;
            assert!(html.contains(unavailable));
            assert!(!html.contains(&format!("href=\"/{lang}/login\"")));

            let response = router(service.clone(), false, true, false)
                .oneshot(request("GET", &path, "", "", "")?)
                .await?;
            assert_eq!(response.status(), StatusCode::FOUND);
            assert_eq!(response.headers()[header::LOCATION], "/login");
        }
        let id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active',$3,now()) RETURNING id",
        )
        .bind(format!("credentials-{lang}@example.test"))
        .bind(&original)
        .bind(lang)
        .fetch_one(pool)
        .await?;
        let raw = format!("{:064x}", index + 1);
        let hash = Sha256::digest(raw.as_bytes()).to_vec();
        let csrf = "b".repeat(64);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
             VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))",
        ).bind(&hash).bind(id).bind(&csrf).execute(pool).await?;
        let cookie = format!("{}={raw}", session::COOKIE_NAME);
        let valid = "current_password=test+password&password=next+password&password_confirmation=next+password";
        let response = app
            .clone()
            .oneshot(request("POST", &path, &cookie, "wrong", valid)?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(pool)
            .await?;
        assert_eq!(stored, original);

        let response = app
            .clone()
            .oneshot(request("POST", &path, &cookie, &csrf, valid)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::LOCATION));
        assert!(
            response.headers()[header::SET_COOKIE]
                .to_str()?
                .contains("Max-Age=0")
        );
        let html = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains(changed));
        assert!(html.contains(unavailable));
        let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(pool)
            .await?;
        assert!(oteryn_identity::password::verify("next password", &stored));
        let sessions: i64 =
            sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
                .bind(id)
                .fetch_one(pool)
                .await?;
        assert_eq!(sessions, 0);
        let replay = app
            .oneshot(request("POST", &path, &cookie, &csrf, valid)?)
            .await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    }
    db.close().await
}

struct ClosureBrowser<'a> {
    pool: &'a sqlx::PgPool,
    lang: &'a str,
    owner: uuid::Uuid,
    cookie: String,
    csrf: String,
}

#[derive(Debug, PartialEq, Eq)]
struct ClosureSecurityState {
    quota: i64,
    confirmations: i64,
    sessions: Vec<Vec<u8>>,
}

impl<'a> ClosureBrowser<'a> {
    async fn new(pool: &'a sqlx::PgPool, lang: &'a str) -> TestResult<Self> {
        let owner = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active',$3,now()) RETURNING id",
        )
        .bind(format!("closure-browser-{lang}@example.test"))
        .bind(oteryn_identity::password::hash("test password")?)
        .bind(lang)
        .fetch_one(pool)
        .await?;
        let mut browser = Self {
            pool,
            lang,
            owner,
            cookie: String::new(),
            csrf: String::new(),
        };
        browser.sign_in().await?;
        Ok(browser)
    }

    async fn sign_in(&mut self) -> TestResult {
        let raw = oteryn_identity::mfa::random_token()?;
        self.csrf = oteryn_identity::mfa::random_token()?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
             VALUES($1,$2,$3,'closure browser',now()+interval '1 hour',now()+interval '1 day',
                    (SELECT native_security_generation FROM accounts WHERE id=$2))",
        )
        .bind(Sha256::digest(raw.as_bytes()).to_vec())
        .bind(self.owner)
        .bind(&self.csrf)
        .execute(self.pool)
        .await?;
        self.cookie = format!("{}={raw}", session::COOKIE_NAME);
        Ok(())
    }

    async fn send(
        &self,
        app: &Router,
        method: &str,
        path: &str,
        fields: &str,
    ) -> TestResult<Response> {
        let mut submission = request(
            method,
            &format!("/{}/{path}", self.lang),
            &self.cookie,
            "",
            &format!("_csrf={}{fields}", self.csrf),
        )?;
        submission.headers_mut().remove("x-csrf-token");
        Ok(app.clone().oneshot(submission).await?)
    }

    async fn adopt_rotation(&mut self, response: &Response) -> TestResult {
        self.cookie = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing rotated cookie")?
            .to_owned();
        self.csrf = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(self.owner)
            .fetch_one(self.pool)
            .await?;
        Ok(())
    }

    async fn durable_state(&self) -> TestResult<ClosureSecurityState> {
        let quota = sqlx::query_scalar(
            "SELECT coalesce(sum(count),0)::bigint FROM web_rate_limits
             WHERE limiter_name='identity-security-mutation'",
        )
        .fetch_one(self.pool)
        .await?;
        let confirmations = sqlx::query_scalar(
            "SELECT count(*) FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed'",
        )
        .bind(self.owner)
        .fetch_one(self.pool)
        .await?;
        let sessions = sqlx::query_scalar(
            "SELECT id_hash FROM web_sessions WHERE account_id=$1 ORDER BY id_hash",
        )
        .bind(self.owner)
        .fetch_all(self.pool)
        .await?;
        Ok(ClosureSecurityState {
            quota,
            confirmations,
            sessions,
        })
    }
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const CLOSURE: &str = "account/privacy/delete";
const CANCEL: &str = "account/privacy/delete/cancel";
const CLOSURE_SUDO: &str = "account/sudo?return_to=closure";
const PASSWORD: &str = "&current_password=test+password";

fn closure_services(
    pool: &sqlx::PgPool,
    intake: bool,
    game: bool,
) -> TestResult<oteryn_identity::termination::Terminations> {
    use crate::account_lifecycle_http::TerminationBoundary;
    use oteryn_identity::termination::{self, game_closure::runtime};
    let local = Arc::new(TerminationBoundary);
    let config = runtime::Config::load(|key| match key {
        "PORTAL_ACCOUNT_CLOSURE_ENABLED" => Some(game.to_string()),
        "PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION" => Some("3".into()),
        _ => None,
    })?;
    let boundary: Arc<dyn termination::Boundary> = match config.boundary(local.clone(), true)? {
        Some(boundary) => boundary,
        None => local,
    };
    Ok(termination::Terminations::new(
        pool.clone(),
        termination::Config {
            enabled: intake,
            ..Default::default()
        },
        boundary,
    )?)
}

fn closure_app(
    pool: &sqlx::PgPool,
    intake: bool,
    game: bool,
    credentials: bool,
) -> TestResult<Router> {
    let mut service = configured_service(pool.clone()).ok_or("credentials service unavailable")?;
    service.enabled = credentials;
    Ok(
        router(service, intake, true, game).merge(crate::account_lifecycle_http::router(
            pool.clone(),
            closure_services(pool, intake, game)?,
            game,
            true,
        )),
    )
}

#[tokio::test]
async fn closure_sudo_and_cancel_follow_worker_close_across_rollback() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mut browser = ClosureBrowser::new(&db.pool, "en").await?;
    let intake = closure_app(&db.pool, true, true, false)?;
    let confirmed = browser
        .send(&intake, "POST", CLOSURE_SUDO, PASSWORD)
        .await?;
    assert_eq!(confirmed.status(), StatusCode::FOUND);
    browser.adopt_rotation(&confirmed).await?;
    let bad_request = browser.send(&intake, "POST", CLOSURE, PASSWORD).await?;
    assert_eq!(bad_request.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let accepted = browser
        .send(
            &intake,
            "POST",
            CLOSURE,
            &format!("{PASSWORD}&confirmation=TERMINATE"),
        )
        .await?;
    assert_eq!(accepted.status(), StatusCode::SEE_OTHER);
    let termination: uuid::Uuid = sqlx::query_scalar(
        "UPDATE account_terminations SET created_at=now()-interval '15 days',
             scheduled_for=now()-interval '1 day' WHERE account_id=$1 RETURNING id",
    )
    .bind(browser.owner)
    .fetch_one(&db.pool)
    .await?;
    browser.sign_in().await?;

    let paused_intake = closure_app(&db.pool, false, true, false)?;
    let tab = browser
        .send(&paused_intake, "GET", CLOSURE_SUDO, "")
        .await?;
    assert_eq!(tab.status(), StatusCode::OK);
    let worker = closure_services(&db.pool, true, true)?;
    let rolled_back = closure_app(&db.pool, false, false, false)?;
    // Main's worker skips locked accounts, so the sudo request is held at the
    // credential writer lock after its first availability read instead.
    let mut hold = db.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('admin-control-http',0))")
        .execute(&mut *hold)
        .await?;
    let before_race = browser.durable_state().await?;
    let submit = browser.send(&rolled_back, "POST", CLOSURE_SUDO, PASSWORD);
    let issue = async {
        wait_for_account_lock(
            &db.pool,
            "SELECT pg_advisory_xact_lock(hashtextextended('admin-control-http'%",
        )
        .await?;
        let issued = worker.run_worker(10).await;
        hold.commit().await?;
        Ok::<_, Box<dyn std::error::Error>>(issued?)
    };
    let (stale, issued) = tokio::join!(submit, issue);
    issued?;
    assert_eq!(stale?.status(), StatusCode::NOT_FOUND);
    let after_race = browser.durable_state().await?;
    assert_eq!(after_race.confirmations, before_race.confirmations);
    assert_eq!(after_race.sessions, before_race.sessions);
    let close_operation = || async {
        sqlx::query_scalar::<_, uuid::Uuid>(
            "SELECT close_operation_id FROM plat3_closure_work WHERE termination_id=$1",
        )
        .bind(termination)
        .fetch_one(&db.pool)
        .await
    };
    let issued = close_operation().await?;
    worker.run_worker(10).await?;
    assert_eq!(close_operation().await?, issued);

    let page = browser.send(&rolled_back, "GET", CLOSURE, "").await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = axum::body::to_bytes(page.into_body(), 65536).await?;
    let html = std::str::from_utf8(&html)?;
    assert!(!html.contains(CLOSURE_SUDO));
    assert!(!html.contains(CANCEL));
    let before = browser.durable_state().await?;
    for (method, path, fields, expected) in [
        ("GET", CLOSURE_SUDO, "", StatusCode::NOT_FOUND),
        ("POST", CLOSURE_SUDO, PASSWORD, StatusCode::NOT_FOUND),
        ("POST", CANCEL, "", StatusCode::SERVICE_UNAVAILABLE),
        ("POST", CANCEL, PASSWORD, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let response = browser.send(&rolled_back, method, path, fields).await?;
        assert_eq!(response.status(), expected, "{method} {path}");
    }
    assert_eq!(browser.durable_state().await?, before);
    assert!(worker.has_pending(browser.owner).await?);

    let confirmed = browser
        .send(&paused_intake, "POST", CLOSURE_SUDO, PASSWORD)
        .await?;
    assert_eq!(confirmed.status(), StatusCode::FOUND);
    browser.adopt_rotation(&confirmed).await?;
    let response = browser
        .send(&paused_intake, "POST", CANCEL, PASSWORD)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(!worker.has_pending(browser.owner).await?);
    let resolution: String =
        sqlx::query_scalar("SELECT resolution FROM plat3_closure_work WHERE termination_id=$1")
            .bind(termination)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(resolution, "CANCEL");
    db.close().await
}

async fn wait_for_account_lock(pool: &sqlx::PgPool, statement: &str) -> TestResult {
    use std::time::Duration;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                 WHERE wait_event_type='Lock' AND cardinality(pg_blocking_pids(pid)) > 0
                   AND query LIKE $1)",
            )
            .bind(statement)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn restoring_closure_does_not_offer_or_grant_sudo_for_new_intake() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let browser = ClosureBrowser::new(&db.pool, "pl").await?;
    sqlx::query(
        "WITH cancelled AS (
             INSERT INTO account_terminations(account_id,scheduled_for,cancelled_at)
             VALUES($1,now()+interval '14 days',now()) RETURNING id
         ), generation AS (
             -- Cancelling the generation-1 closure advanced the lifecycle.
             INSERT INTO plat3_closure_lifecycle(account_id,generation) VALUES($1,2)
         )
         INSERT INTO plat3_closure_work(termination_id,account_id,generation,close_operation_id,resolution)
         SELECT id,$1,1,uuidv7(),'CANCEL' FROM cancelled",
    )
    .bind(browser.owner)
    .execute(&db.pool)
    .await?;
    let app = closure_app(&db.pool, true, true, false)?;
    let page = browser.send(&app, "GET", CLOSURE, "").await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = axum::body::to_bytes(page.into_body(), 65536).await?;
    let html = std::str::from_utf8(&html)?;
    assert!(html.contains("data-closure-game=\"restoration-pending\""));
    assert!(!html.contains(CLOSURE_SUDO));
    let before = browser.durable_state().await?;
    for (method, fields) in [("GET", ""), ("POST", ""), ("POST", PASSWORD)] {
        let response = browser.send(&app, method, CLOSURE_SUDO, fields).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(browser.durable_state().await?, before);
    db.close().await
}

#[tokio::test]
async fn committed_restoration_offers_new_intake_before_feed_corroboration() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mut browser = ClosureBrowser::new(&db.pool, "en").await?;
    // The Game committed the restoration; the closure feed has not yet
    // corroborated it, so the page still shows the restoration as pending.
    let intent = br#"{"fixture":"resolve"}"#.as_slice();
    sqlx::query(
        "WITH cancelled AS (
             INSERT INTO account_terminations(account_id,scheduled_for,cancelled_at)
             VALUES($1,now()+interval '14 days',now()) RETURNING id
         ), generation AS (
             INSERT INTO plat3_closure_lifecycle(account_id,generation) VALUES($1,1)
         ), work AS (
             INSERT INTO plat3_closure_work(termination_id,account_id,generation,close_operation_id,resolution)
             SELECT id,$1,1,uuidv7(),'CANCEL' FROM cancelled RETURNING termination_id
         ), command AS (
             INSERT INTO plat3_closure_commands(operation_id,termination_id,source_revision,command,intent,intent_sha256)
             SELECT uuidv7(),termination_id,1,'ResolveAccountClosure',$2,sha256($2) FROM work
             RETURNING operation_id
         )
         INSERT INTO plat3_closure_receipts(operation_id,receipt,signature,receipt_sha256,recovery_generation)
         SELECT operation_id,$3,decode(repeat('00',64),'hex'),sha256($3),'3' FROM command",
    )
    .bind(browser.owner)
    .bind(intent)
    .bind(br#"{"outcome":"COMMITTED"}"#.as_slice())
    .execute(&db.pool)
    .await?;
    let app = closure_app(&db.pool, true, true, false)?;
    let page = browser.send(&app, "GET", CLOSURE, "").await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = axum::body::to_bytes(page.into_body(), 65536).await?;
    let html = std::str::from_utf8(&html)?;
    assert!(html.contains("data-closure-game=\"restoration-pending\""));
    assert!(html.contains(CLOSURE_SUDO));
    let form = browser.send(&app, "GET", CLOSURE_SUDO, "").await?;
    assert_eq!(form.status(), StatusCode::OK);
    let confirmed = browser.send(&app, "POST", CLOSURE_SUDO, PASSWORD).await?;
    assert_eq!(confirmed.status(), StatusCode::FOUND);
    browser.adopt_rotation(&confirmed).await?;
    let bad_request = browser.send(&app, "POST", CLOSURE, PASSWORD).await?;
    assert_eq!(bad_request.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let accepted = browser
        .send(
            &app,
            "POST",
            CLOSURE,
            &format!("{PASSWORD}&confirmation=TERMINATE"),
        )
        .await?;
    assert_eq!(accepted.status(), StatusCode::SEE_OTHER);
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM account_terminations WHERE account_id=$1 AND cancelled_at IS NULL",
    )
    .bind(browser.owner)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(open, 1);
    // The new request takes the next closure generation.
    let generations: Vec<i64> = sqlx::query_scalar(
        "SELECT generation FROM plat3_closure_work WHERE account_id=$1 ORDER BY generation",
    )
    .bind(browser.owner)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(generations, [1, 2]);
    db.close().await
}

#[tokio::test]
async fn cancellation_resolves_availability_before_form_refusal() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = closure_app(&db.pool, false, false, false)?;
    for lang in ["pl", "en"] {
        let mut browser = ClosureBrowser::new(&db.pool, lang).await?;
        let before = browser.durable_state().await?;
        for fields in ["", PASSWORD] {
            let response = browser.send(&app, "POST", CANCEL, fields).await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{lang}");
        }
        assert_eq!(browser.durable_state().await?, before);
        let termination: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO account_terminations(account_id,created_at,scheduled_for)
             VALUES($1,now()-interval '15 days',now()-interval '1 day') RETURNING id",
        )
        .bind(browser.owner)
        .fetch_one(&db.pool)
        .await?;

        let malformed = browser.send(&app, "POST", CANCEL, "").await?;
        assert_eq!(malformed.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(browser.durable_state().await?, before);
        let missing_sudo = browser.send(&app, "POST", CANCEL, PASSWORD).await?;
        assert_eq!(missing_sudo.status(), StatusCode::FORBIDDEN);
        let confirmed = browser.send(&app, "POST", CLOSURE_SUDO, PASSWORD).await?;
        assert_eq!(confirmed.status(), StatusCode::FOUND);
        browser.adopt_rotation(&confirmed).await?;
        let cancelled = browser.send(&app, "POST", CANCEL, PASSWORD).await?;
        assert_eq!(cancelled.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            cancelled.headers()[header::LOCATION],
            format!("/{lang}/{CLOSURE}")
        );
        let events: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_termination_events e
             JOIN account_terminations t ON t.id=e.termination_id
             WHERE t.id=$1 AND t.cancelled_at IS NOT NULL AND e.kind='cancelled'",
        )
        .bind(termination)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(events, 1);
        let after = browser.durable_state().await?;
        for fields in ["", PASSWORD] {
            let replay = browser.send(&app, "POST", CANCEL, fields).await?;
            assert_eq!(replay.status(), StatusCode::NOT_FOUND);
        }
        assert_eq!(browser.durable_state().await?, after);
    }
    db.close().await
}

#[tokio::test]
async fn general_credentials_do_not_expose_disabled_closure_sudo() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mut browser = ClosureBrowser::new(&db.pool, "pl").await?;
    let app = closure_app(&db.pool, true, false, true)?;
    let before = browser.durable_state().await?;
    for (method, fields) in [("GET", ""), ("POST", ""), ("POST", PASSWORD)] {
        let response = browser.send(&app, method, CLOSURE_SUDO, fields).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(browser.durable_state().await?, before);

    let confirmed = browser.send(&app, "POST", "account/sudo", PASSWORD).await?;
    assert_eq!(confirmed.status(), StatusCode::FOUND);
    browser.adopt_rotation(&confirmed).await?;
    let after = browser.durable_state().await?;
    assert_eq!(after.confirmations, before.confirmations + 1);
    assert_ne!(after.sessions, before.sessions);
    db.close().await
}
