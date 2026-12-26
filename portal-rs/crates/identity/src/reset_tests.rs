use super::*;
use crate::password_replacement_test_support as independent_credentials;
#[path = "reset_test_db.rs"]
mod db;
fn input(email: &str, token: &str) -> Input {
    Input {
        email: email.into(),
        token: token.into(),
        password: "new secure password".into(),
        password_confirmation: "new secure password".into(),
    }
}
/// The reset harness with a cached complete, clean range for the fixture password.
async fn open() -> Result<Option<db::Database>, Box<dyn std::error::Error>> {
    let Some(db) = db::Database::open().await? else {
        return Ok(None);
    };
    crate::breach::tests::allow(&db.pool, "new secure password").await?;
    Ok(Some(db))
}
fn key() -> DeliveryKey {
    DeliveryKey([17; 32])
}
async fn account(pool: &PgPool) -> Result<AccountId, sqlx::Error> {
    sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale,status,email_verified_at) VALUES ('reset@example.test','old','en','active',now()) RETURNING id").fetch_one(pool).await
}
async fn token(pool: &PgPool) -> Result<String, Box<dyn std::error::Error>> {
    let p:serde_json::Value=sqlx::query_scalar("SELECT payload FROM outbox WHERE kind='email.password-reset' ORDER BY created_at DESC LIMIT 1").fetch_one(pool).await?;
    key()
        .open(&serde_json::from_value::<Vec<u8>>(p["ciphertext"].clone())?)
        .ok_or_else(|| "invalid delivery ciphertext".into())
}
#[test]
fn opens_pre_upgrade_delivery_ciphertext() {
    // Produced by DeliveryKey::seal on 5068f0f8 with the fixture key.
    const CIPHERTEXT: [u8; 92] = [
        0x79, 0x20, 0x0d, 0x45, 0xc1, 0x05, 0xa4, 0x19, 0xc8, 0xf0, 0x71, 0x32, 0x2f, 0x46, 0x71,
        0xe1, 0xcc, 0xc4, 0x14, 0x7c, 0x2f, 0x51, 0xb6, 0xfa, 0x13, 0xe0, 0x5e, 0xb1, 0x50, 0x5b,
        0x37, 0x5b, 0x46, 0x4d, 0xe6, 0xef, 0x97, 0x3e, 0xa6, 0xf9, 0x3b, 0x75, 0x58, 0x3d, 0x1d,
        0xde, 0x31, 0x24, 0x8a, 0xe4, 0x7e, 0xce, 0x00, 0xc1, 0x6a, 0xd7, 0x22, 0x59, 0x16, 0xb6,
        0xb7, 0x80, 0x89, 0x12, 0xe9, 0x15, 0xbd, 0xbd, 0x94, 0xa4, 0xf6, 0x29, 0x3d, 0x05, 0x91,
        0xe7, 0xf7, 0xf5, 0x90, 0xa5, 0x41, 0xb6, 0xcd, 0x01, 0x2f, 0xfb, 0xa6, 0xd3, 0x1f, 0xcf,
        0x0d, 0x94,
    ];
    let token = "ab".repeat(32);
    assert_eq!(key().open(&CIPHERTEXT).as_deref(), Some(token.as_str()));
}

#[test]
fn input_and_ciphertext_refusals() -> Result<(), Box<dyn std::error::Error>> {
    assert!(!input("bad", &"a".repeat(64)).valid());
    assert!(!input("a@example.test", "bad").valid());
    assert!(!input("a@example.test", &"z".repeat(64)).valid());
    let mut long = input("a@example.test", &"a".repeat(64));
    long.password = "x".repeat(257);
    long.password_confirmation = long.password.clone();
    assert!(!long.valid());
    let mut i = input("a@example.test", &"a".repeat(64));
    i.password = "short".into();
    assert!(!i.valid());
    i.password = "long enough password".into();
    assert!(!i.valid());
    assert!(DeliveryKey::parse("bad").is_none());
    assert!(DeliveryKey::parse(&"é".repeat(32)).is_none());
    assert!(key().open(&[]).is_none());
    let mut c = key().seal("secret")?;
    assert_eq!(key().open(&c).as_deref(), Some("secret"));
    c[15] ^= 1;
    assert!(key().open(&c).is_none());
    assert!(DeliveryKey([18; 32]).open(&key().seal("secret")?).is_none());
    Ok(())
}
#[tokio::test]
async fn resend_preserves_delivered_live_reset_after_cooldown()
-> Result<(), Box<dyn std::error::Error>> {
    let db = open().await?.ok_or("PostgreSQL required")?;
    let id = account(&db.pool).await?;
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    request_with_replacement(&db.pool, &email, &key()).await?;
    let original = token(&db.pool).await?;
    sqlx::query("UPDATE outbox SET state='done',attempts=1 WHERE kind='email.password-reset'")
        .execute(&db.pool)
        .await?;
    let backup = "backup@example.test";
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,clock_timestamp())")
        .bind(id).bind(backup).execute(&db.pool).await?;
    request_with_replacement(&db.pool, backup, &key()).await?;
    assert!(
        token(&db.pool).await? == original,
        "switching to a backup replaced a delivered link"
    );
    sqlx::query(
        "WITH aged AS (
            UPDATE account_password_resets SET created_at=clock_timestamp()-interval '61 seconds'
            WHERE account_id=$1 RETURNING created_at
         )
         UPDATE outbox SET mail_reset_issued_at=aged.created_at
         FROM aged WHERE kind='email.password-reset'",
    )
    .bind(id)
    .execute(&db.pool)
    .await?;
    request_with_replacement(&db.pool, &email, &key()).await?;
    assert!(
        token(&db.pool).await? == original,
        "the delivered link was replaced"
    );
    assert_eq!(
        complete(&db.pool, input(backup, &original)).await?,
        Completion::Refused
    );
    assert_eq!(
        complete(&db.pool, input(&email, &original)).await?,
        Completion::Completed
    );
    db.close().await
}

#[tokio::test]
async fn resend_ignores_legacy_jobs_for_a_different_token() -> Result<(), Box<dyn std::error::Error>>
{
    let db = open().await?.ok_or("PostgreSQL required")?;
    let id = account(&db.pool).await?;
    let email = "reset@example.test";
    request_with_replacement(&db.pool, email, &key()).await?;
    let (old_job, old_token): (uuid::Uuid, String) = (
        sqlx::query_scalar("SELECT id FROM outbox WHERE kind='email.password-reset'")
            .fetch_one(&db.pool)
            .await?,
        token(&db.pool).await?,
    );
    sqlx::query("UPDATE account_password_resets SET expires_at=clock_timestamp(),created_at=clock_timestamp()-interval '61 seconds' WHERE account_id=$1")
        .bind(id).execute(&db.pool).await?;
    request_with_replacement(&db.pool, email, &key()).await?;
    let current = token(&db.pool).await?;
    assert_ne!(old_token, current);
    sqlx::query(
        "UPDATE outbox SET state='dead',attempts=1,
             mail_reset_issued_at=CASE WHEN id=$1 THEN NULL ELSE mail_reset_issued_at END,
             mail_reset_rejected_attempts=CASE WHEN id=$1 THEN 0 ELSE 1 END,
             last_error=CASE WHEN id=$1 THEN NULL ELSE $2 END,
             created_at=CASE WHEN id=$1 THEN clock_timestamp() ELSE created_at END
         WHERE kind='email.password-reset'",
    )
    .bind(old_job)
    .bind(SMTP_REJECTED)
    .execute(&db.pool)
    .await?;
    request_with_replacement(&db.pool, email, &key()).await?;
    let fresh = token(&db.pool).await?;
    assert_ne!(fresh, old_token);
    assert_ne!(fresh, current);
    assert_eq!(
        complete(&db.pool, input(email, &current)).await?,
        Completion::Refused
    );
    assert_eq!(
        complete(&db.pool, input(email, &fresh)).await?,
        Completion::Completed
    );
    db.close().await
}

