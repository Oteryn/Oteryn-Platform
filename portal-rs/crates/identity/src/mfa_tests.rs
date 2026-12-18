#[path = "mfa_test_db.rs"]
mod database;
use super::*;
fn code(secret: &str, offset: u64) -> Result<String, Box<dyn std::error::Error>> {
    let bytes = totp_rs::Secret::try_from_base32(secret)?;
    Ok(Builder::new()
        .with_secret(bytes)
        .build()?
        .generate(now()? + offset)
        .to_string())
}
#[tokio::test]
async fn encryption_validation_and_replay_window() -> Result<(), Box<dyn std::error::Error>> {
    let pool = oteryn_db::lazy_pool("postgres://localhost/test")?;
    let mfa = Mfa::new(pool, [7; 32]);
    let id = Uuid::now_v7();
    let secret = vec![3; 20];
    let encrypted = mfa.encrypt(id, &secret)?;
    assert_ne!(encrypted, secret);
    assert_eq!(mfa.decrypt(id, &encrypted)?, secret);
    assert!(mfa.decrypt(Uuid::now_v7(), &encrypted).is_err());
    assert!(mfa.decrypt(id, &[1; 12]).is_err());
    let mut tampered = encrypted.clone();
    tampered[13] ^= 1;
    assert!(mfa.decrypt(id, &tampered).is_err());
    let mut state = State {
        secret: encrypted,
        confirmed: true,
        last_step: -1,
        generation: Uuid::now_v7(),
    };
    let current = Builder::new()
        .with_secret(secret)
        .build()?
        .generate(3000)
        .to_string();
    assert_eq!(mfa.step(id, &state, &current, 3000)?, Some(100));
    state.last_step = 100;
    assert_eq!(mfa.step(id, &state, &current, 3000)?, None);
    for bad in ["", "12345", "1234567", "abcdef", "１２３４５６"] {
        assert_eq!(mfa.step(id, &state, bad, 3000)?, None);
    }
    assert!(!valid_token("bad"));
    Ok(())
}
async fn account(pool: &PgPool, email: &str) -> Result<AccountId, Box<dyn std::error::Error>> {
    let hash = password::hash("test password")?;
    Ok(sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(email).bind(hash).fetch_one(pool).await?)
}
async fn ready(mfa: &Mfa, id: AccountId) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let enrollment = mfa
        .enroll(id, "test password")
        .await?
        .ok_or("enroll refused")?;
    Ok(mfa
        .confirm(id, "test password", &code(&enrollment.secret, 0)?)
        .await?
        .ok_or("confirm refused")?)
}
fn credentials(email: &str, password: &str) -> Credentials {
    Credentials {
        email: email.to_owned(),
        password: password.to_owned(),
    }
}
#[tokio::test]
async fn postgres_credential_changes_retain_and_retire_admission_bindings()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "retire@example.test").await?;
    let mut observed = Vec::new();
    for confirm in [true, false] {
        let attempt = Uuid::now_v7();
        let ticket = attempt.as_bytes().repeat(2);
        let digest = id.as_bytes().repeat(2);
        let response = b"stored response";
        sqlx::query("INSERT INTO native_admissions(attempt_ref,ticket_hash,request_digest,account_id,response_body,expires_at_ms) VALUES($1,$2,$3,$4,$5,(extract(epoch FROM clock_timestamp())*1000)::bigint+60000)")
            .bind(attempt).bind(&ticket).bind(&digest).bind(id).bind(response.as_slice()).execute(&db.pool).await?;
        if confirm {
            ready(&mfa, id).await?;
        } else {
            sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
                .bind(id)
                .bind(password::hash("changed password")?)
                .execute(&db.pool)
                .await?;
        }
        let row = sqlx::query_as::<_, (Vec<u8>, Vec<u8>, Vec<u8>, bool)>(
            "SELECT ticket_hash,request_digest,response_body,expires_at_ms < (extract(epoch FROM clock_timestamp())*1000)::bigint FROM native_admissions WHERE attempt_ref=$1 AND account_id=$2")
            .bind(attempt).bind(id).fetch_optional(&db.pool).await?;
        observed.push((row, Some((ticket, digest, response.to_vec(), true))));
    }
    for (actual, expected) in observed {
        assert_eq!(actual, expected);
    }
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_mfa_enrollment_and_refusals() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "enroll@example.test").await?;
    let handle = crate::native_recovery_test_support::handle(&db.pool, id).await?;
    sqlx::query("INSERT INTO oauth_authorization_codes(code_hash,account_id,client_id,redirect_uri,challenge,credential_hash) VALUES($1,$2,'test','https://example.test/callback','test',$1)").bind(id.as_bytes().repeat(2)).bind(id).execute(&db.pool).await?;
    let open_codes = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM oauth_authorization_codes WHERE account_id=$1 AND revoked_at IS NULL",
        )
        .bind(id)
        .fetch_one(&db.pool)
    };
    assert!(mfa.enroll(id, "wrong").await?.is_none());
    assert!(mfa.enroll(Uuid::now_v7(), "test password").await?.is_none());
    assert!(mfa.confirm(id, "test password", "123456").await?.is_none());
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enroll")?;
    assert!(
        mfa.confirm(id, "wrong", &code(&enrollment.secret, 0)?)
            .await?
            .is_none()
    );
    assert!(mfa.confirm(id, "test password", "bad").await?.is_none());
    // Refused and unconfirmed enrollment leaves the recovery handles live.
    assert!(!crate::native_recovery_test_support::revoked(&db.pool, &handle).await?);
    assert_eq!(open_codes().await?, 1);
    // Reuse the confirmed step's code: a fresh one could fall in the next 30 s window.
    let confirmed = code(&enrollment.secret, 0)?;
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, id).await?;
    let codes = oteryn_db::test_support::contend_authority_writer(
        &db.observer,
        &session,
        mfa.confirm(id, "test password", &confirmed),
    )
    .await??
    .ok_or("confirm")?;
    assert_eq!(codes.len(), 8);
    // Turning MFA on ends the account's native recovery handles.
    assert!(crate::native_recovery_test_support::revoked(&db.pool, &handle).await?);
    // A game OAuth code approved before MFA is refused afterwards.
    assert_eq!(open_codes().await?, 0);
    assert!(mfa.enroll(id, "test password").await?.is_none());
    assert!(
        mfa.confirm(id, "test password", &code(&enrollment.secret, 0)?)
            .await?
            .is_none()
    );
    assert!(
        crate::login::authenticate(
            &db.pool,
            credentials("enroll@example.test", "test password")
        )
        .await?
        .is_none()
    );
    let challenge = mfa
        .begin_login(&credentials("enroll@example.test", "test password"))
        .await?
        .ok_or("challenge")?;
    assert!(
        mfa.complete(&challenge.token, &confirmed, false)
            .await?
            .is_none()
    );
    assert!(
        mfa.complete(&challenge.token, "bad", false)
            .await?
            .is_none()
    );
    let auth = mfa
        .complete(&challenge.token, &code(&enrollment.secret, 30)?, false)
        .await?
        .ok_or("totp")?;
    assert!(mfa.satisfied(id, &auth.grant).await?);
    assert!(
        mfa.complete(&challenge.token, &codes[0], false)
            .await?
            .is_none()
    );
    assert!(
        mfa.begin_login(&credentials("enroll@example.test", "wrong"))
            .await?
            .is_none()
    );
    assert!(
        mfa.begin_login(&credentials("absent@example.test", "wrong"))
            .await?
            .is_none()
    );
    assert!(mfa.begin_login(&credentials("bad", "")).await?.is_none());
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='mfa.refused'")
            .fetch_one(&db.pool)
            .await?;
    assert!(count >= 12);
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn postgres_mfa_recovery_email_and_concurrent_consumption()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "codes@example.test").await?;
    let codes = ready(&mfa, id).await?;
    let creds = credentials("codes@example.test", "test password");
    let first = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    let second = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    let uppercase = codes[0].to_ascii_uppercase();
    let (a, b) = tokio::join!(
        mfa.complete(&first.token, &uppercase, false),
        mfa.complete(&second.token, &codes[0], false)
    );
    assert_eq!(usize::from(a?.is_some()) + usize::from(b?.is_some()), 1);
    let challenge = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    let (_, old, _) = mfa.email_code(&challenge.token).await?.ok_or("email")?;
    mfa.email_delivered(&challenge.token, &old).await?;
    let (_, email, _) = mfa.email_code(&challenge.token).await?.ok_or("email")?;
    mfa.email_delivered(&challenge.token, &email).await?;
    assert!(mfa.complete(&challenge.token, &old, false).await?.is_none());
    let other = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    assert!(mfa.complete(&other.token, &email, false).await?.is_none());
    // A delivered e-mailed code still cannot complete a TOTP account's challenge.
    assert!(
        mfa.complete(&challenge.token, &email, false)
            .await?
            .is_none()
    );
    assert!(
        mfa.complete(&challenge.token, &email, false)
            .await?
            .is_none()
    );
    assert!(mfa.email_code("bad").await?.is_none());
    let expired = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    sqlx::query(
        "UPDATE account_mfa_tokens SET expires_at=now()-interval '1 second' WHERE token_hash=$1",
    )
    .bind(digest(&expired.token))
    .execute(&db.pool)
    .await?;
    assert!(mfa.pending_account(&expired.token).await?.is_none());
    assert!(
        mfa.complete(&expired.token, &codes[1], false)
            .await?
            .is_none()
    );
    let challenge = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    let (_, email, _) = mfa.email_code(&challenge.token).await?.ok_or("email")?;
    sqlx::query(
        "UPDATE account_mfa_tokens SET expires_at=now()-interval '1 second' WHERE purpose='email'",
    )
    .execute(&db.pool)
    .await?;
    assert!(
        mfa.complete(&challenge.token, &email, false)
            .await?
            .is_none()
    );
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn postgres_mfa_trusted_device_ownership_revocation_and_credential_changes()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "devices@example.test").await?;
    let codes = ready(&mfa, id).await?;
    let other = account(&db.pool, "other@example.test").await?;
    let other_codes = ready(&mfa, other).await?;
    let creds = credentials("devices@example.test", "test password");
    let challenge = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    let auth = mfa
        .complete(&challenge.token, &codes[0], true)
        .await?
        .ok_or("complete")?;
    let device = auth.trusted.ok_or("device")?;
    assert!(!mfa.satisfied(other, &auth.grant).await?);
    assert!(!mfa.satisfied(id, "bad").await?);
    let foreign = mfa
        .begin_login(&credentials("other@example.test", "test password"))
        .await?
        .ok_or("other")?;
    assert!(mfa.trust(&foreign.token, &device).await?.is_none());
    assert!(
        mfa.complete(&foreign.token, &other_codes[0], false)
            .await?
            .is_some()
    );
    let identifiers = mfa.devices(id).await?;
    assert_eq!(identifiers.len(), 1);
    assert!(!mfa.remove_device(other, &identifiers[0]).await?);
    assert!(!mfa.remove_device(id, "bad").await?);
    let challenge = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    assert!(mfa.trust(&challenge.token, "bad").await?.is_none());
    let auth = mfa.trust(&challenge.token, &device).await?.ok_or("trust")?;
    assert!(mfa.trust(&challenge.token, &device).await?.is_none());
    let rotated = auth.trusted.ok_or("rotated")?;
    assert_eq!(mfa.devices(id).await?, identifiers);
    assert!(mfa.remove_device(id, &identifiers[0]).await?);
    let challenge = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    assert!(mfa.trust(&challenge.token, &rotated).await?.is_none());
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(id)
        .bind(password::hash("new password")?)
        .execute(&db.pool)
        .await?;
    assert!(!mfa.satisfied(id, &auth.grant).await?);
    assert!(mfa.pending_account(&challenge.token).await?.is_none());
    let challenge = mfa
        .begin_login(&credentials("devices@example.test", "new password"))
        .await?
        .ok_or("challenge")?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert!(
        mfa.complete(&challenge.token, &codes[1], false)
            .await?
            .is_none()
    );
    assert!(
        mfa.begin_login(&credentials("devices@example.test", "new password"))
            .await?
            .is_none()
    );
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_mfa_stale_generation_expiry_and_session_authorization()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_db::outbox::Cleanup;
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "state@example.test").await?;
    let codes = ready(&mfa, id).await?;
    let creds = credentials("state@example.test", "test password");
    let challenge = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    let auth = mfa
        .complete(&challenge.token, &codes[0], true)
        .await?
        .ok_or("complete")?;
    let authorization = mfa.authorize_session(&auth).await?.ok_or("authorization")?;
    assert!(authorization.current(&mfa).await?);
    assert!(
        mfa.password_session(credentials("state@example.test", "test password"))
            .await?
            .is_none()
    );
    let device = auth.trusted.as_deref().ok_or("device")?;
    sqlx::query("UPDATE account_mfa_tokens SET expires_at=now()-interval '1 second' WHERE purpose='trusted' OR purpose='grant'").execute(&db.pool).await?;
    assert!(!mfa.satisfied(id, &auth.grant).await?);
    assert!(mfa.authorize_session(&auth).await?.is_none());
    let challenge = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    assert!(mfa.trust(&challenge.token, device).await?.is_none());
    sqlx::query("UPDATE account_mfa_totp SET generation=uuidv7() WHERE account_id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert!(
        mfa.complete(&challenge.token, &codes[1], false)
            .await?
            .is_none()
    );
    let challenge = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    sqlx::query("UPDATE account_mfa_totp SET confirmed=false WHERE account_id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert!(mfa.pending_account(&challenge.token).await?.is_none());
    assert!(mfa.email_code(&challenge.token).await?.is_none());
    sqlx::query("UPDATE accounts SET email_verified_at=NULL WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert!(mfa.enroll(id, "test password").await?.is_none());
    assert!(mfa.begin_login(&creds).await?.is_none());
    MfaCleanup {
        pool: db.pool.clone(),
    }
    .clean()
    .await
    .map_err(std::io::Error::other)?;
    let expired: i64 =
        sqlx::query_scalar("SELECT count(*) FROM account_mfa_tokens WHERE expires_at<=now()")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(expired, 0);
    let normal = account(&db.pool, "normal@example.test").await?;
    assert!(
        mfa.password_session(credentials("normal@example.test", "wrong"))
            .await?
            .is_none()
    );
    let authorization = mfa
        .password_session(credentials("normal@example.test", "test password"))
        .await?
        .ok_or("password authorization")?;
    assert_eq!(authorization.account, normal);
    assert!(authorization.current(&mfa).await?);
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(normal)
        .bind(password::hash("replacement password")?)
        .execute(&db.pool)
        .await?;
    assert!(!authorization.current(&mfa).await?);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_staff_totp_verifier_consumes_only_fresh_totp()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "staff-step@example.test").await?;
    let foreign = account(&db.pool, "foreign-step@example.test").await?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enroll")?;
    let confirmed = code(&enrollment.secret, 0)?;
    let recovery = mfa
        .confirm(id, "test password", &confirmed)
        .await?
        .ok_or("confirm")?;
    assert!(!mfa.verify_totp(id, &confirmed).await?);
    assert!(!mfa.verify_totp(id, &recovery[0]).await?);
    assert!(!mfa.verify_totp(id, "bad").await?);
    let fresh = code(&enrollment.secret, 30)?;
    assert!(!mfa.verify_totp(foreign, &fresh).await?);
    let (first, second) = tokio::join!(mfa.verify_totp(id, &fresh), mfa.verify_totp(id, &fresh));
    assert_eq!(usize::from(first?) + usize::from(second?), 1);
    assert!(!mfa.verify_totp(id, &fresh).await?);
    let state = sqlx::query_as::<_, State>(
        "SELECT secret,confirmed,last_step,generation FROM account_mfa_totp WHERE account_id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    let old = Builder::new()
        .with_secret(mfa.decrypt(id, &state.secret)?)
        .build()?
        .generate(now()?.saturating_sub(120))
        .to_string();
    assert!(!mfa.verify_totp(id, &old).await?);
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert!(!mfa.verify_totp(id, &fresh).await?);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_mfa_enrollment_sheds_held_account_lock() -> Result<(), Box<dyn std::error::Error>>
{
    use sqlx::Connection;

    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "synthetic-budget-account").await?;
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&db.pool)
        .await?;
    let mut connection =
        sqlx::PgConnection::connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
    let mut blocker = connection.begin().await?;
    sqlx::query("SELECT set_config('search_path',$1,true)")
        .bind(schema)
        .execute(&mut *blocker)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(id)
        .execute(&mut *blocker)
        .await?;

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        mfa.enroll(id, "test password"),
    )
    .await?;
    assert!(
        outcome
            .as_ref()
            .err()
            .and_then(sqlx::Error::as_database_error)
            .and_then(|error| error.code())
            .is_some_and(|code| matches!(code.as_ref(), "55P03" | "57014"))
    );
    let enrollments: i64 = sqlx::query_scalar("SELECT count(*) FROM account_mfa_totp")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(enrollments, 0);
    blocker.rollback().await?;
    assert!(mfa.enroll(id, "test password").await?.is_some());
    connection.close().await?;
    db.close().await
}

