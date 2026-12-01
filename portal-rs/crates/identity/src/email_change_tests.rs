#![allow(clippy::unwrap_used)]
use super::*;
use crate::email_change_test_db as database;
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
struct Authority;
impl Security for Authority {
    fn proof<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: Uuid,
        _: bool,
        proof: &'a str,
    ) -> FutureResult<'a, bool> {
        Box::pin(async move { Ok(proof == "verified-test-proof") })
    }
    fn revoke<'a>(&'a self, _: &'a mut PgConnection, _: Uuid) -> FutureResult<'a, bool> {
        Box::pin(async { Ok(true) })
    }
}
async fn setup() -> Result<Option<(database::Database, Service, Uuid)>, Box<dyn std::error::Error>>
{
    let Some(db) = database::Database::open().await? else {
        return Ok(None);
    };
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'old@example.invalid',$2,'active','en',now())").bind(id).bind(password::hash("test-password")?).execute(&db.pool).await?;
    let s = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(Authority),
    };
    Ok(Some((db, s, id)))
}
fn input(recovery: bool, backup: bool) -> Request {
    Request {
        email: "new@example.invalid".into(),
        email_confirmation: "new@example.invalid".into(),
        current_password: "test-password".into(),
        proof: "verified-test-proof".into(),
        recovery,
        backup,
    }
}
async fn tokens(pool: &PgPool) -> Result<(String, String), sqlx::Error> {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT body FROM account_email_change_mail ORDER BY created_at,id")
            .fetch_all(pool)
            .await?;
    let find = |kind: &str| {
        rows.iter()
            .find(|r| r.contains(kind))
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_owned()
    };
    Ok((find("/confirm/"), find("/revert/")))
}
#[test]
fn validation_and_translations() {
    assert!(input(false, false).valid());
    let mut r = input(false, false);
    r.email = "bad".into();
    assert!(!r.valid());
    assert!(!valid_token("bad"));
    assert!(!valid_token(&"A".repeat(64)));
    for locale in ["pl", "en"] {
        for key in [
            "title",
            "confirm",
            "revert",
            "email",
            "repeat",
            "password",
            "proof",
            "recovery",
            "backup",
            "submit",
            "failed",
            "requested",
            "confirmed",
            "changed",
            "cancelled",
            "reverted",
        ] {
            assert!(!mail::text(locale, key).unwrap().is_empty());
        }
    }
    assert!(mail::text("unknown", "title").is_err());
}
#[tokio::test]
async fn immediate_change_revert_and_cooldown() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    let handle = crate::native_recovery_test_support::handle(&db.pool, id).await?;
    assert!(!crate::native_recovery_test_support::revoked(&db.pool, &handle).await?);
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Requested);
    let (confirm, revert) = tokens(&db.pool).await?;
    assert_eq!(s.confirm("not-a-token").await?, Outcome::Refused);
    assert!(crate::native_recovery_test_support::revoked(&db.pool, &handle).await?);
    assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);
    assert!(crate::native_recovery_test_support::revoked(&db.pool, &handle).await?);
    assert_eq!(s.confirm(&confirm).await?, Outcome::Refused);
    let mut tx = db.pool.begin().await?;
    assert!(!trade_allowed(&mut tx, id).await?);
    tx.rollback().await?;
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Refused);
    assert_eq!(s.revert(&revert).await?, Outcome::Reverted);
    assert_eq!(s.revert(&revert).await?, Outcome::Refused);
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(email, "old@example.invalid");
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn delayed_change_requires_confirmation_and_worker() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    assert_eq!(
        s.request(id, input(false, false)).await?,
        Outcome::Requested
    );
    assert_eq!(s.apply_due().await?, 0);
    let (confirm, _) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Confirmed);
    assert_eq!(s.apply_due().await?, 0);
    sqlx::query("UPDATE account_email_changes SET apply_after=now()-interval '1 second'")
        .execute(&db.pool)
        .await?;
    assert_eq!(s.apply_due().await?, 1);
    assert_eq!(s.apply_due().await?, 0);
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn old_address_cancels_and_expired_tokens_deny() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    s.request(id, input(false, false)).await?;
    let (confirm, revert) = tokens(&db.pool).await?;
    assert_eq!(s.revert(&revert).await?, Outcome::Cancelled);
    assert_eq!(s.confirm(&confirm).await?, Outcome::Refused);
    s.request(id, input(false, false)).await?;
    sqlx::query("UPDATE account_email_changes SET expires_at=now()-interval '1 second',revert_until=now()-interval '1 second'").execute(&db.pool).await?;
    let rows: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT confirmation_hash FROM account_email_changes")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(s.confirm("malformed").await?, Outcome::Refused);
    assert_eq!(s.revert(&revert).await?, Outcome::Refused);
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn backup_confirmation_and_swap() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    assert_eq!(s.request(id, input(false, true)).await?, Outcome::Requested);
    let (confirm, _) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::BackupConfirmed);
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(email, "old@example.invalid");
    sqlx::query("DELETE FROM account_email_change_mail")
        .execute(&db.pool)
        .await?;
    s.request(id, input(true, false)).await?;
    let (confirm, _) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);
    let backup: String =
        sqlx::query_scalar("SELECT email FROM account_backup_emails WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(backup, "old@example.invalid");
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn refusals_bad_input_unknown_authority_and_disabled_flag() -> TestResult {
    let Some((db, mut s, id)) = setup().await? else {
        return Ok(());
    };
    let mut bad = input(true, false);
    bad.current_password = "wrong".into();
    assert_eq!(s.request(id, bad).await?, Outcome::Refused);
    let mut bad = input(true, false);
    bad.email_confirmation = "other@example.invalid".into();
    assert_eq!(s.request(id, bad).await?, Outcome::Refused);
    let mut bad = input(true, false);
    bad.proof = "unknown".into();
    assert_eq!(s.request(id, bad).await?, Outcome::Refused);
    s.enabled = false;
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Refused);
    s.enabled = true;
    s.security = Arc::new(DenySecurity);
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Refused);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM account_email_changes")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn delivery_uses_frozen_recipients_and_clears_tokens() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    s.request(id, input(true, false)).await?;
    let (confirm, _) = tokens(&db.pool).await?;
    s.confirm(&confirm).await?;
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    let worker = Worker {
        service: s,
        sender: sender.clone(),
    };
    worker.tick().await.map_err(std::io::Error::other)?;
    worker.tick().await.map_err(std::io::Error::other)?;
    {
        let emails = sender.emails.lock().unwrap();
        assert_eq!(emails.len(), 2);
        assert!(emails.iter().any(|e| e.recipient == "old@example.invalid"));
        assert!(emails.iter().any(|e| e.recipient == "new@example.invalid"));
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM account_email_change_mail WHERE body<>''")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(count, 0);
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn replay_concurrency_session_revocation_and_collision() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 day','test',$3)").bind(vec![0u8;32]).bind(id).bind("a".repeat(64)).execute(&db.pool).await?;
    s.request(id, input(true, false)).await?;
    let (confirm, _) = tokens(&db.pool).await?;
    let (a, b) = tokio::join!(s.confirm(&confirm), s.confirm(&confirm));
    let outcomes = [a?, b?];
    assert_eq!(
        outcomes.iter().filter(|o| **o == Outcome::Changed).count(),
        1
    );
    assert_eq!(
        outcomes.iter().filter(|o| **o == Outcome::Refused).count(),
        1
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    let generation: i64 =
        sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(generation, 3);
    sqlx::query("UPDATE accounts SET email_change_blocked_until='-infinity'")
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('taken@example.invalid','unused','active','pl',now())").execute(&db.pool).await?;
    let mut r = input(true, false);
    r.email = "taken@example.invalid".into();
    r.email_confirmation = r.email.clone();
    assert_eq!(s.request(id, r).await?, Outcome::Refused);
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn revocation_failure_rolls_back_and_expired_revert_denies() -> TestResult {
    let Some((db, mut s, id)) = setup().await? else {
        return Ok(());
    };
    s.request(id, input(true, false)).await?;
    let (confirm, revert) = tokens(&db.pool).await?;
    s.security = Arc::new(DenySecurity);
    assert_eq!(s.confirm(&confirm).await?, Outcome::Refused);
    let confirmed: Option<OffsetDateTime> =
        sqlx::query_scalar("SELECT confirmed_at FROM account_email_changes")
            .fetch_one(&db.pool)
            .await?;
    assert!(confirmed.is_none());
    s.security = Arc::new(Authority);
    assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);
    sqlx::query("UPDATE account_email_changes SET revert_until=now()-interval '1 second'")
        .execute(&db.pool)
        .await?;
    assert_eq!(s.revert(&revert).await?, Outcome::Refused);
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn suspended_account_and_unconfirmed_backup_deny() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    s.request(id, input(false, true)).await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM account_backup_emails")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    let (confirm, _) = tokens(&db.pool).await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Refused);
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Refused);
    assert!(!trade_allowed(&mut *db.pool.acquire().await?, id).await?);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_integrated_recovery_proof_confirm_revert_and_refusals() -> TestResult {
    let Some((db, mut service, account)) = setup().await? else {
        return Ok(());
    };
    service.security = Arc::new(TransactionalSecurity(crate::mfa::Mfa::new(
        db.pool.clone(),
        [9; 32],
    )));
    let mut keys = crate::recovery_key::RecoveryKeys::new(db.pool.clone());
    keys.enabled = crate::recovery_key::Enabled(true);
    let key = keys.generate(account, "test-password").await?;
    keys.confirm(account, "test-password", &key).await?;
    let mut request = input(true, false);
    request.proof = key.clone();
    request.current_password = "wrong password".into();
    assert_eq!(service.request(account, request).await?, Outcome::Refused);
    let used: bool = sqlx::query_scalar(
        "SELECT used_at IS NOT NULL FROM account_recovery_keys WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert!(!used);
    let mut request = input(true, false);
    request.proof = key.clone();
    request.email = "invalid".into();
    assert_eq!(service.request(account, request).await?, Outcome::Refused);
    sqlx::query("INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash) VALUES(uuidv7(),$1,'test',decode(repeat('00',32),'hex'))").bind(account).execute(&db.pool).await?;
    sqlx::query("INSERT INTO device_sessions(id,account_id,client_id,enrollment_token_id,game_generation,native_generation,absolute_expires_at,idle_expires_at) VALUES(uuidv7(),$1,uuidv7(),'test',1,1,9999999999,9999999999)").bind(account).execute(&db.pool).await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 day','test',$3)").bind(vec![0u8;32]).bind(account).bind("a".repeat(64)).execute(&db.pool).await?;
    // A failure writing the confirmation mail must also roll back key consumption
    // and revocation, so the owner can retry the request with the same key.
    sqlx::query(
        "ALTER TABLE account_email_change_mail ADD CONSTRAINT reject_test_mail CHECK (false)",
    )
    .execute(&db.pool)
    .await?;
    let mut request = input(true, false);
    request.proof = key.clone();
    assert!(service.request(account, request).await.is_err());
    let live: bool = sqlx::query_scalar(
        "SELECT (SELECT used_at IS NULL FROM account_recovery_keys WHERE account_id=$1)
            AND (SELECT revoked_at IS NULL FROM oauth_token_families WHERE account_id=$1)
            AND (SELECT revoked_at IS NULL FROM device_sessions WHERE account_id=$1)
            AND EXISTS(SELECT 1 FROM web_sessions WHERE account_id=$1)
            AND NOT EXISTS(SELECT 1 FROM account_email_changes WHERE account_id=$1)",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert!(live);
    sqlx::query("ALTER TABLE account_email_change_mail DROP CONSTRAINT reject_test_mail")
        .execute(&db.pool)
        .await?;
    let mut request = input(true, false);
    request.proof = key.clone();
    assert_eq!(service.request(account, request).await?, Outcome::Requested);
    let revoked: bool = sqlx::query_scalar(
        "SELECT (SELECT used_at IS NOT NULL FROM account_recovery_keys WHERE account_id=$1)
            AND (SELECT revoked_at IS NOT NULL FROM oauth_token_families WHERE account_id=$1)
            AND (SELECT revoked_at IS NOT NULL FROM device_sessions WHERE account_id=$1)
            AND NOT EXISTS(SELECT 1 FROM web_sessions WHERE account_id=$1)
            AND (SELECT email='old@example.invalid' FROM accounts WHERE id=$1)",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert!(
        revoked,
        "consumption must revoke authorizations before address confirmation"
    );
    let mut replay = input(true, false);
    replay.proof = key;
    assert_eq!(service.request(account, replay).await?, Outcome::Refused);
    // A family issued after the request still has to be revoked at confirmation.
    sqlx::query("INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash) VALUES(uuidv7(),$1,'test',decode(repeat('01',32),'hex'))").bind(account).execute(&db.pool).await?;
    let (confirm, revert) = tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::Changed);
    let state:(String,i64,bool)=sqlx::query_as("SELECT email,native_security_generation,(SELECT bool_and(revoked_at IS NOT NULL) FROM oauth_token_families WHERE account_id=$1) FROM accounts WHERE id=$1").bind(account).fetch_one(&db.pool).await?;
    assert_eq!(state, ("new@example.invalid".into(), 3, true));
    assert_eq!(service.confirm(&confirm).await?, Outcome::Refused);
    assert_eq!(service.revert(&revert).await?, Outcome::Reverted);
    assert_eq!(service.revert(&revert).await?, Outcome::Refused);
    let state: (String, i64) =
        sqlx::query_as("SELECT email,native_security_generation FROM accounts WHERE id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(state, ("old@example.invalid".into(), 4));
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn audit02_registration_respects_pending_and_backup_claims() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Requested);
    let (token, _) = tokens(&db.pool).await?;
    let mut tx = db.pool.begin().await?;
    assert!(
        crate::accounts::Accounts::create(&mut tx, "NEW@example.invalid", "unused", "en")
            .await?
            .is_none()
    );
    tx.commit().await?;
    assert_eq!(s.confirm(&token).await?, Outcome::Changed);
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,'backup@example.invalid',now())").bind(id).execute(&db.pool).await?;
    let mut tx = db.pool.begin().await?;
    assert!(
        crate::accounts::Accounts::create(&mut tx, "backup@example.invalid", "unused", "en")
            .await?
            .is_none()
    );
    tx.commit().await?;
    db.close().await
}

#[tokio::test]
async fn audit02_worker_pages_past_hundred_blocked_changes() -> TestResult {
    let started = std::time::Instant::now();
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    assert_eq!(
        s.request(id, input(false, false)).await?,
        Outcome::Requested
    );
    let (token, _) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&token).await?, Outcome::Confirmed);
    sqlx::query("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) SELECT 'blocked'||n||'@example.invalid','unused','suspended','en',now() FROM generate_series(1,100) n").execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,revert_hash,immediate,confirmed_at,apply_after,expires_at,revert_until) SELECT id,'primary',email,'next-'||email,sha256(convert_to(email,'UTF8')),sha256(convert_to('revert-'||email,'UTF8')),false,now(),now()-interval '2 days',now()+interval '2 days',now()+interval '3 days' FROM accounts WHERE status='suspended'").execute(&db.pool).await?;
    sqlx::query(
        "UPDATE account_email_changes SET apply_after=now()-interval '1 day' WHERE account_id=$1",
    )
    .bind(id)
    .execute(&db.pool)
    .await?;
    assert_eq!(s.apply_due().await?, 1);
    assert_eq!(s.apply_due().await?, 0);
    db.close().await?;
    eprintln!(
        "audit02_worker_pages_past_hundred_blocked_changes: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn audit02_email_change_revokes_preexisting_reset_link() -> TestResult {
    struct ProofAndRevocation;
    impl Security for ProofAndRevocation {
        fn proof<'a>(
            &'a self,
            _: &'a mut PgConnection,
            _: Uuid,
            _: bool,
            _: &'a str,
        ) -> FutureResult<'a, bool> {
            Box::pin(async { Ok(true) })
        }
        fn revoke<'a>(&'a self, conn: &'a mut PgConnection, id: Uuid) -> FutureResult<'a, bool> {
            Box::pin(async move {
                crate::recovery_key::revoke_authorizations(conn, id).await?;
                Ok(true)
            })
        }
    }
    let Some((db, mut s, id)) = setup().await? else {
        return Ok(());
    };
    s.security = Arc::new(ProofAndRevocation);
    let raw = "c".repeat(64);
    sqlx::query("INSERT INTO account_password_resets(account_id,token_hash,expires_at) VALUES($1,$2,now()+interval '1 hour')").bind(id).bind(token_hash(&raw)).execute(&db.pool).await?;
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Requested);
    let (confirmation, _) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirmation).await?, Outcome::Changed);
    crate::breach::tests::allow(&db.pool, "attacker password").await?;
    assert_eq!(
        crate::reset::complete(
            &db.pool,
            crate::reset::Input {
                email: "new@example.invalid".into(),
                token: raw,
                password: "attacker password".into(),
                password_confirmation: "attacker password".into()
            }
        )
        .await?,
        crate::reset::Completion::Refused
    );
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert!(password::verify("test-password", &hash));
    db.close().await
}