#[tokio::test]
async fn resend_replaces_cancelled_unattempted_reset_after_cooldown()
-> Result<(), Box<dyn std::error::Error>> {
    let db = open().await?.ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let id = account(pool).await?;
    let email = "reset@example.test";
    request_with_replacement(pool, email, &key()).await?;
    let original = token(pool).await?;
    let cancelled = sqlx::query(
        "UPDATE outbox SET state='dead',mail_cancelled_at=now()
         WHERE kind='email.password-reset' AND state='pending' AND attempts=0",
    )
    .execute(pool)
    .await?;
    assert_eq!(cancelled.rows_affected(), 1);

    let backup = "backup@example.test";
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,clock_timestamp())")
        .bind(id).bind(backup).execute(pool).await?;
    for address in [email, backup] {
        request_with_replacement(pool, address, &key()).await?;
        assert!(
            token(pool).await? == original,
            "resend bypassed the cooldown"
        );
    }

    sqlx::query(
        "WITH aged AS (
            UPDATE account_password_resets SET created_at=clock_timestamp()-interval '61 seconds'
            WHERE account_id=$1 RETURNING created_at
         )
         UPDATE outbox SET mail_reset_issued_at=aged.created_at
         FROM aged WHERE kind='email.password-reset'",
    )
    .bind(id)
    .execute(pool)
    .await?;
    request_with_replacement(pool, email, &key()).await?;
    let fresh = token(pool).await?;
    assert!(fresh != original, "resend did not queue a fresh link");
    let (pending, cancelled): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE state='pending'),
                count(*) FILTER (WHERE state='dead' AND mail_cancelled_at IS NOT NULL)
         FROM outbox WHERE kind='email.password-reset'",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!((pending, cancelled), (1, 1));
    assert_eq!(
        complete(pool, input(email, &original)).await?,
        Completion::Refused
    );
    assert_eq!(
        complete(pool, input(email, &fresh)).await?,
        Completion::Completed
    );
    db.close().await
}

#[tokio::test]
async fn success_revokes_and_replay_denied() -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let p = &db.pool;
    let id = account(p).await?;
    independent_credentials::seed(p, id, false).await?;
    let handle = crate::native_recovery_test_support::handle(p, id).await?;
    request(p, " RESET@example.test ", &key()).await?;
    let t = token(p).await?;
    assert!(!crate::native_recovery_test_support::revoked(p, &handle).await?);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token) VALUES (decode(repeat('ab',32),'hex'),$1,now()+interval '1 hour',now()+interval '1 day','test',repeat('c',64))").bind(id).execute(p).await?;
    assert_eq!(
        complete(p, input("reset@example.test", &t)).await?,
        Completion::Completed
    );
    let h: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(p)
        .await?;
    assert!(password::verify("new secure password", &h));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .fetch_one(p)
        .await?;
    assert_eq!(n, 0);
    assert!(crate::native_recovery_test_support::revoked(p, &handle).await?);
    independent_credentials::assert_revoked(p, id, true).await?;
    assert_eq!(
        complete(p, input("reset@example.test", &t)).await?,
        Completion::Refused
    );
    independent_credentials::assert_revoked(p, id, true).await?;
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='identity.password_reset_completed'",
    )
    .fetch_one(p)
    .await?;
    assert_eq!(n, 1);
    // An owner signing in again sees the committed revocations in their export.
    let session = "a".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,sudo_until)
         VALUES (sha256($1::bytea),$2,now()+interval '1 hour',now()+interval '1 day','test',repeat('c',64),now()+interval '5 minutes')",
    )
    .bind(session.as_bytes()).bind(id).execute(p).await?;
    let export =
        crate::export::download(p, &crate::export::ExportConfig { enabled: true }, &session)
            .await
            .map_err(|status| status.to_string())?;
    assert_eq!(export["account_passkeys"], serde_json::json!([]));
    assert_eq!(export["passkey_ceremonies"], serde_json::json!([]));
    assert!(export["account_recovery_keys"][0]["revoked_at"].is_string());
    assert!(export["account_recovery_keys"][0].get("key_hash").is_none());
    assert_eq!(export["account_recovery_key_events"][0]["kind"], "revoked");
    db.close().await
}
#[tokio::test]
async fn refusal_matrix_and_generic_requests() -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let p = &db.pool;
    let id = account(p).await?;
    independent_credentials::seed(p, id, true).await?;
    let handle = crate::native_recovery_test_support::handle(p, id).await?;
    for e in ["absent@example.test", "bad"] {
        request(p, e, &key()).await?;
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox")
        .fetch_one(p)
        .await?;
    assert_eq!(n, 0);
    request(p, "reset@example.test", &key()).await?;
    let t = token(p).await?;
    request(p, "reset@example.test", &key()).await?;
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox")
        .fetch_one(p)
        .await?;
    assert_eq!(n, 1);
    for i in [
        input("absent@example.test", &t),
        input("reset@example.test", &"0".repeat(64)),
        input("reset@example.test", ""),
        input("bad", &t),
    ] {
        assert_eq!(complete(p, i).await?, Completion::Refused);
    }
    let mut i = input("reset@example.test", &t);
    i.password_confirmation = "different".into();
    assert_eq!(complete(p, i).await?, Completion::Refused);
    // A refused or malformed reset leaves the recovery handles live.
    assert!(!crate::native_recovery_test_support::revoked(p, &handle).await?);
    for status in ["suspended", "closed"] {
        sqlx::query("UPDATE accounts SET status=$2 WHERE id=$1")
            .bind(id)
            .bind(status)
            .execute(p)
            .await?;
        request(p, "reset@example.test", &key()).await?;
        assert_eq!(
            complete(p, input("reset@example.test", &t)).await?,
            Completion::Refused
        );
    }
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(id)
        .execute(p)
        .await?;
    sqlx::query("UPDATE account_password_resets SET expires_at=now()-interval '1 second'")
        .execute(p)
        .await?;
    assert_eq!(
        complete(p, input("reset@example.test", &t)).await?,
        Completion::Refused
    );
    let h: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(p)
        .await?;
    assert_eq!(h, "old");
    independent_credentials::assert_revoked(p, id, false).await?;
    db.close().await
}
#[tokio::test]
async fn breached_or_unchecked_password_keeps_the_token() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::breach::tests::{Mock, Reply, range};
    let Some(db) = open().await? else {
        return Ok(());
    };
    let p = &db.pool;
    sqlx::query("DELETE FROM registration_password_ranges")
        .execute(p)
        .await?;
    let id = account(p).await?;
    request(p, "reset@example.test", &key()).await?;
    let t = token(p).await?;
    let password = "new secure password";
    let hit = Mock::start(Reply::Ok(range(password, true))).await?;
    let down = Mock::start(Reply::Status(500)).await?;
    let clean = Mock::start(Reply::Ok(range(password, false))).await?;
    let mut bad = input("reset@example.test", &t);
    bad.password_confirmation = "another secure password".into();
    assert_eq!(
        complete_with(p, &hit.checker(p), bad).await?,
        Completion::Refused
    );
    assert_eq!(hit.hits(), 0);
    assert_eq!(
        complete_with(p, &hit.checker(p), input("reset@example.test", &t)).await?,
        Completion::Breached
    );
    sqlx::query("DELETE FROM registration_password_ranges")
        .execute(p)
        .await?;
    assert_eq!(
        complete_with(p, &down.checker(p), input("reset@example.test", &t)).await?,
        Completion::Unavailable
    );
    // Neither refusal changed the password or used the token.
    let (hash, used): (String, bool) = sqlx::query_as("SELECT a.password_hash,r.used_at IS NOT NULL FROM accounts a JOIN account_password_resets r ON r.account_id=a.id WHERE a.id=$1")
        .bind(id)
        .fetch_one(p)
        .await?;
    assert_eq!((hash.as_str(), used), ("old", false));
    assert_eq!(
        complete_with(p, &clean.checker(p), input("reset@example.test", &t)).await?,
        Completion::Completed
    );
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(p)
        .await?;
    assert!(password::verify(password, &hash));
    assert_eq!(
        complete_with(p, &clean.checker(p), input("reset@example.test", &t)).await?,
        Completion::Refused
    );
    assert_eq!((hit.hits(), down.hits(), clean.hits()), (1, 1, 1));
    db.close().await
}