#[tokio::test]
async fn postgres_grant_verifier_is_read_only_and_holds_revocation_lock()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "locked-grant@example.test").await?;
    let codes = ready(&mfa, id).await?;
    let challenge = mfa
        .begin_login(&credentials("locked-grant@example.test", "test password"))
        .await?
        .ok_or("challenge")?;
    let auth = mfa
        .complete(&challenge.token, &codes[0], false)
        .await?
        .ok_or("grant")?;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log")
        .fetch_one(&db.pool)
        .await?;
    // Preserve the fixture's single-connection pool; a concurrent credential
    // writer uses a separate connection to the same isolated schema.
    use sqlx::Connection;
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&db.pool)
        .await?;
    let mut connection =
        sqlx::PgConnection::connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
    sqlx::query("SELECT set_config('search_path',$1,false)")
        .bind(schema)
        .execute(&mut connection)
        .await?;
    let mut tx = db.pool.begin().await?;
    assert!(
        mfa.satisfied_in_transaction(&mut tx, id, &auth.grant)
            .await?
    );
    let mut revoke = connection.begin().await?;
    sqlx::query("SET LOCAL lock_timeout='100ms'")
        .execute(&mut *revoke)
        .await?;
    let blocked = sqlx::query("UPDATE accounts SET email='changed@example.test' WHERE id=$1")
        .bind(id)
        .execute(&mut *revoke)
        .await;
    assert!(
        blocked
            .as_ref()
            .err()
            .and_then(sqlx::Error::as_database_error)
            .and_then(|e| e.code())
            .is_some_and(|code| code == "55P03")
    );
    revoke.rollback().await?;
    connection.close().await?;
    tx.commit().await?;
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(before, after);
    assert!(mfa.satisfied(id, &auth.grant).await?);
    sqlx::query("UPDATE accounts SET email='changed@example.test' WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert!(!mfa.satisfied(id, &auth.grant).await?);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_transactional_totp_proof_rolls_back_and_refuses_replay()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "email-proof@example.test").await?;
    let foreign = account(&db.pool, "foreign-email-proof@example.test").await?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enroll")?;
    mfa.confirm(id, "test password", &code(&enrollment.secret, 0)?)
        .await?
        .ok_or("confirm")?;
    let fresh = code(&enrollment.secret, 30)?;
    let mut tx = db.pool.begin().await?;
    Mfa::lock(&mut tx, id).await?;
    assert!(
        !mfa.verify_totp_in_connection(&mut tx, foreign, &fresh)
            .await?
    );
    assert!(
        !mfa.verify_totp_in_connection(&mut tx, id, "invalid")
            .await?
    );
    assert!(mfa.verify_totp_in_connection(&mut tx, id, &fresh).await?);
    tx.rollback().await?;
    let mut tx = db.pool.begin().await?;
    Mfa::lock(&mut tx, id).await?;
    assert!(mfa.verify_totp_in_connection(&mut tx, id, &fresh).await?);
    tx.commit().await?;
    let mut tx = db.pool.begin().await?;
    Mfa::lock(&mut tx, id).await?;
    assert!(!mfa.verify_totp_in_connection(&mut tx, id, &fresh).await?);
    tx.rollback().await?;
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn audit02_trusted_device_list_is_bounded() -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let id = account(&db.pool, "device-cap@example.test").await?;
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) SELECT sha256(convert_to(n::text,'UTF8')),$1,uuidv7(),decode(repeat('ab',32),'hex'),'trusted',now()+interval '1 day' FROM generate_series(1,101) n").bind(id).execute(&db.pool).await?;
    assert_eq!(
        Mfa::new(db.pool.clone(), [7; 32]).devices(id).await?.len(),
        50
    );
    db.close().await
}