#[tokio::test]
async fn audit02_reversion_expires_after_waiting_for_account_lock() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Requested);
    let (confirm, revert) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);
    sqlx::query("UPDATE account_email_changes SET revert_until=clock_timestamp()+interval '300 milliseconds' WHERE account_id=$1").bind(id).execute(&db.pool).await?;
    let mut lock = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(id)
        .execute(&mut *lock)
        .await?;
    let task = tokio::spawn(async move { s.revert(&revert).await });
    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    assert!(!task.is_finished());
    lock.commit().await?;
    assert_eq!(task.await??, Outcome::Refused);
    db.close().await
}

#[tokio::test]
async fn audit02_concurrent_registration_and_reservation_have_one_winner() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    let create = async {
        let mut tx = db.pool.begin().await?;
        let account =
            crate::accounts::Accounts::create(&mut tx, "new@example.invalid", "unused", "en")
                .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(account)
    };
    let (registration, reservation) = tokio::join!(create, s.request(id, input(true, false)));
    let registration = registration?;
    let reservation = reservation?;
    assert_ne!(registration.is_some(), reservation == Outcome::Requested);
    if reservation == Outcome::Requested {
        let (token, _) = tokens(&db.pool).await?;
        assert_eq!(s.confirm(&token).await?, Outcome::Changed);
    }
    db.close().await
}