#[tokio::test]
async fn replacement_and_concurrent_use() -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let p = &db.pool;
    account(p).await?;
    request(p, "reset@example.test", &key()).await?;
    let old = token(p).await?;
    sqlx::query("UPDATE account_password_resets SET created_at=now()-interval '61 minutes',expires_at=now()-interval '1 minute'")
        .execute(p)
        .await?;
    request(p, "reset@example.test", &key()).await?;
    let new = token(p).await?;
    assert_ne!(old, new);
    assert_eq!(
        complete(p, input("reset@example.test", &old)).await?,
        Completion::Refused
    );
    let (a, b) = tokio::join!(
        complete(p, input("reset@example.test", &new)),
        complete(p, input("reset@example.test", &new))
    );
    assert_ne!(a?, b?);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM email_outbox WHERE template_kind='password-changed'"
        )
        .fetch_one(p)
        .await?,
        1
    );
    db.close().await
}

#[tokio::test]
async fn login_started_before_reset_cannot_restore_session()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = open().await? else {
        return Ok(());
    };
    let p = &db.pool;
    let id = account(p).await?;
    let session = oteryn_db::test_support::authority_session_fixture(p, id).await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,last_seen_at,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token) VALUES (decode(repeat('cd',32),'hex'),now()-interval '1 second',now()+interval '1 hour',now()+interval '1 day','test',repeat('c',64))").execute(p).await?;
    request(p, "reset@example.test", &key()).await?;
    let t = token(p).await?;
    assert_eq!(
        oteryn_db::test_support::contend_authority_writer(
            p,
            &session,
            complete(p, input("reset@example.test", &t))
        )
        .await??,
        Completion::Completed
    );
    let result = sqlx::query(
        "UPDATE web_sessions SET account_id=$1 WHERE id_hash=decode(repeat('cd',32),'hex')",
    )
    .bind(id)
    .execute(p)
    .await;
    assert!(result.is_err());
    // Activity refresh cannot authorize the earlier anonymous session.
    sqlx::query("UPDATE web_sessions SET last_seen_at=clock_timestamp() WHERE id_hash=decode(repeat('cd',32),'hex')").execute(p).await?;
    assert!(
        sqlx::query(
            "UPDATE web_sessions SET account_id=$1 WHERE id_hash=decode(repeat('cd',32),'hex')"
        )
        .bind(id)
        .execute(p)
        .await
        .is_err()
    );
    // A fresh password proof carries the immutable current security generation.
    sqlx::query("UPDATE web_sessions SET authorization_generation=(SELECT native_security_generation FROM accounts WHERE id=$1),account_id=$1 WHERE id_hash=decode(repeat('cd',32),'hex')").bind(id).execute(p).await?;
    db.close().await
}

#[tokio::test]
async fn audit_failure_rolls_back_password_token_and_sessions()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let p = &db.pool;
    let id = account(p).await?;
    independent_credentials::seed(p, id, true).await?;
    request(p, "reset@example.test", &key()).await?;
    let t = token(p).await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token) VALUES (decode(repeat('ab',32),'hex'),$1,now()+interval '1 hour',now()+interval '1 day','test',repeat('c',64))").bind(id).execute(p).await?;
    sqlx::raw_sql("CREATE FUNCTION refuse_reset_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'audit unavailable'; END; $$; CREATE TRIGGER refuse_reset_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION refuse_reset_audit();").execute(p).await?;
    assert!(complete(p, input("reset@example.test", &t)).await.is_err());
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(p)
        .await?;
    assert_eq!(hash, "old");
    let unused:bool=sqlx::query_scalar("SELECT used_at IS NULL AND last_reset_at IS NULL FROM account_password_resets WHERE account_id=$1").bind(id).fetch_one(p).await?;
    assert!(unused);
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .fetch_one(p)
        .await?;
    assert_eq!(sessions, 1);
    independent_credentials::assert_revoked(p, id, false).await?;
    sqlx::query("DROP TRIGGER refuse_reset_audit ON audit_log")
        .execute(p)
        .await?;
    assert_eq!(
        complete(p, input("reset@example.test", &t)).await?,
        Completion::Completed
    );
    // The e-mailed reset removes passkeys and keeps the confirmed recovery key.
    independent_credentials::assert_passkeys_and_key(p, id, true, false).await?;
    db.close().await
}

#[tokio::test]
async fn audit02_password_proof_is_revoked_despite_anonymous_activity_refresh()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let id = account(&db.pool).await?;
    let hash = password::hash("initial password")?;
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(id)
        .bind(hash)
        .execute(&db.pool)
        .await?;
    let proof = crate::login::authenticate_authorized(
        &db.pool,
        crate::login::Credentials {
            email: "reset@example.test".into(),
            password: "initial password".into(),
        },
    )
    .await?
    .ok_or("authentication")?;
    assert!(proof.current(&db.pool).await?);
    request(&db.pool, "reset@example.test", &key()).await?;
    let token = token(&db.pool).await?;
    assert_eq!(
        complete(&db.pool, input("reset@example.test", &token)).await?,
        Completion::Completed
    );
    // Refreshing anonymous activity after reset cannot change the proof generation.
    sqlx::query("INSERT INTO web_sessions(id_hash,last_seen_at,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token) VALUES(decode(repeat('ef',32),'hex'),clock_timestamp(),now()+interval '1 hour',now()+interval '1 day','test',repeat('d',64))").execute(&db.pool).await?;
    sqlx::query("UPDATE web_sessions SET last_seen_at=clock_timestamp() WHERE account_id IS NULL")
        .execute(&db.pool)
        .await?;
    assert!(!proof.current(&db.pool).await?);
    db.close().await
}

#[tokio::test]
async fn audit02_revoker_invalidates_outstanding_reset_without_replacing_password()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let id = account(&db.pool).await?;
    request(&db.pool, "reset@example.test", &key()).await?;
    let old = token(&db.pool).await?;
    let mut tx = db.pool.begin().await?;
    crate::recovery_key::revoke_authorizations(&mut tx, id).await?;
    sqlx::query("UPDATE accounts SET password_hash=$2,native_security_generation=native_security_generation+1 WHERE id=$1").bind(id).bind(password::hash("replacement password")?).execute(&mut *tx).await?;
    tx.commit().await?;
    assert_eq!(
        complete(&db.pool, input("reset@example.test", &old)).await?,
        Completion::Refused
    );
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert!(password::verify("replacement password", &hash));
    db.close().await
}