#[tokio::test]
async fn audit02_mfa_password_snapshot_refuses_email_security_generation_change()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let id = account(&db.pool, "mfa-generation@example.test").await?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let proof = mfa
        .password_session(credentials("mfa-generation@example.test", "test password"))
        .await?
        .ok_or("password proof")?;
    assert!(proof.current(&mfa).await?);
    sqlx::query("UPDATE accounts SET email='new-mfa@example.test',native_security_generation=native_security_generation+1 WHERE id=$1").bind(id).execute(&db.pool).await?;
    assert!(!proof.current(&mfa).await?);
    db.close().await
}

#[tokio::test]
async fn trusted_device_removed_while_login_waits_preserves_challenge()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "expiry-race@example.test").await?;
    let codes = ready(&mfa, id).await?;
    let creds = credentials("expiry-race@example.test", "test password");
    let first = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    let device = mfa
        .complete(&first.token, &codes[0], true)
        .await?
        .and_then(|auth| auth.trusted)
        .ok_or("trusted device")?;
    let challenge = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    use sqlx::Connection;
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&db.pool)
        .await?;
    let mut connection =
        sqlx::PgConnection::connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
    sqlx::query("SELECT set_config('search_path',$1,false)")
        .bind(schema)
        .execute(&mut connection)
        .await?;
    let mut sweep = connection.begin().await?;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *sweep)
        .await?;
    let hash = digest(&device);
    sqlx::query("SELECT token_hash FROM account_mfa_tokens WHERE token_hash=$1 FOR UPDATE")
        .bind(&hash)
        .fetch_one(&mut *sweep)
        .await?;
    let login = tokio::spawn({
        let mfa = mfa.clone();
        let token = challenge.token.clone();
        async move { mfa.trust(&token, &device).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(&mut *sweep)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    sqlx::query("DELETE FROM account_mfa_tokens WHERE token_hash=$1")
        .bind(hash)
        .execute(&mut *sweep)
        .await?;
    sweep.commit().await?;
    assert!(login.await??.is_none());
    assert!(
        mfa.complete(&challenge.token, &codes[1], false)
            .await?
            .is_some()
    );
    db.close().await
}

#[tokio::test]
async fn preparing_email_resend_preserves_delivered_code_until_acceptance()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "resend@example.test").await?;
    let backup = ready(&mfa, id).await?;
    let challenge = mfa
        .begin_login(&credentials("resend@example.test", "test password"))
        .await?
        .ok_or("challenge")?;
    let (_, delivered, _) = mfa
        .email_code(&challenge.token)
        .await?
        .ok_or("first email")?;
    mfa.email_delivered(&challenge.token, &delivered).await?;
    let (_, undelivered, _) = mfa.email_code(&challenge.token).await?.ok_or("resend")?;
    for code in [&delivered, &undelivered] {
        assert!(mfa.complete(&challenge.token, code, false).await?.is_none());
    }
    // The refused e-mailed codes leave the challenge open for a backup code.
    assert!(
        mfa.complete(&challenge.token, &backup[0], false)
            .await?
            .is_some()
    );
    db.close().await
}