#[tokio::test]
async fn audit02_reversion_rechecks_deadline_after_normalized_address_lock_wait() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    sqlx::query("UPDATE accounts SET email='OLD@EXAMPLE.INVALID' WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Requested);
    let (confirm, revert) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);
    sqlx::query("UPDATE account_email_changes SET revert_until=clock_timestamp()+interval '300 milliseconds' WHERE account_id=$1").bind(id).execute(&db.pool).await?;
    let mut claim = db.pool.begin().await?;
    crate::accounts::claim_lock(&mut claim, "old@example.invalid").await?;
    let task = tokio::spawn(async move { s.revert(&revert).await });
    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    assert!(!task.is_finished());
    claim.commit().await?;
    assert_eq!(task.await??, Outcome::Refused);
    db.close().await
}

#[derive(Debug)]
struct RejectOld;
impl oteryn_notify::EmailSender for RejectOld {
    fn send<'a>(&'a self, email: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async move {
            if email.recipient == "old@example.invalid" {
                Err("recipient refused".into())
            } else {
                Ok(())
            }
        })
    }
}
#[tokio::test]
async fn email_change_mail_quarantines_invalid_links_and_retries_other_origins() -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Default)]
    struct RecordingSender(AtomicUsize);
    impl oteryn_notify::EmailSender for RecordingSender {
        fn send<'a>(&'a self, _: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Err("unexpected email delivery".into()) })
        }
    }

    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    sqlx::query(
        "WITH account AS (
            INSERT INTO accounts(email,password_hash,status,locale)
            VALUES ('old@example.invalid','!fixture','active','en') RETURNING id
         ), change AS (
            INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
                confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until)
            SELECT id,'primary','old@example.invalid','new@example.invalid',
                sha256('confirm'::bytea),sha256('revert'::bytea),false,
                now()+interval '1 day',now()+interval '2 days',now()+interval '30 days'
            FROM account RETURNING id
         )
         INSERT INTO account_email_change_mail(change_id,recipient,subject,body)
         SELECT id,recipient,'Fixture',body FROM change CROSS JOIN (VALUES
            ('missing@example.invalid','missing link'),
            ('bad-token@example.invalid',E'message\n\nhttps://portal.example.invalid/email-change/confirm/bad'),
            ('bad-route@example.invalid',E'message\n\nhttps://portal.example.invalid/email-change/cancel/' || repeat('a',64)),
            ('query@example.invalid',E'message\n\nhttps://portal.example.invalid/email-change/revert/' || repeat('a',64) || '?extra=1'),
            ('fragment@example.invalid',E'message\n\nhttps://portal.example.invalid/email-change/revert/' || repeat('a',64) || '#extra'),
            ('userinfo@example.invalid',E'message\n\nhttps://other.example.invalid@portal.example.invalid/email-change/revert/' || repeat('a',64)),
            ('confirm@example.invalid',E'message\n\nhttps://other.example.invalid/email-change/confirm/' || repeat('a',64)),
            ('revert@example.invalid',E'message\n\nhttps://portal.example.invalid:8443/email-change/revert/' || repeat('b',64))
         ) AS mail(recipient,body)",
    )
    .execute(&db.pool)
    .await?;
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(TransactionalSecurity(crate::mfa::Mfa::new(
            db.pool.clone(),
            [9; 32],
        ))),
    };
    let sender = Arc::new(RecordingSender::default());
    let worker = super::mail::Worker {
        service,
        sender: sender.clone(),
    };
    #[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
    struct MailState {
        recipient: String,
        digest: Vec<u8>,
        erased: bool,
        unsent: bool,
        quarantined: bool,
        delivery_attempts: i32,
        backed_off: bool,
        updated_at: OffsetDateTime,
    }
    let state = || {
        sqlx::query_as::<_, MailState>(
            "SELECT recipient, sha256(convert_to(body, 'UTF8')) AS digest,
                    body='' AS erased, delivered_at IS NULL AS unsent,
                    next_attempt_at='infinity' AS quarantined, delivery_attempts,
                    next_attempt_at BETWEEN updated_at+interval '29 seconds'
                                        AND updated_at+interval '31 seconds' AS backed_off, updated_at
             FROM account_email_change_mail ORDER BY recipient",
        )
        .fetch_all(&db.pool)
    };
    let before = state().await?;
    worker.tick().await?;
    assert_eq!(sender.0.load(Ordering::Relaxed), 0);
    let first = state().await?;
    assert_eq!(first.len(), before.len());
    assert_eq!(first.len(), 8);
    for (after, before) in first.iter().zip(&before) {
        assert_eq!(after.recipient, before.recipient);
        assert!(after.unsent);
        match after.recipient.as_str() {
            "confirm@example.invalid" | "revert@example.invalid" => {
                assert_eq!(after.digest, before.digest);
                assert!(!after.erased);
                assert!(!after.quarantined);
                assert_eq!(after.delivery_attempts, 1);
                assert!(after.backed_off);
            }
            _ => {
                assert!(after.erased);
                assert!(after.quarantined);
                assert_eq!(after.delivery_attempts, 0);
            }
        }
    }
    worker.tick().await?;
    assert_eq!(sender.0.load(Ordering::Relaxed), 0);
    assert_eq!(state().await?, first);
    db.close().await
}

#[tokio::test]
async fn rollback_worker_delivers_pending_staff_email_notices() -> TestResult {
    #[derive(Debug, Default)]
    struct RecordingSender(std::sync::Mutex<Vec<(String, String)>>);

    impl oteryn_notify::EmailSender for RecordingSender {
        fn send<'a>(
            &'a self,
            email: &'a oteryn_notify::Email,
        ) -> oteryn_notify::NotifyFuture<'a, ()> {
            self.0
                .lock()
                .unwrap()
                .push((email.recipient.clone(), email.text.clone()));
            Box::pin(async { Ok(()) })
        }
    }

    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    // A rolled-back worker may run against the schema left by the panels release.
    sqlx::query(
        "ALTER TABLE account_email_changes
         ADD COLUMN initiated_by_staff boolean NOT NULL DEFAULT false,
         ADD COLUMN owner_approved_at timestamptz CHECK (owner_approved_at IS NULL OR initiated_by_staff)",
    )
    .execute(&db.pool)
    .await?;
    let origin = "https://portal.example.invalid";
    sqlx::query(
        "WITH accounts_added AS (
            INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
            VALUES ('en-old@example.invalid','!fixture','active','en',now()),
                   ('pl-old@example.invalid','!fixture','active','pl',now()),
                   ('expired-old@example.invalid','!fixture','active','en',now())
            RETURNING id,email
         ), proposals AS (
            INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
                confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until,
                initiated_by_staff)
            SELECT id,'primary',email,'new-' || email,sha256(convert_to(email,'UTF8')),
                sha256(convert_to('revert-' || email,'UTF8')),false,
                now()+interval '7 days',
                CASE WHEN email LIKE 'expired-%' THEN now()-interval '1 day'
                     ELSE now()+interval '8 days' END,
                now()+interval '30 days',true
            FROM accounts_added RETURNING id,old_email,new_email
         )
         INSERT INTO account_email_change_mail(change_id,recipient,subject,body)
         SELECT id, CASE WHEN label='wrong recipient' THEN new_email ELSE old_email END, label,
                concat('Staff notice', chr(10), chr(10), new_email, chr(10), chr(10), link)
         FROM proposals JOIN (VALUES
            ('en-old@example.invalid','en notice',$1 || '/en/account/security/email'),
            ('pl-old@example.invalid','pl notice',$1 || '/pl/account/security/email'),
            ('en-old@example.invalid','wrong recipient',$1 || '/en/account/security/email'),
            ('en-old@example.invalid','wrong origin','https://other.example.invalid/en/account/security/email'),
            ('en-old@example.invalid','wrong route',$1 || '/en/account/security/email?extra=1'),
            ('en-old@example.invalid','token route',$1 || '/email-change/revert/' || repeat('a',64)),
            ('expired-old@example.invalid','expired notice',$1 || '/en/account/security/email')
         ) AS mail(address,label,link) ON address=old_email",
    )
    .bind(origin)
    .execute(&db.pool)
    .await?;

    let sender = Arc::new(RecordingSender::default());
    let worker = mail::Worker {
        service: Service {
            pool: db.pool.clone(),
            enabled: true,
            origin: origin.into(),
            security: Arc::new(Authority),
        },
        sender: sender.clone(),
    };
    worker.tick().await?;
    worker.tick().await?;
    {
        let mut sent = sender.0.lock().unwrap();
        sent.sort();
        assert_eq!(
            *sent,
            ["en", "pl"].map(|locale| (
                format!("{locale}-old@example.invalid"),
                format!("Staff notice\n\nnew-{locale}-old@example.invalid\n\n{origin}/{locale}/account/security/email"),
            ))
        );
    }
    let rows: Vec<(String, bool, bool, bool, i32)> = sqlx::query_as(
        "SELECT subject,delivered_at IS NOT NULL,body='',next_attempt_at='infinity',delivery_attempts
         FROM account_email_change_mail ORDER BY subject",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        rows,
        [
            ("en notice", true, true, false, 0),
            ("expired notice", false, false, false, 0),
            ("pl notice", true, true, false, 0),
            ("token route", false, true, true, 0),
            ("wrong origin", false, false, false, 1),
            ("wrong recipient", false, false, false, 0),
            ("wrong route", false, true, true, 0),
        ]
        .map(|(subject, delivered, erased, quarantined, attempts)| {
            (subject.to_owned(), delivered, erased, quarantined, attempts)
        })
    );
    db.close().await
}