#[tokio::test]
async fn audit02_confirmed_backup_recovers_and_replacement_invalidates_link()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let id = account(&db.pool).await?;
    request(&db.pool, "backup@example.test", &key()).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM account_password_resets")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,'backup@example.test',clock_timestamp())").bind(id).execute(&db.pool).await?;
    request(&db.pool, "backup@example.test", &key()).await?;
    let old = token(&db.pool).await?;
    sqlx::query("UPDATE account_backup_emails SET email='replacement@example.test',verified_at=clock_timestamp() WHERE account_id=$1").bind(id).execute(&db.pool).await?;
    assert_eq!(
        complete(&db.pool, input("backup@example.test", &old)).await?,
        Completion::Refused
    );
    assert_eq!(
        complete(&db.pool, input("reset@example.test", &old)).await?,
        Completion::Refused
    );
    sqlx::query("UPDATE account_password_resets SET created_at=now()-interval '61 seconds'")
        .execute(&db.pool)
        .await?;
    request(&db.pool, "replacement@example.test", &key()).await?;
    let new = token(&db.pool).await?;
    assert_eq!(
        complete(&db.pool, input("replacement@example.test", &new)).await?,
        Completion::Completed
    );
    assert_eq!(
        complete(&db.pool, input("replacement@example.test", &new)).await?,
        Completion::Refused
    );
    let recipients: Vec<String> = sqlx::query_scalar(
        "SELECT recipient FROM email_outbox WHERE account_id=$1 AND template_kind='password-changed'",
    ).bind(id).fetch_all(&db.pool).await?;
    assert_eq!(recipients, ["reset@example.test"]);
    db.close().await
}

#[tokio::test]
async fn audit02_verification_and_session_expire_while_waiting_for_account_lock()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let id = account(&db.pool).await?;
    sqlx::query(
        "UPDATE accounts SET status='pending_verification',email_verified_at=NULL,password_hash=$2 WHERE id=$1",
    )
    .bind(id)
    .bind(crate::password::PasswordConfig {
        memory_kib: 64,
        iterations: 1,
        parallelism: 1,
    }.hash("verification test password")?)
    .execute(&db.pool)
    .await?;
    let token = "a".repeat(64);
    sqlx::query("INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at) VALUES($1,$2,'verify_email',clock_timestamp()+interval '300 milliseconds')").bind(id).bind(crate::verify::token_hash(&token)).execute(&db.pool).await?;
    let mut lock = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(id)
        .execute(&mut *lock)
        .await?;
    let pool = db.pool.clone();
    let consume = tokio::spawn(async move {
        crate::verify::consume(&pool, &token, "verification test password").await
    });
    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    assert!(!consume.is_finished());
    lock.commit().await?;
    assert!(consume.await??.is_none());
    sqlx::query("UPDATE accounts SET status='active',email_verified_at=now() WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    let hash = vec![7_u8; 32];
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,repeat('a',64),'audit',clock_timestamp()+interval '300 milliseconds',now()+interval '1 day')").bind(&hash).bind(id).execute(&db.pool).await?;
    let mut lock = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(id)
        .execute(&mut *lock)
        .await?;
    let pool = db.pool.clone();
    let authorize = tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        crate::credentials::authenticated(&mut tx, &hash).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    assert!(!authorize.is_finished());
    lock.commit().await?;
    assert!(authorize.await??.is_none());
    db.close().await
}

#[tokio::test]
async fn audit02_password_change_refuses_preexisting_reset_link()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let id = account(&db.pool).await?;
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(id)
        .bind(password::hash("initial password")?)
        .execute(&db.pool)
        .await?;
    let hash = vec![8_u8; 32];
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,repeat('a',64),'audit',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))").bind(&hash).bind(id).execute(&db.pool).await?;
    request(&db.pool, "reset@example.test", &key()).await?;
    let old = token(&db.pool).await?;
    crate::breach::tests::allow(&db.pool, "replacement password").await?;
    let service = crate::credentials::Credentials {
        pool: db.pool.clone(),
        enabled: true,
        revoker: std::sync::Arc::new(crate::credentials::TransactionalRevoker),
        notifications: std::sync::Arc::new(
            crate::sessions::security_notifications(db.pool.clone()).map_err(|e| e.to_string())?,
        ),
    };
    assert_eq!(
        service
            .change(
                &hash,
                crate::credentials::PasswordChange {
                    current_password: "initial password".into(),
                    password: "replacement password".into(),
                    password_confirmation: "replacement password".into(),
                    step_up: String::new(),
                }
            )
            .await?,
        crate::credentials::Outcome::Changed
    );
    assert_eq!(
        complete(&db.pool, input("reset@example.test", &old)).await?,
        Completion::Refused
    );
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert!(password::verify("replacement password", &hash));
    db.close().await
}

#[tokio::test]
async fn audit02_mfa_challenge_expires_during_account_lock_wait()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let id = account(&db.pool).await?;
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(id)
        .bind(password::hash("test password")?)
        .execute(&db.pool)
        .await?;
    let mfa = crate::mfa::Mfa::new(db.pool.clone(), [7; 32]);
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enroll")?;
    let bytes = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let code = totp_rs::Builder::new()
        .with_secret(bytes)
        .build()?
        .generate_current()
        .to_string();
    let codes = mfa
        .confirm(id, "test password", &code)
        .await?
        .ok_or("confirm")?;
    let challenge = mfa
        .begin_login(&crate::login::Credentials {
            email: "reset@example.test".into(),
            password: "test password".into(),
        })
        .await?
        .ok_or("challenge")?;
    sqlx::query("UPDATE account_mfa_tokens SET expires_at=clock_timestamp()+interval '300 milliseconds' WHERE account_id=$1 AND purpose='challenge'").bind(id).execute(&db.pool).await?;
    let mut lock = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(id)
        .execute(&mut *lock)
        .await?;
    let task = tokio::spawn(async move { mfa.complete(&challenge.token, &codes[0], false).await });
    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    assert!(!task.is_finished());
    lock.commit().await?;
    assert!(task.await??.is_none());
    db.close().await
}

#[tokio::test]
async fn audit02_backup_recovery_refuses_legacy_cross_account_address_collision()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let id = account(&db.pool).await?;
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,'colliding@example.test',now())").bind(id).execute(&db.pool).await?;
    // Reproduce the historical registration defect, bypassing the repaired claim API.
    sqlx::query("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('colliding@example.test',$1,'active','en',now())").bind(password::hash("foreign owner password")?).execute(&db.pool).await?;
    request(&db.pool, "colliding@example.test", &key()).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM account_password_resets")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    let raw = "a".repeat(64);
    sqlx::query("INSERT INTO account_password_resets(account_id,token_hash,expires_at,recovery_email,backup_verified_at) SELECT $1,$2,now()+interval '1 hour',email,verified_at FROM account_backup_emails WHERE account_id=$1").bind(id).bind(token_hash(&raw)).execute(&db.pool).await?;
    assert_eq!(
        complete(&db.pool, input("colliding@example.test", &raw)).await?,
        Completion::Refused
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT password_hash FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?,
        "old"
    );
    db.close().await
}

#[tokio::test]
async fn removed_backup_ineligible_after_lock_wait() -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let pool = &db.pool;
    let id = account(pool).await?;
    let backup = "later@example.test";
    sqlx::query(
        "INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,now())",
    )
    .bind(id)
    .bind(backup)
    .execute(pool)
    .await?;
    let mut tx = pool.begin().await?;
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    sqlx::query("DELETE FROM account_backup_emails WHERE account_id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let client = pool.clone();
    let requester = tokio::spawn(async move { request(&client, backup, &key()).await });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    tx.commit().await?;
    requester.await??;
    let queued: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM outbox WHERE kind='email.password-reset')")
            .fetch_one(pool)
            .await?;
    assert!(!queued, "queued reset for removed backup");
    db.close().await
}