#[tokio::test]
async fn r2_mfa_email_and_challenge_share_deadline() -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let email = "mfa-deadline@example.test";
    let id = account(&db.pool, email).await?;
    ready(&mfa, id).await?;
    let challenge = mfa
        .begin_login(&credentials(email, "test password"))
        .await?
        .ok_or("challenge")?;
    let parent = digest(&challenge.token);
    let original = sqlx::query_scalar::<_, sqlx::types::time::OffsetDateTime>(
        "UPDATE account_mfa_tokens SET created_at=clock_timestamp()-interval '4 minutes',
         expires_at=clock_timestamp()+interval '1 minute' WHERE token_hash=$1 RETURNING expires_at",
    )
    .bind(&parent)
    .fetch_one(&db.pool)
    .await?;
    let (_, email_code, _) = mfa
        .email_code(&challenge.token)
        .await?
        .ok_or("email code")?;
    let (parent_deadline, code_deadline): (
        sqlx::types::time::OffsetDateTime,
        sqlx::types::time::OffsetDateTime,
    ) = sqlx::query_as(
        "SELECT p.expires_at,c.expires_at FROM account_mfa_tokens p
         JOIN account_mfa_tokens c ON c.parent_hash=p.token_hash WHERE p.token_hash=$1",
    )
    .bind(&parent)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(parent_deadline, code_deadline);
    assert!(code_deadline <= original);
    sqlx::query(
        "UPDATE account_mfa_tokens SET created_at=clock_timestamp()-interval '6 minutes'
                 WHERE token_hash=$1",
    )
    .bind(parent)
    .execute(&db.pool)
    .await?;
    assert!(
        mfa.email_code(&challenge.token).await?.is_none(),
        "no extension after the original request window"
    );
    assert!(
        mfa.complete(&challenge.token, "invalid", false)
            .await?
            .is_none()
    );
    for _ in 0..2 {
        assert!(
            mfa.complete(&challenge.token, &email_code, false)
                .await?
                .is_none()
        );
    }
    db.close().await
}