#[tokio::test]
async fn bzb_failed_email_does_not_starve_later_delivery() -> TestResult {
    let started = std::time::Instant::now();
    let Some((db, service, account)) = setup().await? else {
        return Ok(());
    };
    service.request(account, input(false, false)).await?;
    sqlx::query("UPDATE account_email_change_mail SET created_at=now()-interval '1 day' WHERE recipient='old@example.invalid'").execute(&db.pool).await?;
    let worker = super::mail::Worker {
        service,
        sender: Arc::new(RejectOld),
    };
    worker.tick().await?;
    let rows: Vec<(String, bool, i32, bool)> = sqlx::query_as("SELECT recipient,delivered_at IS NOT NULL,delivery_attempts,next_attempt_at>clock_timestamp() FROM account_email_change_mail ORDER BY recipient").fetch_all(&db.pool).await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], ("new@example.invalid".into(), true, 0, false));
    assert_eq!(rows[1], ("old@example.invalid".into(), false, 1, true));
    worker.tick().await?;
    let attempts: i32 = sqlx::query_scalar("SELECT delivery_attempts FROM account_email_change_mail WHERE recipient='old@example.invalid'").fetch_one(&db.pool).await?;
    assert_eq!(attempts, 1);
    db.close().await?;
    eprintln!(
        "bzb_failed_email_does_not_starve_later_delivery: {:?}",
        started.elapsed()
    );
    Ok(())
}

/// r4 lockemail: the normalized address claim precedes the account row, so a
/// request or confirmation waiting on the claim retains no account lock.
#[tokio::test]
async fn r4_address_claim_wait_retains_no_account_row() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    let address = format!("r4-{}@example.invalid", Uuid::now_v7().simple());
    for phase in ["request", "confirm"] {
        let mut claim = db.pool.begin().await?;
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *claim)
            .await?;
        crate::accounts::claim_lock(&mut claim, &address).await?;
        let task = if phase == "request" {
            let mut request = input(true, false);
            request.email = address.clone();
            request.email_confirmation = address.clone();
            let s = s.clone();
            tokio::spawn(async move { s.request(id, request).await })
        } else {
            let (token, _) = tokens(&db.pool).await?;
            let s = s.clone();
            tokio::spawn(async move { s.confirm(&token).await })
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                )
                .bind(holder)
                .fetch_one(&db.pool)
                .await?;
                if waiting {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| format!("{phase} never waited on the address claim"))??;
        let mut probe = db.pool.begin().await?;
        let free = sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE NOWAIT")
            .bind(id)
            .execute(&mut *probe)
            .await;
        probe.rollback().await?;
        claim.commit().await?;
        let outcome = task.await??;
        assert!(
            free.is_ok(),
            "{phase} retained the account row while waiting on the address claim: {free:?}"
        );
        let expected = if phase == "request" {
            Outcome::Requested
        } else {
            Outcome::Changed
        };
        assert_eq!(outcome, expected, "{phase}");
    }
    db.close().await
}

#[tokio::test]
async fn d1_password_reset_cancels_pending_email_change() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Requested);
    let (confirmation, _) = tokens(&db.pool).await?;
    // The owner recovers the account through the real reset path.
    let key = crate::reset::DeliveryKey::parse(&"11".repeat(32)).unwrap();
    crate::reset::request(&db.pool, "old@example.invalid", &key).await?;
    let payload: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM outbox WHERE kind='email.password-reset' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await?;
    let reset_token = key
        .open(&serde_json::from_value::<Vec<u8>>(
            payload["ciphertext"].clone(),
        )?)
        .unwrap();
    crate::breach::tests::allow(&db.pool, "owner recovered password").await?;
    assert_eq!(
        crate::reset::complete(
            &db.pool,
            crate::reset::Input {
                email: "old@example.invalid".into(),
                token: reset_token,
                password: "owner recovered password".into(),
                password_confirmation: "owner recovered password".into(),
            }
        )
        .await?,
        crate::reset::Completion::Completed
    );
    let outcome = s.confirm(&confirmation).await?;
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(
        (outcome, email.as_str()),
        (Outcome::Refused, "old@example.invalid")
    );
    db.close().await
}

#[tokio::test]
async fn d1_recovery_key_cancels_pending_email_change() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    let mut keys = crate::recovery_key::RecoveryKeys::new(db.pool.clone());
    keys.enabled = crate::recovery_key::Enabled(true);
    let key = keys.generate(id, "test-password").await?;
    keys.confirm(id, "test-password", &key).await?;
    crate::breach::tests::allow(&db.pool, "owner recovered password").await?;
    assert_eq!(
        s.request(id, input(false, false)).await?,
        Outcome::Requested
    );
    let (confirmation, _) = tokens(&db.pool).await?;
    // The owner recovers the account through the real recovery-key path.
    keys.recover(
        "old@example.invalid",
        &key,
        "owner recovered password",
        "owner recovered password",
    )
    .await?;
    let outcome = s.confirm(&confirmation).await?;
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(
        (outcome, email.as_str()),
        (Outcome::Refused, "old@example.invalid")
    );
    db.close().await
}

#[tokio::test]
async fn d1_recovery_cancels_confirmed_change_waiting_for_worker() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    let mut keys = crate::recovery_key::RecoveryKeys::new(db.pool.clone());
    keys.enabled = crate::recovery_key::Enabled(true);
    let key = keys.generate(id, "test-password").await?;
    keys.confirm(id, "test-password", &key).await?;
    crate::breach::tests::allow(&db.pool, "owner recovered password").await?;
    assert_eq!(
        s.request(id, input(false, false)).await?,
        Outcome::Requested
    );
    let (confirmation, _) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirmation).await?, Outcome::Confirmed);
    // The owner recovers the account before the delayed change is applied.
    keys.recover(
        "old@example.invalid",
        &key,
        "owner recovered password",
        "owner recovered password",
    )
    .await?;
    sqlx::query("UPDATE account_email_changes SET apply_after=now()-interval '1 second'")
        .execute(&db.pool)
        .await?;
    let applied = s.apply_due().await?;
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!((applied, email.as_str()), (0, "old@example.invalid"));
    db.close().await
}
/// Review 5: the old primary address of an applied change stays reserved for
/// its account during the revert window, so registering it cannot block the
/// owner's "this was not me" revert.
#[tokio::test]
async fn r5_old_address_stays_reserved_through_the_revert_window() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Requested);
    let (confirm, revert) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);
    let mut tx = db.pool.begin().await?;
    assert!(
        crate::accounts::Accounts::create(&mut tx, "OLD@example.invalid", "unused", "en")
            .await?
            .is_none()
    );
    tx.commit().await?;
    assert_eq!(s.revert(&revert).await?, Outcome::Reverted);
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(email, "old@example.invalid");
    sqlx::query("UPDATE accounts SET email='later@example.invalid' WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    let mut tx = db.pool.begin().await?;
    assert!(
        crate::accounts::Accounts::create(&mut tx, "old@example.invalid", "unused", "en")
            .await?
            .is_some()
    );
    tx.commit().await?;
    db.close().await
}