#[tokio::test]
async fn reset_requests_preserve_live_link_past_cooldown() -> Result<(), Box<dyn std::error::Error>>
{
    let db = open().await?.ok_or("PostgreSQL required")?;
    let id = account(&db.pool).await?;
    request(&db.pool, "reset@example.test", &key()).await?;
    let original = token(&db.pool).await?;
    sqlx::query("UPDATE account_password_resets SET created_at=clock_timestamp()-interval '2 minutes' WHERE account_id=$1")
        .bind(id).execute(&db.pool).await?;
    request(&db.pool, "reset@example.test", &key()).await?;
    assert_eq!(token(&db.pool).await?, original);
    assert_eq!(
        complete(&db.pool, input("reset@example.test", &original)).await?,
        Completion::Completed
    );
    request(&db.pool, "reset@example.test", &key()).await?;
    assert_ne!(token(&db.pool).await?, original);
    db.close().await
}

#[tokio::test]
async fn r2_claimed_reset_survives_terminal_smtp_failure() -> Result<(), Box<dyn std::error::Error>>
{
    let db = open().await?.ok_or("PostgreSQL required")?;
    let id = account(&db.pool).await?;
    let email = "reset@example.test";
    request_with_replacement(&db.pool, email, &key()).await?;
    let original = token(&db.pool).await?;
    sqlx::query(
        "WITH aged AS (
             UPDATE account_password_resets SET created_at=clock_timestamp()-interval '2 minutes'
             WHERE account_id=$1 RETURNING created_at
         )
         UPDATE outbox SET state='dead', attempts=5,last_error='reset delivery failed',
             mail_reset_issued_at=aged.created_at FROM aged WHERE kind='email.password-reset'",
    )
    .bind(id)
    .execute(&db.pool)
    .await?;
    request_with_replacement(&db.pool, email, &key()).await?;
    assert!(token(&db.pool).await? == original);
    assert_eq!(
        complete(&db.pool, input("other@example.test", &original)).await?,
        Completion::Refused
    );
    assert_eq!(
        complete(&db.pool, input(email, &original)).await?,
        Completion::Completed
    );
    assert_eq!(
        complete(&db.pool, input(email, &original)).await?,
        Completion::Refused
    );
    db.close().await
}

#[tokio::test]
async fn backup_reissue_rejects_missing_or_oversized_password_before_db() -> Result<(), sqlx::Error>
{
    let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    pool.close().await;
    let grant = "a".repeat(64);
    let key = "OTERYN-01234567-89ABCDEF-01234567-89ABCDEF-01234567";
    for password in ["", &"x".repeat(1025)] {
        assert!(matches!(
            confirm_key_reissue(&pool, Enabled(true), &grant, key, password, b"browser").await,
            Err(Error::InvalidInput)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn r2_backup_reissue_waits_for_crypto_outside_writer()
-> Result<(), Box<dyn std::error::Error>> {
    let db = open().await?.ok_or("PostgreSQL required")?;
    let id = account(&db.pool).await?;
    let current = "original account password";
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(id)
        .bind(password::hash(current)?)
        .execute(&db.pool)
        .await?;
    let backup = "backup@example.test";
    let browser = b"expected browser";
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,clock_timestamp())")
        .bind(id).bind(backup).execute(&db.pool).await?;
    request(&db.pool, backup, &key()).await?;
    let raw = token(&db.pool).await?;
    assert!(matches!(
        issue_key_reissue(&db.pool, Enabled(true), backup, &"f".repeat(64), browser).await,
        Err(Error::Rejected)
    ));
    let slots = recovery_key::ARGON2_SLOTS.acquire_many(2).await?;
    let pool = db.pool.clone();
    let issue = tokio::spawn(async move {
        issue_key_reissue(&pool, Enabled(true), backup, &raw, browser).await
    });
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    drop(slots);
    let grant = issue.await??;
    assert!(matches!(
        confirm_key_reissue(
            &db.pool,
            Enabled(true),
            &grant.grant,
            &grant.recovery_key,
            current,
            b"other browser"
        )
        .await,
        Err(Error::Rejected)
    ));
    let slots = recovery_key::ARGON2_SLOTS.acquire_many(2).await?;
    let pool = db.pool.clone();
    let confirmation = tokio::spawn(async move {
        confirm_key_reissue(
            &pool,
            Enabled(true),
            &grant.grant,
            &grant.recovery_key,
            current,
            browser,
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    drop(slots);
    confirmation.await??;
    let stored: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM account_recovery_keys WHERE account_id=$1 AND confirmed_at IS NOT NULL)")
        .bind(id).fetch_one(&db.pool).await?;
    assert!(stored);
    db.close().await
}

#[tokio::test]
async fn forgot_password_preserves_live_backup_reissue_grant()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = open().await?.ok_or("PostgreSQL required")?;
    let id = account(&db.pool).await?;
    let current = "original account password";
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(id)
        .bind(password::hash(current)?)
        .execute(&db.pool)
        .await?;
    let mut keys = recovery_key::RecoveryKeys::new(db.pool.clone());
    keys.enabled = Enabled(true);
    // A reissue never replaces a confirmed key (see
    // backup_reset_reissue_never_replaces_a_confirmed_key), so the account holds
    // only an unconfirmed key that the reissued key must not let anyone confirm.
    let replacement = keys.generate(id, current).await?;
    let backup = "backup@example.test";
    let browser = b"owner browser";
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,clock_timestamp())")
        .bind(id).bind(backup).execute(&db.pool).await?;
    request_with_replacement(&db.pool, backup, &key()).await?;
    let raw = token(&db.pool).await?;
    sqlx::query("UPDATE account_password_resets SET created_at=clock_timestamp()-interval '2 minutes' WHERE account_id=$1")
        .bind(id).execute(&db.pool).await?;
    let grant = issue_key_reissue(&db.pool, Enabled(true), backup, &raw, browser).await?;
    request_with_replacement(&db.pool, "reset@example.test", &key()).await?;
    let primary = token(&db.pool).await?;
    assert!(primary != raw);
    request_with_replacement(&db.pool, backup, &key()).await?;
    let backup_replacement = token(&db.pool).await?;
    assert!(backup_replacement != primary && backup_replacement != raw);
    assert!(matches!(
        confirm_key_reissue(
            &db.pool,
            Enabled(true),
            &grant.grant,
            &grant.recovery_key,
            current,
            b"other browser"
        )
        .await,
        Err(Error::Rejected)
    ));
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, id).await?;
    oteryn_db::test_support::contend_authority_writer(
        &db.pool,
        &session,
        confirm_key_reissue(
            &db.pool,
            Enabled(true),
            &grant.grant,
            &grant.recovery_key,
            current,
            browser,
        ),
    )
    .await??;
    let stored: String = sqlx::query_scalar(
        "SELECT key_hash FROM account_recovery_keys WHERE account_id=$1 AND confirmed_at IS NOT NULL",
    ).bind(id).fetch_one(&db.pool).await?;
    assert!(password::verify(
        &recovery_key::normalize(&grant.recovery_key),
        &stored
    ));
    assert!(matches!(
        keys.confirm_with_step_up(id, current, &replacement, &grant.recovery_key)
            .await,
        Err(recovery_key::Error::Rejected)
    ));
    assert!(matches!(
        confirm_key_reissue(
            &db.pool,
            Enabled(true),
            &grant.grant,
            &grant.recovery_key,
            current,
            browser
        )
        .await,
        Err(Error::Rejected)
    ));
    request_with_replacement(&db.pool, backup, &key()).await?;
    assert!(token(&db.pool).await? == backup_replacement);
    let jobs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE kind='email.password-reset'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(jobs, 3);
    db.close().await
}

#[tokio::test]
async fn forgot_password_replaces_cancelled_never_claimed_link()
-> Result<(), Box<dyn std::error::Error>> {
    let db = open().await?.ok_or("PostgreSQL required")?;
    let p = &db.pool;
    let id = account(p).await?;
    let email = "reset@example.test";
    let key = key();
    request_with_replacement(p, email, &key).await?;
    let original = token(p).await?;

    // Match the mail-ops cancellation state for a delivery that was never claimed.
    let cancelled = sqlx::query(
        "UPDATE outbox SET state='dead',mail_cancelled_at=now()
         WHERE kind='email.password-reset' AND state='pending' AND attempts=0",
    )
    .execute(p)
    .await?;
    assert_eq!(cancelled.rows_affected(), 1);
    request_with_replacement(p, email, &key).await?;
    assert!(token(p).await? == original, "replaced during the cooldown");

    sqlx::query(
        "WITH aged AS (
            UPDATE account_password_resets SET created_at=clock_timestamp()-interval '61 seconds'
            WHERE account_id=$1 RETURNING created_at
         )
         UPDATE outbox SET mail_reset_issued_at=aged.created_at
         FROM aged WHERE kind='email.password-reset'",
    )
    .bind(id)
    .execute(p)
    .await?;

    request_with_replacement(p, "invalid-email", &key).await?;
    assert!(token(p).await? == original, "replaced for malformed input");
    request_with_replacement(p, email, &key).await?;
    let fresh = token(p).await?;
    assert!(
        fresh != original,
        "expected a new queued reset after cooldown"
    );
    assert_eq!(
        complete(p, input(email, &original)).await?,
        Completion::Refused
    );
    assert_eq!(
        complete(p, input(email, &fresh)).await?,
        Completion::Completed
    );
    assert_eq!(
        complete(p, input(email, &fresh)).await?,
        Completion::Refused
    );
    db.close().await
}

#[test]
fn reissue_grant_is_stable_and_scoped_to_link_and_browser() {
    let token = "a".repeat(64);
    let browser = &[1; 32];
    let grant = reissue_grant(&token, browser);
    assert!(valid_token(&grant));
    assert_ne!(grant, token);
    assert_eq!(grant, reissue_grant(&token, browser));
    assert_ne!(grant, reissue_grant(&token, &[2; 32]));
    assert_ne!(grant, reissue_grant(&"b".repeat(64), browser));
}

#[tokio::test]
async fn backup_reissue_restarts_in_the_same_browser_until_confirmed()
-> Result<(), Box<dyn std::error::Error>> {
    let db = open().await?.ok_or("PostgreSQL required")?;
    let id = account(&db.pool).await?;
    let current = "original account password";
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(id)
        .bind(password::hash(current)?)
        .execute(&db.pool)
        .await?;
    let backup = "backup@example.test";
    let browser = b"owner browser";
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,clock_timestamp())")
        .bind(id).bind(backup).execute(&db.pool).await?;
    request(&db.pool, backup, &key()).await?;
    let raw = token(&db.pool).await?;
    let deadline = || async {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT key_reissue_expires_at::text FROM account_password_resets WHERE account_id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await
    };
    // The first response is lost; the same browser restarts with the same link.
    let lost = issue_key_reissue(&db.pool, Enabled(true), backup, &raw, browser).await?;
    let first_deadline = deadline().await?;
    assert!(first_deadline.is_some());
    assert!(matches!(
        issue_key_reissue(&db.pool, Enabled(true), backup, &raw, b"other browser").await,
        Err(Error::Rejected)
    ));
    let restarted = issue_key_reissue(&db.pool, Enabled(true), backup, &raw, browser).await?;
    assert_eq!(deadline().await?, first_deadline);
    assert_ne!(lost.recovery_key, restarted.recovery_key);
    // The link stays spent for password reset.
    assert_eq!(
        complete(&db.pool, input(backup, &raw)).await?,
        Completion::Refused
    );
    assert!(matches!(
        confirm_key_reissue(
            &db.pool,
            Enabled(true),
            &lost.grant,
            &lost.recovery_key,
            current,
            browser
        )
        .await,
        Err(Error::Rejected)
    ));
    confirm_key_reissue(
        &db.pool,
        Enabled(true),
        &restarted.grant,
        &restarted.recovery_key,
        current,
        browser,
    )
    .await?;
    assert!(matches!(
        issue_key_reissue(&db.pool, Enabled(true), backup, &raw, browser).await,
        Err(Error::Rejected)
    ));
    db.close().await
}