#[tokio::test]
async fn postgres_mfa_email_respects_browser_deadline() -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let email = "browser-deadline@example.test";
    let id = account(&db.pool, email).await?;
    ready(&mfa, id).await?;
    let challenge = mfa
        .begin_login(&credentials(email, "test password"))
        .await?
        .ok_or("challenge")?;
    let (expired, deadline): (
        sqlx::types::time::OffsetDateTime,
        sqlx::types::time::OffsetDateTime,
    ) = sqlx::query_as(
        "SELECT clock_timestamp()-interval '1 second',clock_timestamp()+interval '40 seconds'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert!(
        mfa.email_code_until(&challenge.token, Some(expired))
            .await?
            .is_none()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM account_mfa_tokens WHERE purpose='email'"
        )
        .fetch_one(&db.pool)
        .await?,
        0
    );
    let (_, code, _) = mfa
        .email_code_until(&challenge.token, Some(deadline))
        .await?
        .ok_or("code")?;
    let (challenge_expiry, code_expiry): (
        sqlx::types::time::OffsetDateTime,
        sqlx::types::time::OffsetDateTime,
    ) = sqlx::query_as(
        "SELECT p.expires_at,c.expires_at FROM account_mfa_tokens p
            JOIN account_mfa_tokens c ON c.parent_hash=p.token_hash WHERE p.token_hash=$1",
    )
    .bind(digest(&challenge.token))
    .fetch_one(&db.pool)
    .await?;
    assert_eq!((challenge_expiry, code_expiry), (deadline, deadline));
    assert!(
        mfa.complete(&challenge.token, &code, false)
            .await?
            .is_none()
    );
    db.close().await
}