#[tokio::test]
async fn no_chained_primary_change_inside_the_revert_window() -> TestResult {
    let (db, s, id) = setup().await?.ok_or("PostgreSQL required")?;
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Requested);
    let (confirm, revert) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);
    sqlx::query("UPDATE accounts SET email_change_blocked_until=now() WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;

    let next = || Request {
        email: "third@example.invalid".into(),
        email_confirmation: "third@example.invalid".into(),
        ..input(true, false)
    };
    let recovery = s
        .recover(RecoveryRequest {
            current_email: "new@example.invalid".into(),
            email: next().email,
            email_confirmation: next().email_confirmation,
            proof: next().proof,
        })
        .await?;
    let signed_in = s.request(id, next()).await?;
    assert_eq!((recovery, signed_in), (Outcome::Refused, Outcome::Refused));
    assert_eq!(s.revert(&revert).await?, Outcome::Reverted);
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(email, "old@example.invalid");
    assert_eq!(s.revert(&revert).await?, Outcome::Refused);

    sqlx::query("UPDATE accounts SET email_change_blocked_until=now() WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert_eq!(s.request(id, next()).await?, Outcome::Requested);
    db.close().await
}

#[tokio::test]
async fn pending_primary_changes_cannot_displace_live_revert() -> TestResult {
    for immediate in [true, false] {
        let (db, s, id) = setup().await?.ok_or("PostgreSQL required")?;
        assert_eq!(s.request(id, input(true, false)).await?, Outcome::Requested);
        let (confirm, first_revert) = tokens(&db.pool).await?;
        assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);

        // Simulate a pending request created before the live-revert guard.
        sqlx::raw_sql(
            "UPDATE accounts SET email_change_blocked_until=now();
                       UPDATE account_email_changes SET revert_until=now();
                       DELETE FROM account_email_change_mail;",
        )
        .execute(&db.pool)
        .await?;
        let next = Request {
            email: "third@example.invalid".into(),
            email_confirmation: "third@example.invalid".into(),
            ..input(immediate, false)
        };
        assert_eq!(s.request(id, next).await?, Outcome::Requested);
        let (confirm, _) = tokens(&db.pool).await?;
        sqlx::query("UPDATE account_email_changes SET revert_until=now()+interval '1 day' WHERE applied_at IS NOT NULL")
            .execute(&db.pool).await?;

        if immediate {
            assert_eq!(s.confirm(&confirm).await?, Outcome::Refused);
        } else {
            assert_eq!(s.confirm(&confirm).await?, Outcome::Confirmed);
            sqlx::query(
                "UPDATE account_email_changes SET apply_after=now() WHERE applied_at IS NULL",
            )
            .execute(&db.pool)
            .await?;
            assert_eq!(s.apply_due().await?, 0);
        }
        assert_eq!(s.revert(&first_revert).await?, Outcome::Reverted);
        let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(email, "old@example.invalid");
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn primary_changes_resume_after_revert_expiry_without_reactivating_old_links() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Requested);
    let (confirm, first_revert) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);
    let hold: bool = sqlx::query_scalar(
        "SELECT a.email_change_blocked_until = c.applied_at + interval '72 hours'
         FROM accounts a JOIN account_email_changes c ON c.account_id=a.id WHERE a.id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert!(hold);
    for address in ["third@example.invalid", "new@example.invalid"] {
        let next = || Request {
            email: address.into(),
            email_confirmation: address.into(),
            ..input(true, false)
        };
        assert_eq!(s.request(id, next()).await?, Outcome::Refused);
        // Advance past both the trading hold and the earlier revert windows.
        sqlx::query("UPDATE accounts SET email_change_blocked_until=clock_timestamp() WHERE id=$1")
            .bind(id)
            .execute(&db.pool)
            .await?;
        sqlx::query("UPDATE account_email_changes SET revert_until=clock_timestamp() WHERE account_id=$1 AND applied_at IS NOT NULL")
            .bind(id)
            .execute(&db.pool)
            .await?;
        sqlx::query("DELETE FROM account_email_change_mail")
            .execute(&db.pool)
            .await?;
        assert_eq!(s.request(id, next()).await?, Outcome::Requested);
        let (confirm, latest_revert) = tokens(&db.pool).await?;
        assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);
        // Model a previously installed chain to retain coverage of the
        // installation check even when the older link has not expired.
        sqlx::query("UPDATE account_email_changes SET revert_until=clock_timestamp()+interval '1 day' WHERE revert_hash=$1")
            .bind(token_hash(&first_revert))
            .execute(&db.pool)
            .await?;
        assert_eq!(s.revert(&first_revert).await?, Outcome::Refused);
        if address == "new@example.invalid" {
            assert_eq!(s.revert(&latest_revert).await?, Outcome::Reverted);
            assert_eq!(s.revert(&latest_revert).await?, Outcome::Refused);
        }
    }
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(email, "third@example.invalid");
    db.close().await
}

#[tokio::test]
async fn primary_revert_removes_new_backup() -> TestResult {
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    s.request(id, input(true, false)).await?;
    let (confirm, revert) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,'later@example.test',now())").bind(id).execute(&db.pool).await?;
    assert_eq!(s.revert(&revert).await?, Outcome::Reverted);
    let verified: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM account_backup_emails WHERE account_id=$1 AND verified_at IS NOT NULL)").bind(id).fetch_one(&db.pool).await?;
    assert!(!verified, "later backup remains verified");
    db.close().await
}

#[tokio::test]
async fn delayed_primary_revert_removes_backup_confirmed_during_wait() -> TestResult {
    for (backup, expected) in [
        ("later@example.test", None),
        ("new@example.invalid", Some("new@example.invalid")),
    ] {
        let Some((db, s, id)) = setup().await? else {
            return Ok(());
        };
        assert_eq!(
            s.request(id, input(false, false)).await?,
            Outcome::Requested
        );
        let (confirm, revert) = tokens(&db.pool).await?;
        assert_eq!(s.confirm(&confirm).await?, Outcome::Confirmed);
        sqlx::query("DELETE FROM account_email_change_mail")
            .execute(&db.pool)
            .await?;

        let mut request = input(false, true);
        request.email = backup.into();
        request.email_confirmation = backup.into();
        assert_eq!(s.request(id, request).await?, Outcome::Requested);
        let (confirm, _) = tokens(&db.pool).await?;
        assert_eq!(s.confirm(&confirm).await?, Outcome::BackupConfirmed);
        assert_eq!(s.apply_due().await?, 0);
        sqlx::query("UPDATE account_email_changes SET apply_after=now()-interval '1 second' WHERE account_id=$1 AND kind='primary'")
            .bind(id)
            .execute(&db.pool)
            .await?;
        assert_eq!(s.apply_due().await?, 1);
        assert_eq!(s.revert(&revert).await?, Outcome::Reverted);
        let remaining: Option<String> =
            sqlx::query_scalar("SELECT email FROM account_backup_emails WHERE account_id=$1")
                .bind(id)
                .fetch_optional(&db.pool)
                .await?;
        assert_eq!(
            remaining.as_deref(),
            expected,
            "backup after reverting delayed primary change"
        );
        db.close().await?;
    }
    Ok(())
}

async fn wait_for_claim(pool: &PgPool, holder: i32) -> TestResult {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn primary_revert_preserves_backup_confirmed_before_request_acquired_lock() -> TestResult {
    let (db, service, id) = setup().await?.ok_or("PostgreSQL required")?;
    let mut backup = input(false, true);
    backup.email = format!("backup-{}", backup.email);
    backup.email_confirmation.clone_from(&backup.email);
    assert_eq!(service.request(id, backup).await?, Outcome::Requested);
    let (backup_confirmation, _) = tokens(&db.pool).await?;
    sqlx::query("DELETE FROM account_email_change_mail")
        .execute(&db.pool)
        .await?;

    let primary = input(false, false);
    let mut claim = db.pool.begin().await?;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *claim)
        .await?;
    crate::accounts::claim_lock(&mut claim, &primary.email).await?;
    let request = tokio::spawn({
        let service = service.clone();
        async move { service.request(id, primary).await }
    });
    wait_for_claim(&db.pool, holder).await?;
    assert_eq!(
        service.confirm(&backup_confirmation).await?,
        Outcome::BackupConfirmed
    );
    claim.commit().await?;
    assert_eq!(request.await??, Outcome::Requested);

    let (confirmation, revert) = tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirmation).await?, Outcome::Confirmed);
    sqlx::query("UPDATE account_email_changes SET apply_after=clock_timestamp() WHERE account_id=$1 AND kind='primary'")
        .bind(id).execute(&db.pool).await?;
    assert_eq!(service.apply_due().await?, 1);
    assert_eq!(service.revert(&revert).await?, Outcome::Reverted);
    assert!(confirmed_backup(&db.pool, id).await?);
    db.close().await
}