async fn legacy_reset(pool: &PgPool) -> Result<AccountId, sqlx::Error> {
    let id = account(pool).await?;
    sqlx::query("ALTER TABLE outbox DISABLE TRIGGER capture_mail_reset_issuance")
        .execute(pool)
        .await?;
    request_with_replacement(pool, "reset@example.test", &key()).await?;
    sqlx::query("ALTER TABLE outbox ENABLE TRIGGER capture_mail_reset_issuance")
        .execute(pool)
        .await?;
    Ok(id)
}

#[tokio::test]
async fn legacy_reset_resend_recovers_cancelled_issuance_after_cooldown()
-> Result<(), Box<dyn std::error::Error>> {
    let db = open().await?.ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let id = legacy_reset(pool).await?;
    let email = "reset@example.test";
    let original = token(pool).await?;
    let (job, historical): (uuid::Uuid, serde_json::Value) = sqlx::query_as(
        "UPDATE outbox SET state='dead',mail_cancelled_at=now()
         WHERE kind='email.password-reset' AND mail_reset_issued_at IS NULL
         RETURNING id,to_jsonb(outbox)",
    )
    .fetch_one(pool)
    .await?;
    request_with_replacement(pool, email, &key()).await?;
    assert_eq!(token(pool).await?, original, "resend bypassed cooldown");

    let issued_at: sqlx::types::time::OffsetDateTime = sqlx::query_scalar(
        "UPDATE account_password_resets SET created_at=clock_timestamp()-interval '61 seconds'
         WHERE account_id=$1 RETURNING created_at",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    request_with_replacement(pool, "invalid", &key()).await?;
    assert_eq!(token(pool).await?, original);

    // Restore the saved cancelled row with its historical NULL witness and a
    // new PostgreSQL row version, as a logical restore would.
    let mut restore = pool.begin().await?;
    sqlx::query("ALTER TABLE outbox DISABLE TRIGGER capture_mail_reset_issuance")
        .execute(&mut *restore)
        .await?;
    sqlx::query("DELETE FROM outbox WHERE id=$1")
        .bind(job)
        .execute(&mut *restore)
        .await?;
    sqlx::query("INSERT INTO outbox SELECT * FROM jsonb_populate_record(NULL::outbox,$1)")
        .bind(historical)
        .execute(&mut *restore)
        .await?;
    sqlx::query("ALTER TABLE outbox ENABLE TRIGGER capture_mail_reset_issuance")
        .execute(&mut *restore)
        .await?;
    restore.commit().await?;
    request_with_replacement(pool, email, &DeliveryKey([18; 32])).await?;
    assert_eq!(token(pool).await?, original);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT mail_reset_issued_at IS NOT NULL FROM outbox WHERE id=$1"
        )
        .bind(job)
        .fetch_one(pool)
        .await?
    );

    // A transaction holding the outbox row prevents replacement.
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT id FROM outbox WHERE id=$1 FOR UPDATE")
        .bind(job)
        .fetch_one(&mut *holder)
        .await?;
    request_with_replacement(pool, email, &key()).await?;
    assert_eq!(token(pool).await?, original);
    holder.rollback().await?;

    sqlx::query(
        "ALTER TABLE outbox ADD CONSTRAINT fixture_refuse_enqueue
         CHECK (kind<>'email.password-reset' OR state<>'pending')",
    )
    .execute(pool)
    .await?;
    assert!(request_with_replacement(pool, email, &key()).await.is_err());
    sqlx::query("ALTER TABLE outbox DROP CONSTRAINT fixture_refuse_enqueue")
        .execute(pool)
        .await?;
    assert_eq!(token(pool).await?, original);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT mail_reset_issued_at IS NOT NULL FROM outbox WHERE id=$1"
        )
        .bind(job)
        .fetch_one(pool)
        .await?
    );

    request_with_replacement(pool, email, &key()).await?;
    let fresh = token(pool).await?;
    assert_ne!(fresh, original);
    let recovered: Option<sqlx::types::time::OffsetDateTime> =
        sqlx::query_scalar("SELECT mail_reset_issued_at FROM outbox WHERE id=$1")
            .bind(job)
            .fetch_one(pool)
            .await?;
    assert_eq!(recovered, Some(issued_at));
    request_with_replacement(pool, email, &key()).await?;
    assert_eq!(token(pool).await?, fresh);
    assert_eq!(
        complete(pool, input(email, &original)).await?,
        Completion::Refused
    );
    assert_eq!(
        complete(pool, input(email, &fresh)).await?,
        Completion::Completed
    );
    assert_eq!(
        complete(pool, input(email, &fresh)).await?,
        Completion::Refused
    );
    db.close().await
}