#[tokio::test]
async fn mfa_email_uses_the_challenge_deadline() -> Result<(), Box<dyn std::error::Error>> {
    use sqlx::types::time::OffsetDateTime;

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let email = "deadline@example.test";
    ready(&mfa, account(&db.pool, email).await?).await?;
    let creds = credentials(email, "test password");
    for expires in [false, true] {
        let challenge = mfa.begin_login(&creds).await?.ok_or("challenge")?;
        let parent_expiry: OffsetDateTime = sqlx::query_scalar(
            "UPDATE account_mfa_tokens SET expires_at=clock_timestamp()+interval '30 seconds'
             WHERE token_hash=$1 RETURNING expires_at",
        )
        .bind(digest(&challenge.token))
        .fetch_one(&db.pool)
        .await?;
        let delivery = mfa.email_code(&challenge.token).await?.ok_or("email")?;
        let child_expiry: OffsetDateTime =
            sqlx::query_scalar("SELECT expires_at FROM account_mfa_tokens WHERE token_hash=$1")
                .bind(digest(&delivery.1))
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(child_expiry, parent_expiry);

        if expires {
            sqlx::query(
                "UPDATE account_mfa_tokens SET expires_at=clock_timestamp()-interval '1 second'
                 WHERE token_hash=$1 OR parent_hash=$1",
            )
            .bind(digest(&challenge.token))
            .execute(&db.pool)
            .await?;
            assert!(mfa.email_code(&challenge.token).await?.is_none());
        }
        assert!(
            mfa.complete(&challenge.token, &delivery.1, false)
                .await?
                .is_none()
        );
    }
    db.close().await
}