#[tokio::test]
async fn primary_revert_removes_backup_confirmed_after_waiting_for_address_claim() -> TestResult {
    let (db, service, id) = setup().await?.ok_or("PostgreSQL required")?;
    let mut backup = input(false, true);
    let address = "backup-race@example.invalid";
    backup.email = address.into();
    backup.email_confirmation = address.into();
    assert_eq!(service.request(id, backup).await?, Outcome::Requested);
    let (confirmation, _) = tokens(&db.pool).await?;
    sqlx::query("DELETE FROM account_email_change_mail")
        .execute(&db.pool)
        .await?;

    let mut claim = db.pool.begin().await?;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *claim)
        .await?;
    crate::accounts::claim_lock(&mut claim, address).await?;
    let task = tokio::spawn({
        let service = service.clone();
        async move { service.confirm(&confirmation).await }
    });
    wait_for_claim(&db.pool, holder).await?;
    assert_eq!(
        service.request(id, input(false, false)).await?,
        Outcome::Requested
    );
    let (confirm, revert) = tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::Confirmed);
    claim.commit().await?;
    assert_eq!(task.await??, Outcome::BackupConfirmed);
    sqlx::query("UPDATE account_email_changes SET apply_after=clock_timestamp() WHERE account_id=$1 AND kind='primary'")
        .bind(id).execute(&db.pool).await?;
    assert_eq!(service.apply_due().await?, 1);
    assert_eq!(service.revert(&revert).await?, Outcome::Reverted);
    let remains: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM account_backup_emails WHERE account_id=$1)")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert!(
        !remains,
        "the backup was verified after the primary change was requested"
    );
    db.close().await
}

#[tokio::test]
async fn original_link_reverts_an_already_installed_primary_chain() -> TestResult {
    for revert_successor_first in [false, true] {
        let (db, s, id) = setup().await?.ok_or("PostgreSQL required")?;
        assert_eq!(s.request(id, input(true, false)).await?, Outcome::Requested);
        let (confirm, original_revert) = tokens(&db.pool).await?;
        assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);

        // Move the first installation back beyond its hold. Temporarily hide its
        // revert window so the current guard allows creating a pre-fix successor.
        sqlx::raw_sql(
            "UPDATE accounts SET email_verified_at=email_verified_at-interval '4 days',
                                 email_change_blocked_until=email_change_blocked_until-interval '4 days';
             UPDATE account_email_changes SET created_at=created_at-interval '4 days',
                 applied_at=applied_at-interval '4 days', revert_until=now();
             DELETE FROM account_email_change_mail;",
        )
        .execute(&db.pool)
        .await?;
        let next = Request {
            email: "third@example.invalid".into(),
            email_confirmation: "third@example.invalid".into(),
            ..input(true, false)
        };
        assert_eq!(s.request(id, next).await?, Outcome::Requested);
        let (confirm, successor_revert) = tokens(&db.pool).await?;
        assert_eq!(s.confirm(&confirm).await?, Outcome::Changed);
        sqlx::query("UPDATE account_email_changes SET revert_until=created_at+interval '30 days' WHERE revert_hash=$1")
            .bind(token_hash(&original_revert)).execute(&db.pool).await?;

        if revert_successor_first {
            assert_eq!(s.revert(&successor_revert).await?, Outcome::Reverted);
            // A legacy revert could begin while confirmation held the
            // account lock, giving it a transaction start before installation.
            sqlx::query("UPDATE account_email_changes SET reverted_at=applied_at-interval '1 microsecond' WHERE revert_hash=$1")
                .bind(token_hash(&successor_revert)).execute(&db.pool).await?;
        }
        assert_eq!(s.revert(&original_revert).await?, Outcome::Reverted);
        assert_eq!(s.revert(&original_revert).await?, Outcome::Refused);
        assert_eq!(s.revert(&successor_revert).await?, Outcome::Refused);
        let email: String = sqlx::query_scalar(
            "SELECT email FROM accounts WHERE id=$1 AND email_verified_at IS NOT NULL",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(email, "old@example.invalid");
        db.close().await?;
    }
    Ok(())
}

async fn start_backup(
    service: &Service,
    account: Uuid,
    address: &str,
) -> TestResult<(String, String)> {
    let request = Request {
        email: address.into(),
        email_confirmation: address.into(),
        ..input(false, true)
    };
    assert_eq!(service.request(account, request).await?, Outcome::Requested);
    let links: (String, String) = sqlx::query_as(
        "SELECT
            (SELECT body FROM account_email_change_mail WHERE change_id=c.id AND purpose='confirm'),
            (SELECT body FROM account_email_change_mail WHERE change_id=c.id AND purpose='revert')
         FROM account_email_changes c WHERE account_id=$1 AND kind='backup' AND new_email=$2 AND applied_at IS NULL",
    )
    .bind(account)
    .bind(address)
    .fetch_one(&service.pool)
    .await?;
    Ok((
        links
            .0
            .rsplit('/')
            .next()
            .ok_or("missing confirmation link")?
            .into(),
        links
            .1
            .rsplit('/')
            .next()
            .ok_or("missing revert link")?
            .into(),
    ))
}

#[tokio::test]
async fn postgres_backup_revert_restores_exact_older_verification_and_refuses_replay() -> TestResult
{
    let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
    let legacy: OffsetDateTime = sqlx::query_scalar(
        "INSERT INTO account_backup_emails(account_id,email,verified_at)
         VALUES($1,'legacy@example.invalid',now()-interval '1 year') RETURNING verified_at",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    let (confirm, revert) = start_backup(&service, account, "replacement@example.invalid").await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::BackupConfirmed);

    let mut competing = db.pool.begin().await?;
    crate::accounts::claim_lock(&mut competing, "legacy@example.invalid").await?;
    assert_eq!(service.revert(&revert).await?, Outcome::Refused);
    let backup: String =
        sqlx::query_scalar("SELECT email FROM account_backup_emails WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(backup, "replacement@example.invalid");
    competing.rollback().await?;

    assert_eq!(
        service.clone().revert(&revert).await?,
        Outcome::BackupRestored
    );
    let restored: (String, OffsetDateTime) =
        sqlx::query_as("SELECT email,verified_at FROM account_backup_emails WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(restored, ("legacy@example.invalid".into(), legacy));
    assert!(confirmed_backup(&db.pool, account).await?);
    assert_eq!(service.revert(&revert).await?, Outcome::Refused);

    let (confirm, revert) = start_backup(&service, account, "another@example.invalid").await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::BackupConfirmed);
    let mut other = db.pool.begin().await?;
    crate::accounts::claim_lock(&mut other, "legacy@example.invalid").await?;
    assert!(crate::accounts::address_available(&mut other, None, "legacy@example.invalid").await?);
    sqlx::query(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('legacy@example.invalid','!fixture','active','en',now())",
    )
    .execute(&mut *other)
    .await?;
    other.commit().await?;
    assert_eq!(service.revert(&revert).await?, Outcome::BackupRemoved);
    assert!(!confirmed_backup(&db.pool, account).await?);
    db.close().await
}

#[tokio::test]
async fn postgres_primary_revert_restores_backup_across_delayed_swap_and_replacements() -> TestResult
{
    let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
    let (confirm, _) = start_backup(&service, account, "first@example.invalid").await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::BackupConfirmed);
    let original: OffsetDateTime =
        sqlx::query_scalar("SELECT verified_at FROM account_backup_emails WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;

    assert_eq!(
        service.request(account, input(false, false)).await?,
        Outcome::Requested
    );
    let (primary, revert): (String, String) = sqlx::query_as(
        "SELECT split_part(m.body,'/',6),split_part(r.body,'/',6)
         FROM account_email_changes c JOIN account_email_change_mail m ON c.id=m.change_id
         JOIN account_email_change_mail r ON c.id=r.change_id
         WHERE c.kind='primary' AND m.purpose='confirm' AND r.purpose='revert'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(service.confirm(&primary).await?, Outcome::Confirmed);
    let (confirm, _) = start_backup(&service, account, "new@example.invalid").await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::BackupConfirmed);
    sqlx::query("UPDATE account_email_changes SET apply_after=now() WHERE kind='primary'")
        .execute(&db.pool)
        .await?;
    assert_eq!(service.apply_due().await?, 1);
    sqlx::query("UPDATE accounts SET email_change_blocked_until=now() WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    let (confirm, later_revert) = start_backup(&service, account, "last@example.invalid").await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::BackupConfirmed);
    assert_eq!(service.revert(&revert).await?, Outcome::Reverted);
    let restored: (String, String, OffsetDateTime) = sqlx::query_as(
        "SELECT a.email,b.email,b.verified_at FROM accounts a
         JOIN account_backup_emails b ON b.account_id=a.id WHERE a.id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        restored,
        (
            "old@example.invalid".into(),
            "first@example.invalid".into(),
            original
        )
    );
    assert_eq!(service.revert(&later_revert).await?, Outcome::Refused);
    assert_eq!(service.revert(&revert).await?, Outcome::Refused);
    db.close().await
}

#[tokio::test]
async fn postgres_email_worker_delivers_and_applies_past_locked_candidates() -> TestResult {
    let (db, service, blocked) = setup().await?.ok_or("PostgreSQL required")?;
    let healthy: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         SELECT 'healthy@example.invalid',password_hash,'active','pl',now() FROM accounts WHERE id=$1
         RETURNING id",
    )
    .bind(blocked)
    .fetch_one(&db.pool)
    .await?;
    for (account, dest) in [
        (blocked, "new@example.invalid"),
        (healthy, "good@example.invalid"),
    ] {
        let request = Request {
            email: dest.into(),
            email_confirmation: dest.into(),
            ..input(false, false)
        };
        assert_eq!(service.request(account, request).await?, Outcome::Requested);
        let link: String =
            sqlx::query_scalar("SELECT body FROM account_email_change_mail WHERE recipient=$1")
                .bind(dest)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(
            service
                .confirm(link.rsplit('/').next().ok_or("no token")?)
                .await?,
            Outcome::Confirmed
        );
    }
    sqlx::query("UPDATE account_email_changes SET apply_after=created_at")
        .execute(&db.pool)
        .await?;

    let mut held = db.pool.begin().await?;
    crate::accounts::claim_lock(&mut held, "new@example.invalid").await?;
    let worker = Worker {
        service: service.clone(),
        sender: Arc::new(RejectOld),
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), worker.tick()).await??;
    let durable: (String, String, bool) = sqlx::query_as(
        "SELECT (SELECT email FROM accounts WHERE id=$1), (SELECT email FROM accounts WHERE id=$2),
                EXISTS(SELECT FROM account_email_change_mail
                       WHERE recipient='healthy@example.invalid' AND delivered_at IS NOT NULL)",
    )
    .bind(blocked)
    .bind(healthy)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        durable,
        (
            "old@example.invalid".into(),
            "good@example.invalid".into(),
            true
        )
    );
    held.rollback().await?;

    let restarted = Worker {
        service,
        sender: Arc::new(RejectOld),
    };
    restarted.tick().await?;
    let applied: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(blocked)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(applied, "new@example.invalid");
    assert_eq!(restarted.service.apply_due().await?, 0);
    db.close().await
}