#[tokio::test]
async fn legacy_reset_resend_recovers_pending_issuance_and_preserves_claimed_link()
-> Result<(), Box<dyn std::error::Error>> {
    let db = open().await?.ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let id = legacy_reset(pool).await?;
    let email = "reset@example.test";
    let original = token(pool).await?;
    sqlx::query(
        "UPDATE account_password_resets SET created_at=clock_timestamp()-interval '61 seconds'
         WHERE account_id=$1",
    )
    .bind(id)
    .execute(pool)
    .await?;
    request_with_replacement(pool, email, &key()).await?;
    let pending_replacement = token(pool).await?;
    assert_ne!(pending_replacement, original);

    let job: uuid::Uuid = sqlx::query_scalar(
        "UPDATE outbox SET mail_reset_issued_at=NULL WHERE kind='email.password-reset'
         AND mail_reset_issued_at=(SELECT created_at FROM account_password_resets WHERE account_id=$1)
         RETURNING id",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    let jobs = oteryn_db::outbox::claim(pool, 10, 60).await?;
    assert_eq!(jobs.len(), 2);
    let claimed = jobs
        .iter()
        .find(|claimed| claimed.id == job)
        .ok_or("claim")?;
    sqlx::query("UPDATE account_password_resets SET created_at=now()-interval '61 seconds'")
        .execute(pool)
        .await?;
    request_with_replacement(pool, email, &key()).await?;
    assert_eq!(token(pool).await?, pending_replacement);
    sqlx::query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
        .bind(job)
        .execute(pool)
        .await?;
    request_with_replacement(pool, email, &key()).await?;
    assert_eq!(token(pool).await?, pending_replacement);
    let reclaimed = oteryn_db::outbox::claim(pool, 1, 60)
        .await?
        .pop()
        .ok_or("reclaim")?;
    assert_eq!(reclaimed.id, job);
    assert!(reclaimed.attempts > claimed.attempts);
    assert!(!oteryn_db::outbox::finish(pool, claimed, None, false).await?);
    assert!(oteryn_db::outbox::finish(pool, &reclaimed, None, false).await?);
    request_with_replacement(pool, email, &key()).await?;
    assert_eq!(token(pool).await?, pending_replacement);
    db.close().await
}

#[tokio::test]
async fn legacy_reset_resend_recovers_only_matching_smtp_rejected_issuance()
-> Result<(), Box<dyn std::error::Error>> {
    let db = open().await?.ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let id = legacy_reset(pool).await?;
    let email = "reset@example.test";
    let stale = token(pool).await?;
    let legacy: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM outbox WHERE kind='email.password-reset'")
            .fetch_one(pool)
            .await?;
    let first = oteryn_db::outbox::claim(pool, 1, 60)
        .await?
        .pop()
        .ok_or("claim")?;
    // Model a definitive SMTP rejection recorded while the worker owns the job.
    sqlx::query("UPDATE outbox SET mail_reset_rejected_attempts=attempts WHERE id=$1")
        .bind(first.id)
        .execute(pool)
        .await?;
    assert!(oteryn_db::outbox::finish(pool, &first, Some(SMTP_REJECTED), true).await?);
    sqlx::query("UPDATE account_password_resets SET created_at=now()-interval '61 minutes',expires_at=now()-interval '1 minute' WHERE account_id=$1")
        .bind(id)
        .execute(pool)
        .await?;
    sqlx::query("ALTER TABLE outbox DISABLE TRIGGER capture_mail_reset_issuance")
        .execute(pool)
        .await?;
    request_with_replacement(pool, email, &key()).await?;
    sqlx::query("ALTER TABLE outbox ENABLE TRIGGER capture_mail_reset_issuance")
        .execute(pool)
        .await?;
    let original = token(pool).await?;
    assert_ne!(original, stale);
    let latest = oteryn_db::outbox::claim(pool, 1, 60)
        .await?
        .pop()
        .ok_or("claim")?;
    request_with_replacement(pool, email, &key()).await?;
    assert_eq!(token(pool).await?, original);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT mail_reset_issued_at IS NOT NULL FROM outbox WHERE id=$1"
        )
        .bind(legacy)
        .fetch_one(pool)
        .await?
    );

    sqlx::query("UPDATE outbox SET mail_reset_rejected_attempts=attempts WHERE id=$1")
        .bind(latest.id)
        .execute(pool)
        .await?;
    assert!(oteryn_db::outbox::finish(pool, &latest, Some(SMTP_REJECTED), true).await?);
    request_with_replacement(pool, email, &key()).await?;
    assert_ne!(token(pool).await?, original);
    db.close().await
}

#[tokio::test]
async fn reset_request_releases_reissue_after_same_address_reverification()
-> Result<(), Box<dyn std::error::Error>> {
    let db = open().await?.ok_or("PostgreSQL required")?;
    let id = account(&db.pool).await?;
    let current = "original account password";
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(id)
        .bind(password::hash(current)?)
        .execute(&db.pool)
        .await?;
    let backup = "backup@example.test";
    let primary = "reset@example.test";
    let browser = b"owner browser";
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,clock_timestamp())")
        .bind(id).bind(backup).execute(&db.pool).await?;
    request(&db.pool, backup, &key()).await?;
    let original = token(&db.pool).await?;
    let grant = issue_key_reissue(&db.pool, Enabled(true), backup, &original, browser).await?;
    sqlx::query("UPDATE account_password_resets SET created_at=clock_timestamp()-interval '2 minutes' WHERE account_id=$1")
        .bind(id).execute(&db.pool).await?;

    // Reverifying the same address replaces the binding the grant was issued for.
    let reverify =
        "UPDATE account_backup_emails SET verified_at=clock_timestamp() WHERE account_id=$1";
    sqlx::query(reverify).bind(id).execute(&db.pool).await?;
    request(&db.pool, primary, &key()).await?;
    let replacement = token(&db.pool).await?;
    assert_ne!(replacement, original);
    assert!(matches!(
        confirm_key_reissue(
            &db.pool,
            Enabled(true),
            &grant.grant,
            &grant.recovery_key,
            current,
            browser
        )
        .await,
        Err(Error::Rejected)
    ));
    for (email, raw, expected) in [
        (backup, &original, Completion::Refused),
        (primary, &replacement, Completion::Completed),
        (primary, &replacement, Completion::Refused),
    ] {
        assert_eq!(complete(&db.pool, input(email, raw)).await?, expected);
    }
    let session = "d".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until)
         VALUES(sha256($1::bytea),$2,repeat('a',64),'test',now()+interval '1 hour',now()+interval '2 hours',now()+interval '5 minutes')",
    )
    .bind(session.as_bytes())
    .bind(id)
    .execute(&db.pool)
    .await?;
    let config = crate::export::ExportConfig { enabled: true };
    let body = crate::export::stream_download(&db.pool, &config, &session)
        .await
        .map_err(|status| status.to_string())?;
    let export: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(body, 1_000_000).await?)?;
    let reset = &export["account_password_resets"][0];
    assert_eq!(reset["recovery_email"], primary);
    assert!(reset["used_at"].is_string());
    assert!(reset.get("key_reissue_grant_hash").is_none());
    db.close().await
}