#[tokio::test]
async fn concurrent_mfa_emails_survive_out_of_order_acceptance()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let email = "concurrent@example.test";
    ready(&mfa, account(&db.pool, email).await?).await?;
    let creds = credentials(email, "test password");
    let challenge = mfa.begin_login(&creds).await?.ok_or("challenge")?;
    let first = mfa.email_code(&challenge.token).await?.ok_or("first")?;
    let second = mfa.email_code(&challenge.token).await?.ok_or("second")?;

    // The second request's transport returns while the first send is in flight.
    mfa.email_delivered(&challenge.token, &second.1).await?;
    mfa.email_delivered(&challenge.token, &first.1).await?;
    let foreign = mfa.begin_login(&creds).await?.ok_or("foreign challenge")?;
    assert!(
        mfa.complete(&foreign.token, &first.1, false)
            .await?
            .is_none()
    );
    assert!(
        mfa.complete(&challenge.token, &first.1, false)
            .await?
            .is_none()
    );
    assert!(
        mfa.complete(&challenge.token, &second.1, false)
            .await?
            .is_none()
    );
    db.close().await
}

#[tokio::test]
async fn email_code_is_refused_at_login_when_totp_is_enrolled()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let email = "mailbox-only@example.test";
    let backup = ready(&mfa, account(&db.pool, email).await?).await?;
    let challenge = mfa
        .begin_login(&credentials(email, "test password"))
        .await?
        .ok_or("challenge")?;
    let (_, code, _) = mfa.email_code(&challenge.token).await?.ok_or("email")?;
    mfa.email_delivered(&challenge.token, &code).await?;
    assert!(
        mfa.complete(&challenge.token, &code, false)
            .await?
            .is_none()
    );
    let email_logins: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='mfa.login.email'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(email_logins, 0);
    // A backup code still completes the same challenge.
    assert!(
        mfa.complete(&challenge.token, &backup[0], false)
            .await?
            .is_some()
    );
    db.close().await
}