#[tokio::test]
async fn postgres_recovery_migration_resumes_older_expired_attempt_within_original_bounds()
-> TestResult {
    let db = database::Database::open_to(Some(20261207200220))
        .await?
        .ok_or("PostgreSQL required")?;
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('owner@example.invalid',$1,'active','en',now()) RETURNING id",
    )
    .bind(password::hash("test-password")?)
    .fetch_one(&db.pool)
    .await?;
    let mut keys = crate::recovery_key::RecoveryKeys::new(db.pool.clone());
    keys.enabled = crate::recovery_key::Enabled(true);
    let key = keys.generate(account, "test-password").await?;
    keys.confirm(account, "test-password", &key).await?;
    let authority = Arc::new(TransactionalSecurity(crate::mfa::Mfa::new(
        db.pool.clone(),
        [9; 32],
    )));
    let stale = "a".repeat(64);
    let revert = "b".repeat(64);
    let mut tx = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    assert!(authority.proof(&mut tx, account, true, &key).await?);
    let (change, deadline): (Uuid, OffsetDateTime) = sqlx::query_as(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
               confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until)
         VALUES($1,'primary','owner@example.invalid','old-destination@example.invalid',
                $2,$3,true,now()-interval '9 days',now()-interval '1 day',now()+interval '2 days')
         RETURNING id,revert_until",
    )
    .bind(account)
    .bind(token_hash(&stale))
    .bind(token_hash(&revert))
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO account_email_change_mail(change_id,recipient,subject,body)
                 VALUES($1,'old-destination@example.invalid','fixture','legacy delivery')",
    )
    .bind(change)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    oteryn_db::migrate(&db.pool).await?;
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: authority,
    };
    let recover = |address: &str| {
        service.recover(RecoveryRequest {
            current_email: "owner@example.invalid".into(),
            email: address.into(),
            email_confirmation: address.into(),
            proof: key.clone(),
        })
    };
    for (index, address) in [
        "first@example.invalid",
        "second@example.invalid",
        "first@example.invalid",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(recover(address).await?, Outcome::Requested);
        let state: (Uuid, i32, OffsetDateTime, OffsetDateTime) = sqlx::query_as(
            "SELECT id,recovery_retries,revert_until,expires_at FROM account_email_changes",
        )
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(state, (change, index as i32 + 1, deadline, deadline));
        assert_eq!(
            recover(address).await?,
            Outcome::Refused,
            "live attempt cannot be replayed"
        );
        sqlx::query("UPDATE account_email_changes SET expires_at=clock_timestamp()-interval '1 second' WHERE id=$1")
            .bind(change).execute(&db.pool).await?;
    }
    assert_eq!(recover("fourth@example.invalid").await?, Outcome::Refused);
    assert_eq!(service.confirm(&stale).await?, Outcome::Refused);
    assert_eq!(service.revert(&revert).await?, Outcome::Cancelled);
    assert_eq!(recover("first@example.invalid").await?, Outcome::Refused);
    db.close().await
}

#[tokio::test]
async fn postgres_recovery_key_rotation_fences_old_email_attempt_and_allows_new_proof() -> TestResult
{
    let (db, mut service, account) = setup().await?.ok_or("PostgreSQL required")?;
    service.security = Arc::new(TransactionalSecurity(crate::mfa::Mfa::new(
        db.pool.clone(),
        [9; 32],
    )));
    let mut keys = crate::recovery_key::RecoveryKeys::new(db.pool.clone());
    keys.enabled = crate::recovery_key::Enabled(true);
    let generate = || async {
        let key = keys.generate(account, "test-password").await?;
        keys.confirm(account, "test-password", &key).await?;
        Ok::<_, crate::recovery_key::Error>(key)
    };
    let request = |key, address: &str| {
        service.recover(RecoveryRequest {
            current_email: "old@example.invalid".into(),
            email: address.into(),
            email_confirmation: address.into(),
            proof: key,
        })
    };
    let first = generate().await?;
    assert_eq!(
        request(first.clone(), "first@example.invalid").await?,
        Outcome::Requested
    );
    let (old_token, _) = tokens(&db.pool).await?;
    let new_key = generate().await?;
    assert_eq!(service.confirm(&old_token).await?, Outcome::Refused);
    sqlx::query(
        "UPDATE account_email_changes SET expires_at=clock_timestamp()-interval '1 second'",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(
        request(first, "second@example.invalid").await?,
        Outcome::Refused
    );
    assert_eq!(
        request(new_key, "second@example.invalid").await?,
        Outcome::Requested
    );
    let state: (i64, i64) = sqlx::query_as(
        "SELECT count(*),count(*) FILTER (WHERE cancelled_at IS NULL) FROM account_email_changes",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(state, (2, 1));
    db.close().await
}

#[tokio::test]
async fn postgres_restoring_backup_does_not_reactivate_its_old_password_reset_link() -> TestResult {
    let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
    let backup = "verified@example.invalid";
    sqlx::query(
        "INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,now())",
    )
    .bind(account)
    .bind(backup)
    .execute(&db.pool)
    .await?;
    let key = crate::reset::DeliveryKey::parse(&"11".repeat(32)).ok_or("missing delivery key")?;
    let issue_reset = || async {
        crate::reset::request(&db.pool, backup, &key).await?;
        let bytes: serde_json::Value = sqlx::query_scalar(
            "SELECT payload FROM outbox WHERE kind='email.password-reset' ORDER BY created_at DESC LIMIT 1",
        ).fetch_one(&db.pool).await?;
        key.open(&serde_json::from_value::<Vec<u8>>(
            bytes["ciphertext"].clone(),
        )?)
        .ok_or_else(|| Box::<dyn std::error::Error>::from("missing token"))
    };
    let old = issue_reset().await?;
    let (confirm, revert) = start_backup(&service, account, "replacement@example.invalid").await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::BackupConfirmed);
    assert_eq!(service.revert(&revert).await?, Outcome::BackupRestored);
    crate::breach::tests::allow(&db.pool, "new secure password").await?;
    let complete = |token| {
        crate::reset::complete(
            &db.pool,
            crate::reset::Input {
                email: backup.into(),
                token,
                password: "new secure password".into(),
                password_confirmation: "new secure password".into(),
            },
        )
    };
    assert_eq!(complete(old).await?, crate::reset::Completion::Refused);
    sqlx::query("UPDATE account_password_resets SET created_at=now()-interval '61 seconds'")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        complete(issue_reset().await?).await?,
        crate::reset::Completion::Completed
    );
    db.close().await
}