#[tokio::test]
async fn legacy_backup_reissue_grant_still_confirms() -> Result<(), Box<dyn std::error::Error>> {
    let db = open().await?.ok_or("PostgreSQL required")?;
    let id = account(&db.pool).await?;
    let current = "original account password";
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(id)
        .bind(password::hash(current)?)
        .execute(&db.pool)
        .await?;
    let backup = "backup@example.test";
    let browser = b"original browser";
    sqlx::query(
        "INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,now())",
    )
    .bind(id)
    .bind(backup)
    .execute(&db.pool)
    .await?;
    request(&db.pool, backup, &key()).await?;
    let raw = token(&db.pool).await?;
    let grant = new_token()?;
    let (candidate, digest) = Argon2Slot::acquire().await?.generate_candidate().await?;
    // Persist the same random-grant shape as a start committed before the upgrade.
    sqlx::query(
        "UPDATE account_password_resets SET used_at=now(),key_reissue_grant_hash=$2,
            key_reissue_key_hash=$3,key_reissue_expires_at=now()+interval '10 minutes',
            key_reissue_email=recovery_email,key_reissue_backup_verified_at=backup_verified_at
         WHERE account_id=$1",
    )
    .bind(id)
    .bind(reissue_grant_hash(&grant, browser))
    .bind(&digest)
    .execute(&db.pool)
    .await?;
    assert!(matches!(
        issue_key_reissue(&db.pool, Enabled(true), backup, &raw, browser).await,
        Err(Error::Rejected)
    ));
    assert_eq!(
        complete(&db.pool, input(backup, &raw)).await?,
        Completion::Refused
    );
    confirm_key_reissue(
        &db.pool,
        Enabled(true),
        &grant,
        &candidate,
        current,
        browser,
    )
    .await?;
    let stored: String = sqlx::query_scalar(
        "SELECT key_hash FROM account_recovery_keys WHERE account_id=$1 AND confirmed_at IS NOT NULL",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(stored, digest);
    db.close().await
}

#[test]
fn staff_invite_proof_binds_recipient_roles_locale_and_issuer()
-> Result<(), Box<dyn std::error::Error>> {
    use uuid::Uuid;

    let key = DeliveryKey::parse(&"5a".repeat(32)).ok_or("test delivery key")?;
    let other_key = DeliveryKey::parse(&"6a".repeat(32)).ok_or("alternate test delivery key")?;
    let issuer = Uuid::now_v7();
    let request = Uuid::now_v7();
    let role = Uuid::now_v7();
    let different = Uuid::now_v7();
    let address = "recipient@example.invalid";
    let proof = |key: &DeliveryKey, issuer, request, email, role, locale| {
        key.staff_invite_request_proof(issuer, request, email, &[role], locale)
    };
    let original = proof(&key, issuer, request, address, role, "en")?;
    assert_eq!(original, proof(&key, issuer, request, address, role, "en")?);
    for changed in [
        proof(&other_key, issuer, request, address, role, "en")?,
        proof(&key, different, request, address, role, "en")?,
        proof(&key, issuer, different, address, role, "en")?,
        proof(&key, issuer, request, "other@example.invalid", role, "en")?,
        proof(&key, issuer, request, address, different, "en")?,
        proof(&key, issuer, request, address, role, "pl")?,
    ] {
        assert_ne!(original, changed);
    }
    Ok(())
}

#[tokio::test]
async fn reset_notice_rolls_back_and_checks_delivery_address()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let pool = &db.pool;
    let owner = account(pool).await?;
    let email = "reset@example.test";
    sqlx::query("UPDATE accounts SET locale='pl' WHERE id=$1")
        .bind(owner)
        .execute(pool)
        .await?;
    request(pool, email, &key()).await?;
    let link = token(pool).await?;
    sqlx::query("ALTER TABLE email_outbox ADD CONSTRAINT fixture_notice CHECK(template_kind <> 'password-changed')").execute(pool).await?;
    assert!(complete(pool, input(email, &link)).await.is_err());
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT password_hash='old' FROM accounts WHERE id=$1")
            .bind(owner)
            .fetch_one(pool)
            .await?
    );
    sqlx::query("ALTER TABLE email_outbox DROP CONSTRAINT fixture_notice")
        .execute(pool)
        .await?;
    assert_eq!(
        complete(pool, input(email, &link)).await?,
        Completion::Completed
    );
    assert_eq!(
        complete(pool, input(email, &link)).await?,
        Completion::Refused
    );
    let notices: Vec<(String,String)> = sqlx::query_as("SELECT recipient,subject FROM email_outbox WHERE account_id=$1 AND category='security' AND template_kind='password-changed'")
        .bind(owner).fetch_all(pool).await?;
    assert_eq!(
        notices,
        vec![(email.to_owned(), "Zmieniono hasło".to_owned())]
    );
    let job = oteryn_db::outbox::claim(pool, 10, 60)
        .await?
        .into_iter()
        .find(|job| job.kind == oteryn_notify::EMAIL_JOB)
        .ok_or("notice job")?;
    sqlx::query("UPDATE accounts SET email='current@example.test' WHERE id=$1")
        .bind(owner)
        .execute(pool)
        .await?;
    #[derive(Debug)]
    struct DeliveryProbe(std::sync::atomic::AtomicBool);
    impl oteryn_notify::EmailSender for DeliveryProbe {
        fn send<'a>(&'a self, _: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async { Ok(()) })
        }
    }
    let notifications =
        crate::sessions::security_notifications(pool.clone()).map_err(|e| e.to_string())?;
    let probe = DeliveryProbe(false.into());
    assert!(notifications.deliver(&job, &probe).await.is_err());
    assert!(!probe.0.into_inner());
    db.close().await
}

#[tokio::test]
async fn postgres_reset_work_is_shared_across_concurrent_connections()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = open().await? else {
        return Ok(());
    };
    let pool = &db.pool;
    let id = account(pool).await?;
    let email = "reset@example.test";
    request(pool, email, &key()).await?;
    let link = token(pool).await?;
    sqlx::query("CREATE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE sql AS 'SELECT instant FROM audit_rate_clock'").execute(pool).await?;
    let name = "identity-reset-account";
    let owner = id.to_string();
    for n in 1..=9 {
        assert_eq!(
            crate::abuse::http::charge(pool, name, &owner, 10, 60)
                .await?
                .0,
            n
        );
    }
    let (a, b) = tokio::join!(
        crate::abuse::http::charge(pool, name, &owner, 10, 60),
        crate::abuse::http::charge(pool, name, &owner, 10, 60)
    );
    let mut counts = [a?.0, b?.0];
    counts.sort_unstable();
    assert_eq!(counts, [10, 11]);
    assert_eq!(
        complete(pool, input(" RESET@example.test ", &link)).await?,
        Completion::Refused
    );
    sqlx::query("UPDATE audit_rate_clock SET instant=instant+interval '1 minute'")
        .execute(pool)
        .await?;
    assert_eq!(
        complete(pool, input(email, &link)).await?,
        Completion::Completed
    );
    assert_eq!(
        complete(pool, input(email, &link)).await?,
        Completion::Refused
    );
    db.close().await
}