#[tokio::test]
async fn login_without_totp_keeps_password_sign_in_without_mfa_challenge()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let email = "no-totp@example.test";
    let id = account(&db.pool, email).await?;
    // No authenticator: no challenge, so no e-mailed code is ever needed or refused.
    assert!(
        mfa.begin_login(&credentials(email, "test password"))
            .await?
            .is_none()
    );
    assert_eq!(
        crate::login::authenticate(&db.pool, credentials(email, "test password")).await?,
        Some(id)
    );
    db.close().await
}

#[tokio::test]
async fn postgres_mfa_management_revocation_waits_for_ingress()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "management-lock@example.test").await?;
    let password = "test password";
    for action in [
        ManagementAction::Remove,
        ManagementAction::RotateCodes,
        ManagementAction::Replace,
    ] {
        let enrollment = mfa.enroll(id, password).await?.ok_or("enrollment")?;
        mfa.confirm(id, password, &code(&enrollment.secret, 0)?)
            .await?
            .ok_or("confirmation")?;
        let session = oteryn_db::test_support::authority_session_fixture(&db.pool, id).await?;
        sqlx::query("UPDATE web_sessions SET authorization_generation=(SELECT native_security_generation FROM accounts WHERE id=$1) WHERE id_hash=$2")
            .bind(id).bind(&session).execute(&db.pool).await?;
        let actor = || crate::mutation_actor::MutationActor::browser(id, "a".repeat(64));
        let fresh = code(&enrollment.secret, 30)?;
        let replacing = matches!(action, ManagementAction::Replace);
        let change = mfa.manage(actor(), password, &fresh, action);
        let result = if replacing {
            change.await?
        } else {
            oteryn_db::test_support::contend_authority_writer(&db.observer, &session, change)
                .await??
        };
        if let Some(ManagementResult::Replacement(secret)) = result {
            let fresh = code(&secret, 0)?;
            assert!(
                oteryn_db::test_support::contend_authority_writer(
                    &db.observer,
                    &session,
                    mfa.confirm_replacement(actor(), password, &fresh),
                )
                .await??
                .is_some()
            );
        } else {
            assert!(result.is_some());
        }
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM web_sessions WHERE id_hash=$1)")
                .bind(&session)
                .fetch_one(&db.pool)
                .await?;
        assert!(!exists);
        // Establish an independent enrollment before testing the next action.
        sqlx::query("UPDATE accounts SET login_mfa_required=false WHERE id=$1")
            .bind(id)
            .execute(&db.pool)
            .await?;
        sqlx::query("DELETE FROM account_mfa_totp WHERE account_id=$1")
            .bind(id)
            .execute(&db.pool)
            .await?;
    }
    db.close().await
}

#[tokio::test]
async fn postgres_mfa_enrollment_rechecks_session_after_factor_wait()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id = account(&db.pool, "enrollment-wait@example.test").await?;
    mfa.enroll_with_secret(id, "test password", [3; 20])
        .await?
        .ok_or("fixture enrollment refused")?;
    let original: Uuid =
        sqlx::query_scalar("SELECT generation FROM account_mfa_totp WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    for revoke in [true, false] {
        let hash = oteryn_db::test_support::authority_session_fixture(&db.pool, id).await?;
        sqlx::query("UPDATE web_sessions SET authorization_generation=(SELECT native_security_generation FROM accounts WHERE id=$1) WHERE id_hash=$2")
            .bind(id).bind(&hash).execute(&db.pool).await?;
        let actor = crate::mutation_actor::MutationActor::browser(id, "a".repeat(64));
        let mut blocker = db.observer.begin().await?;
        let pid: i32 = sqlx::query_scalar(
            "SELECT pg_backend_pid() FROM account_mfa_totp WHERE account_id=$1 FOR UPDATE",
        )
        .bind(id)
        .fetch_one(&mut *blocker)
        .await?;
        let mfa = mfa.clone();
        let task = tokio::spawn(async move {
            mfa.enroll_with_secret(actor, "test password", [4; 20])
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                sqlx::query("SELECT pg_stat_clear_snapshot()")
                    .execute(&mut *blocker)
                    .await?;
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                )
                .bind(pid)
                .fetch_one(&mut *blocker)
                .await?;
                if waiting {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        if revoke {
            sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
                .bind(hash)
                .execute(&mut *blocker)
                .await?;
        }
        blocker.commit().await?;
        assert_eq!(task.await??.is_some(), !revoke);
        let current: Uuid =
            sqlx::query_scalar("SELECT generation FROM account_mfa_totp WHERE account_id=$1")
                .bind(id)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(current == original, revoke);
    }
    db.close().await
}