#[tokio::test]
async fn postgres_signed_in_backup_recovery_resumes_only_its_original_kind() -> TestResult {
    let (db, mut service, account) = setup().await?.ok_or("PostgreSQL required")?;
    service.security = Arc::new(TransactionalSecurity(crate::mfa::Mfa::new(
        db.pool.clone(),
        [9; 32],
    )));
    let mut keys = crate::recovery_key::RecoveryKeys::new(db.pool.clone());
    keys.enabled = crate::recovery_key::Enabled(true);
    let key = keys.generate(account, "test-password").await?;
    keys.confirm(account, "test-password", &key).await?;
    let backup_request = |address: &str| Request {
        email: address.into(),
        email_confirmation: address.into(),
        proof: key.clone(),
        ..input(true, true)
    };
    assert_eq!(
        service
            .request(account, backup_request("lost@example.invalid"))
            .await?,
        Outcome::Requested
    );
    let (stale, _) = tokens(&db.pool).await?;
    sqlx::query(
        "UPDATE account_email_changes SET expires_at=clock_timestamp()-interval '1 second'",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(
        service
            .recover(RecoveryRequest {
                current_email: "old@example.invalid".into(),
                email: "primary@example.invalid".into(),
                email_confirmation: "primary@example.invalid".into(),
                proof: key.clone(),
            })
            .await?,
        Outcome::Refused,
    );
    let mut bad_password = backup_request("backup@example.invalid");
    bad_password.current_password = "incorrect".into();
    assert_eq!(
        service.request(account, bad_password).await?,
        Outcome::Refused
    );
    let mut held = db.pool.begin().await?;
    let holder = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *held)
        .await?;
    crate::accounts::claim_lock(&mut held, "lost@example.invalid").await?;
    let waiting_service = service.clone();
    let waiting_token = stale.clone();
    let waiting = tokio::spawn(async move { waiting_service.confirm(&waiting_token).await });
    wait_for_claim(&db.pool, holder).await?;
    assert_eq!(
        service
            .request(account, backup_request("backup@example.invalid"))
            .await?,
        Outcome::Requested
    );
    held.rollback().await?;
    assert_eq!(waiting.await??, Outcome::Refused);
    let (fresh, _) = tokens(&db.pool).await?;
    assert_ne!(fresh, stale);
    assert_eq!(service.confirm(&stale).await?, Outcome::Refused);
    assert_eq!(service.confirm(&fresh).await?, Outcome::BackupConfirmed);
    let state: (String, String, i64) = sqlx::query_as(
        "SELECT a.email,b.email,(SELECT count(*) FROM account_email_changes)
         FROM accounts a JOIN account_backup_emails b ON b.account_id=a.id WHERE a.id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        state,
        (
            "old@example.invalid".into(),
            "backup@example.invalid".into(),
            1
        )
    );
    db.close().await
}

#[tokio::test]
async fn postgres_migration_recovers_proven_legacy_backup_predecessors_only() -> TestResult {
    let db = database::Database::open_to(Some(20261207200220))
        .await?
        .ok_or("PostgreSQL required")?;
    let mut fixtures = Vec::new();
    for ambiguous in [false, true] {
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,'!fixture','active','en',now()) RETURNING id",
        )
        .bind(format!("owner-{ambiguous}@example.invalid"))
        .fetch_one(&db.pool)
        .await?;
        let token = format!("{:064x}", Uuid::now_v7().as_u128());
        let (earlier, later): (OffsetDateTime, OffsetDateTime) = sqlx::query_as(
            "WITH old_backup AS (
                INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,revert_hash,
                    immediate,confirmed_at,applied_at,apply_after,expires_at,revert_until)
                SELECT id,'backup',email,'original@example.invalid',sha256(id::text::bytea),
                    sha256((id::text||'-original')::bytea),true,now()-interval '3 days',
                    now()-interval '3 days',now()-interval '3 days',now()+interval '1 day',now()+interval '20 days'
                FROM accounts WHERE id=$1 RETURNING applied_at
             ), replacement AS (
                INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,revert_hash,
                    immediate,confirmed_at,applied_at,apply_after,expires_at,revert_until)
                SELECT id,'backup',email,'replacement@example.invalid',sha256((id::text||'-later')::bytea),
                    $2,true,now()-interval '1 day',now()-interval '1 day',now()-interval '1 day',
                    now()+interval '1 day',now()+interval '29 days'
                FROM accounts WHERE id=$1 RETURNING applied_at
             ) SELECT old_backup.applied_at,replacement.applied_at FROM old_backup,replacement",
        ).bind(account).bind(token_hash(&token)).fetch_one(&db.pool).await?;
        // Distinct accounts cannot claim the same restored address.
        sqlx::query(
            "UPDATE account_email_changes SET new_email=$2 WHERE account_id=$1 AND applied_at=$3",
        )
        .bind(account)
        .bind(format!("original-{ambiguous}@example.invalid"))
        .bind(earlier)
        .execute(&db.pool)
        .await?;
        if ambiguous {
            sqlx::query(
                "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,
                    revert_hash,immediate,confirmed_at,applied_at,apply_after,expires_at,revert_until)
                 SELECT id,'primary','previous@example.invalid',email,sha256((id::text||'-primary')::bytea),
                    sha256((id::text||'-previous')::bytea),true,now()-interval '2 days',now()-interval '2 days',
                    now()-interval '2 days',now()+interval '1 day',now()+interval '28 days'
                 FROM accounts WHERE id=$1",
            ).bind(account).execute(&db.pool).await?;
        }
        sqlx::query(
            "INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,$3)",
        )
        .bind(account)
        .bind("replacement@example.invalid")
        .bind(later)
        .execute(&db.pool)
        .await?;
        fixtures.push((account, token, earlier, ambiguous));
    }
    oteryn_db::migrate(&db.pool).await?;
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(Authority),
    };
    for (account, token, earlier, ambiguous) in fixtures {
        let outcome = service.revert(&token).await?;
        let backup: Option<(String, OffsetDateTime)> = sqlx::query_as(
            "SELECT email,verified_at FROM account_backup_emails WHERE account_id=$1",
        )
        .bind(account)
        .fetch_optional(&db.pool)
        .await?;
        if ambiguous {
            assert_eq!(outcome, Outcome::BackupRemoved);
            assert_eq!(backup, None);
        } else {
            assert_eq!(outcome, Outcome::BackupRestored);
            assert_eq!(
                backup,
                Some(("original-false@example.invalid".into(), earlier))
            );
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_owner_management_with_recovery_key_fences_session_and_consumes_once() -> TestResult
{
    let (db, mut service, account) = setup().await?.ok_or("PostgreSQL required")?;
    service.security = Arc::new(TransactionalSecurity(crate::mfa::Mfa::new(
        db.pool.clone(),
        [9; 32],
    )));
    let mut keys = crate::recovery_key::RecoveryKeys::new(db.pool.clone());
    keys.enabled = crate::recovery_key::Enabled(true);
    let key = keys.generate(account, "test-password").await?;
    keys.confirm(account, "test-password", &key).await?;
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,'backup@example.invalid',now())")
        .bind(account).execute(&db.pool).await?;
    let csrf = "a".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
         VALUES(sha256('owner session'::bytea),$1,$2,'fixture',now()+interval '1 hour',now()+interval '2 hours')",
    ).bind(account).bind(&csrf).execute(&db.pool).await?;
    let version = service
        .settings(account)
        .await?
        .backup
        .ok_or("missing backup")?
        .version;
    let post = |binding: String| {
        service.manage(
            crate::mutation_actor::MutationActor::browser(account, binding),
            ManageRequest {
                action: ManageAction::RemoveBackup,
                target: version.clone(),
                current_password: "test-password".into(),
                proof: key.clone(),
                recovery: true,
            },
        )
    };
    assert_eq!(post("b".repeat(64)).await?, Outcome::Refused);
    assert!(confirmed_backup(&db.pool, account).await?);
    assert_eq!(post(csrf.clone()).await?, Outcome::BackupRemoved);
    assert_eq!(post(csrf).await?, Outcome::Refused);
    let (sessions, used): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM web_sessions WHERE account_id=$1),
                (SELECT count(*) FROM account_recovery_key_events WHERE account_id=$1 AND kind='used')",
    ).bind(account).fetch_one(&db.pool).await?;
    assert_eq!((sessions, used), (0, 1));
    assert!(!confirmed_backup(&db.pool, account).await?);
    db.close().await
}
