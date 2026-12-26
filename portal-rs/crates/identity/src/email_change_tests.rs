#![allow(clippy::unwrap_used)]
use super::*;
#[path = "email_change_test_db.rs"]
mod database;
type TestResult = Result<(), Box<dyn std::error::Error>>;
struct Authority;
impl Security for Authority {
    fn prepare_recovery<'a>(
        &'a self,
        _: &'a PgPool,
        _: Option<Uuid>,
        raw: &'a str,
        _: bool,
    ) -> FutureResult<'a, Option<String>> {
        Box::pin(async move { Ok(Some(raw.to_owned())) })
    }

    fn proof<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: Uuid,
        _: bool,
        proof: &'a str,
        _: bool,
    ) -> FutureResult<'a, Option<VerifiedProof>> {
        Box::pin(
            async move { Ok((proof == "verified-test-proof").then_some(VerifiedProof::Current)) },
        )
    }
    fn revoke<'a>(&'a self, _: &'a mut PgConnection, _: Uuid) -> FutureResult<'a, bool> {
        Box::pin(async { Ok(true) })
    }
}
async fn setup() -> Result<Option<(database::Database, Service, Uuid)>, Box<dyn std::error::Error>>
{
    let Some(db) = database::Database::open_ready().await? else {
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
// Advance only the delivery clock after the real sender accepts the notice.
async fn age_delivered_notice(service: &Service) -> TestResult {
    Worker {
        service: service.clone(),
        sender: Arc::new(oteryn_notify::CaptureSender::default()),
    }
    .tick()
    .await?;
    let aged = sqlx::query(
        "UPDATE account_email_change_mail m SET delivered_at=now()-interval '168 hours'
         FROM account_email_changes c WHERE c.id=m.change_id AND c.kind='primary' AND NOT c.immediate
           AND c.cancelled_at IS NULL AND m.recipient=c.old_email AND m.delivered_at IS NOT NULL",
    )
    .execute(&service.pool)
    .await?;
    assert_eq!(aged.rows_affected(), 1);
    Ok(())
}

// Record that SMTP accepted every old-address notice a full cancellation
// window ago, which a delayed primary change needs before it applies.
async fn age_old_address_notices(pool: &PgPool) -> TestResult {
    sqlx::query(
        "UPDATE account_email_change_mail m SET delivered_at=now()-interval '168 hours'
         FROM account_email_changes c WHERE c.id=m.change_id AND m.recipient=c.old_email",
    )
    .execute(pool)
    .await?;
    Ok(())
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
            "confirm-primary",
            "confirm-backup",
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
fn run_with_delivery_dispositions(test: &str) -> TestResult {
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test])
        .env("PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED", "true")
        .status()?;
    assert!(status.success(), "{test} with delivery dispositions");
    Ok(())
}

#[tokio::test]
async fn immediate_change_revert_and_cooldown() -> TestResult {
    if !delivery_dispositions_enabled() {
        return run_with_delivery_dispositions(
            "email_change::tests::immediate_change_revert_and_cooldown",
        );
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    let handle = crate::native_recovery_test_support::handle(&db.pool, id).await?;
    assert!(!crate::native_recovery_test_support::revoked(&db.pool, &handle).await?);
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, id).await?;
    assert_eq!(
        oteryn_db::test_support::contend_authority_writer(
            &db.pool,
            &session,
            s.request(id, input(true, false))
        )
        .await??,
        Outcome::Requested
    );
    let (confirm, revert) = tokens(&db.pool).await?;
    assert_eq!(s.confirm("not-a-token").await?, Outcome::Refused);
    assert!(crate::native_recovery_test_support::revoked(&db.pool, &handle).await?);
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, id).await?;
    assert_eq!(
        oteryn_db::test_support::contend_authority_writer(&db.pool, &session, s.confirm(&confirm))
            .await??,
        Outcome::Changed
    );
    assert!(crate::native_recovery_test_support::revoked(&db.pool, &handle).await?);
    assert_eq!(s.confirm(&confirm).await?, Outcome::Refused);
    let mut tx = db.pool.begin().await?;
    assert!(!trade_allowed(&mut tx, id).await?);
    tx.rollback().await?;
    assert_eq!(s.request(id, input(true, false)).await?, Outcome::Refused);
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, id).await?;
    assert_eq!(
        oteryn_db::test_support::contend_authority_writer(&db.pool, &session, s.revert(&revert))
            .await??,
        Outcome::Reverted
    );
    assert_eq!(s.revert(&revert).await?, Outcome::Refused);
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(email, "old@example.invalid");
    db.close().await?;
    Ok(())
}
/// A late old-address notice still gives the owner a full cancellation
/// window, and the change does not expire before that window ends.
#[tokio::test]
async fn delayed_change_waits_from_late_notice_delivery() -> TestResult {
    if !delivery_dispositions_enabled() {
        return run_with_delivery_dispositions(
            "email_change::tests::delayed_change_waits_from_late_notice_delivery",
        );
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    assert_eq!(
        s.request(id, input(false, false)).await?,
        Outcome::Requested
    );
    let (confirm, _) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Confirmed);
    // SMTP accepts the old-address notice two days after the request.
    sqlx::query(
        "UPDATE account_email_changes SET created_at=created_at-interval '2 days',
            apply_after=apply_after-interval '2 days',expires_at=expires_at-interval '2 days',
            revert_until=revert_until-interval '2 days'",
    )
    .execute(&db.pool)
    .await?;
    Worker {
        service: s.clone(),
        sender: Arc::new(oteryn_notify::CaptureSender::default()),
    }
    .tick()
    .await?;
    // A full cancellation window then passes after that delivery.
    sqlx::query(
        "UPDATE account_email_changes SET created_at=created_at-interval '168 hours',
            apply_after=apply_after-interval '168 hours',expires_at=expires_at-interval '168 hours',
            revert_until=revert_until-interval '168 hours'",
    )
    .execute(&db.pool)
    .await?;
    let aged = sqlx::query(
        "UPDATE account_email_change_mail m SET delivered_at=delivered_at-interval '168 hours'
         FROM account_email_changes c WHERE c.id=m.change_id AND m.recipient=c.old_email
           AND m.delivered_at IS NOT NULL",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(aged.rows_affected(), 1);
    assert_eq!(s.apply_due().await?, 1);
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(email, "new@example.invalid");
    db.close().await?;
    Ok(())
}

/// A notice delivered late but before confirmation still extends the change,
/// so it applies once a full cancellation window has passed after delivery.
#[tokio::test]
async fn late_notice_before_confirmation_extends_change() -> TestResult {
    if !delivery_dispositions_enabled() {
        return run_with_delivery_dispositions(
            "email_change::tests::late_notice_before_confirmation_extends_change",
        );
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    assert_eq!(
        s.request(id, input(false, false)).await?,
        Outcome::Requested
    );
    let (confirm, _) = tokens(&db.pool).await?;
    // SMTP accepts both mails two days after the request.
    sqlx::query(
        "UPDATE account_email_changes SET created_at=created_at-interval '2 days',
            apply_after=apply_after-interval '2 days',expires_at=expires_at-interval '2 days',
            revert_until=revert_until-interval '2 days'",
    )
    .execute(&db.pool)
    .await?;
    Worker {
        service: s.clone(),
        sender: Arc::new(oteryn_notify::CaptureSender::default()),
    }
    .tick()
    .await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Confirmed);
    sqlx::query(
        "UPDATE account_email_changes SET created_at=created_at-interval '168 hours',
            apply_after=apply_after-interval '168 hours',expires_at=expires_at-interval '168 hours',
            revert_until=revert_until-interval '168 hours',
            confirmed_at=confirmed_at-interval '168 hours'",
    )
    .execute(&db.pool)
    .await?;
    let aged = sqlx::query(
        "UPDATE account_email_change_mail m SET delivered_at=delivered_at-interval '168 hours'
         FROM account_email_changes c WHERE c.id=m.change_id AND m.recipient=c.old_email
           AND m.delivered_at IS NOT NULL",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(aged.rows_affected(), 1);
    assert_eq!(s.apply_due().await?, 1);
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(email, "new@example.invalid");
    db.close().await?;
    Ok(())
}

/// A notice delivered after the change expired does not revive it.
#[tokio::test]
async fn notice_delivered_after_expiry_does_not_extend() -> TestResult {
    if !delivery_dispositions_enabled() {
        return run_with_delivery_dispositions(
            "email_change::tests::notice_delivered_after_expiry_does_not_extend",
        );
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((db, s, id)) = setup().await? else {
        return Ok(());
    };
    assert_eq!(
        s.request(id, input(false, false)).await?,
        Outcome::Requested
    );
    let (confirm, _) = tokens(&db.pool).await?;
    assert_eq!(s.confirm(&confirm).await?, Outcome::Confirmed);
    sqlx::query(
        "UPDATE account_email_changes SET created_at=created_at-interval '9 days',
            apply_after=apply_after-interval '9 days',expires_at=expires_at-interval '9 days',
            revert_until=revert_until-interval '9 days',
            confirmed_at=confirmed_at-interval '9 days'",
    )
    .execute(&db.pool)
    .await?;
    Worker {
        service: s.clone(),
        sender: Arc::new(oteryn_notify::CaptureSender::default()),
    }
    .tick()
    .await?;
    let delivered: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM account_email_change_mail m JOIN account_email_changes c
           ON c.id=m.change_id WHERE m.recipient=c.old_email AND m.delivered_at IS NOT NULL)",
    )
    .fetch_one(&db.pool)
    .await?;
    assert!(delivered);
    let expired: bool =
        sqlx::query_scalar("SELECT expires_at<=statement_timestamp() FROM account_email_changes")
            .fetch_one(&db.pool)
            .await?;
    assert!(expired);
    assert_eq!(s.apply_due().await?, 0);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn delayed_change_requires_confirmation_and_worker() -> TestResult {
    if !delivery_dispositions_enabled() {
        return run_with_delivery_dispositions(
            "email_change::tests::delayed_change_requires_confirmation_and_worker",
        );
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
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
    age_delivered_notice(&s).await?;
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, id).await?;
    // The sweep defers a change when the ingress lock outlasts its lock budget.
    // Hold the lock through the first sweep, then run an uncontended sweep.
    let mut reader = db.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended('admin-control-http',0))")
        .execute(&mut *reader)
        .await?;
    assert_eq!(s.apply_due().await?, 0);
    let browser_session_exists = || {
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT FROM web_sessions WHERE id_hash=$1)")
            .bind(&session)
            .fetch_one(&db.pool)
    };
    assert!(browser_session_exists().await?);
    reader.commit().await?;

    assert_eq!(s.apply_due().await?, 1);
    assert!(!browser_session_exists().await?);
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
    let replacement = keys
        .generate_with_step_up(account, "test-password", &key)
        .await?;
    let mut request = input(true, false);
    request.proof = replacement.clone();
    assert_eq!(service.request(account, request).await?, Outcome::Refused);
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
            AND NOT EXISTS(SELECT 1 FROM account_email_changes WHERE account_id=$1)
            AND EXISTS(SELECT 1 FROM account_recovery_key_candidates WHERE account_id=$1)",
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
    assert!(matches!(
        keys.confirm(account, "test-password", &replacement).await,
        Err(crate::recovery_key::Error::Rejected)
    ));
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
    age_delivered_notice(&s).await?;
    sqlx::query(
        "INSERT INTO account_email_change_mail(change_id,recipient,subject,body,delivered_at)
         SELECT c.id,c.old_email,'Delivered fixture','',now()-interval '8 days'
         FROM account_email_changes c JOIN accounts a ON a.id=c.account_id WHERE a.status='suspended'",
    )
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
        fn prepare_recovery<'a>(
            &'a self,
            _: &'a PgPool,
            _: Option<Uuid>,
            raw: &'a str,
            _: bool,
        ) -> FutureResult<'a, Option<String>> {
            Box::pin(async move { Ok(Some(raw.to_owned())) })
        }

        fn proof<'a>(
            &'a self,
            _: &'a mut PgConnection,
            _: Uuid,
            _: bool,
            _: &'a str,
            _: bool,
        ) -> FutureResult<'a, Option<VerifiedProof>> {
            Box::pin(async { Ok(Some(VerifiedProof::Current)) })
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
struct RejectRecipient(&'static str);
impl oteryn_notify::EmailSender for RejectRecipient {
    fn send<'a>(&'a self, email: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async move {
            if email.recipient == self.0 {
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

    let Some(db) = database::Database::open_ready().await? else {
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
async fn rollback_email_change_worker_preserves_pending_staff_notice() -> TestResult {
    let (db, service, account) = setup().await?.ok_or("PostgreSQL is required")?;
    // Database::open already applies the panels migration. A rolled-back worker
    // runs against that same schema and must still deliver the pending notices.
    assert_eq!(
        service.request(account, input(false, false)).await?,
        Outcome::Requested
    );
    let body = "Proposed email change\n\nnew-staff@example.invalid\n\nhttps://portal.example.invalid/pl/account/security/email";
    let notice: Uuid = sqlx::query_scalar(
        "WITH account AS (
            INSERT INTO accounts(email,password_hash,status,locale)
            VALUES ('staff-target@example.invalid','!fixture','active','pl') RETURNING id
         ), change AS (
            INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
                confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until,
                initiated_by_staff)
            SELECT id,'primary','staff-target@example.invalid','new-staff@example.invalid',
                sha256('confirm'::bytea),sha256('revert'::bytea),false,
                now()+interval '7 days',now()+interval '8 days',now()+interval '30 days',true
            FROM account RETURNING id,old_email
         )
         INSERT INTO account_email_change_mail(change_id,recipient,subject,body,created_at)
         SELECT id,old_email,'Fixture',$1,now()-interval '1 day' FROM change RETURNING id",
    )
    .bind(body)
    .fetch_one(&db.pool)
    .await?;
    let worker = Worker {
        service,
        sender: Arc::new(RejectRecipient("staff-target@example.invalid")),
    };
    worker.tick().await?;
    let state: (bool, bool, i32, bool) = sqlx::query_as(
        "SELECT body=$2, delivered_at IS NULL, delivery_attempts, next_attempt_at>clock_timestamp()
         FROM account_email_change_mail WHERE id=$1",
    )
    .bind(notice)
    .bind(body)
    .fetch_one(&db.pool)
    .await?;
    let confirmation_delivered: bool = sqlx::query_scalar(
        "SELECT delivered_at IS NOT NULL FROM account_email_change_mail
         WHERE recipient='new@example.invalid'",
    )
    .fetch_one(&db.pool)
    .await?;
    db.close().await?;
    assert_eq!(state, (true, true, 1, true));
    assert!(confirmation_delivered);
    Ok(())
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

    let Some(db) = database::Database::open_ready().await? else {
        return Ok(());
    };
    // Database::open already applies the panels migration. A rolled-back worker
    // runs against that same schema and must still deliver the pending notices.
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
            ("expired notice", false, true, true, 0),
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
async fn rollback_worker_checks_delivery_and_quarantine_state_per_notice() -> TestResult {
    #[derive(Debug, Default)]
    struct Deliveries(std::sync::Mutex<Vec<(String, String)>>);

    impl oteryn_notify::EmailSender for Deliveries {
        fn send<'a>(
            &'a self,
            email: &'a oteryn_notify::Email,
        ) -> oteryn_notify::NotifyFuture<'a, ()> {
            Box::pin(async move {
                self.0
                    .lock()
                    .unwrap()
                    .push((email.recipient.clone(), email.text.clone()));
                Ok(())
            })
        }
    }

    let (db, service, account) = setup().await?.ok_or("PostgreSQL is required")?;
    let change: Uuid = sqlx::query_scalar(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
            confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until,
            initiated_by_staff)
         VALUES ($1,'primary','old@example.invalid','new@example.invalid',
            sha256('confirm'::bytea),sha256('revert'::bytea),false,
            now()+interval '7 days',now()+interval '8 days',now()+interval '30 days',true)
         RETURNING id",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    let sender = Arc::new(Deliveries::default());
    let worker = Worker {
        service,
        sender: sender.clone(),
    };
    let token_route = format!("/email-change/confirm/{}", "a".repeat(64));
    let cases = [
        (
            "old@example.invalid",
            "/en/account/security/email",
            true,
            false,
        ),
        (
            "old@example.invalid",
            "/pl/account/security/email",
            true,
            false,
        ),
        (
            "old@example.invalid",
            "/en/account/security/email?extra=1",
            false,
            true,
        ),
        ("old@example.invalid", token_route.as_str(), false, true),
        (
            "new@example.invalid",
            "/en/account/security/email",
            false,
            false,
        ),
    ];
    for (recipient, route, delivered, quarantined) in cases {
        let body = format!(
            "Review the requested change.\n\nnew@example.invalid\n\n{}{route}",
            worker.service.origin
        );
        let mail: Uuid = sqlx::query_scalar(
            "INSERT INTO account_email_change_mail(change_id,recipient,subject,body)
             VALUES($1,$2,'Email security',$3) RETURNING id",
        )
        .bind(change)
        .bind(recipient)
        .bind(&body)
        .fetch_one(&db.pool)
        .await?;
        worker.tick().await?;
        let state: (bool, bool, bool) = sqlx::query_as(
            "SELECT delivered_at IS NOT NULL, next_attempt_at='infinity', body=''
             FROM account_email_change_mail WHERE id=$1",
        )
        .bind(mail)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(
            state,
            (delivered, quarantined, delivered || quarantined),
            "{recipient} {route}"
        );
        assert_eq!(
            sender
                .0
                .lock()
                .unwrap()
                .contains(&(recipient.to_owned(), body)),
            delivered
        );
    }
    assert_eq!(sender.0.lock().unwrap().len(), 2);
    db.close().await
}

#[tokio::test]
async fn rollback_worker_reissues_only_live_quarantined_staff_notices() -> TestResult {
    use oteryn_db::outbox::Cleanup;
    use sha2::{Digest, Sha256};

    #[derive(Debug, Default)]
    struct Recorder(std::sync::Mutex<Vec<(Uuid, String, String)>>);

    impl oteryn_notify::EmailSender for Recorder {
        fn send<'a>(
            &'a self,
            email: &'a oteryn_notify::Email,
        ) -> oteryn_notify::NotifyFuture<'a, ()> {
            Box::pin(async move {
                let mut attempts = self.0.lock().unwrap();
                let retry = attempts.iter().any(|(id, _, _)| *id == email.id);
                attempts.push((email.id, email.recipient.clone(), email.text.clone()));
                if retry {
                    Ok(())
                } else {
                    Err("temporary refusal".into())
                }
            })
        }
    }

    let Some((db, mut service, _)) = setup().await? else {
        return Ok(());
    };
    // Restore the rows left by the older worker. The producer wrote one notice
    // in the same transaction as the proposal, with the locale in its subject.
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        "WITH fixtures(name, subject) AS (VALUES
             ('en', 'Email security'), ('pl', 'Bezpieczeństwo adresu e-mail'),
             ('expired', 'Email security'), ('approved', 'Email security'),
             ('cancelled', 'Email security'), ('other-recipient', 'Email security'),
             ('changed-owner', 'Email security'), ('ordinary', 'Email security'),
             ('unknown-subject', 'Unknown'), ('later-mail', 'Email security'),
             ('already-delivered', 'Email security'), ('duplicate', 'Email security')
         ), owners AS (
             INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             SELECT name || '@example.invalid','!fixture','active','en',now()
             FROM fixtures RETURNING id,email
         ), proposals AS (
             INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
                confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until,
                initiated_by_staff,owner_approved_at,cancelled_at,created_at)
             SELECT id,'primary',
                CASE WHEN name='changed-owner' THEN 'former@example.invalid' ELSE email END,
                'new@example.invalid',sha256(('confirm-' || name)::bytea),
                sha256(('revert-' || name)::bytea),false,now()+interval '6 days',
                now()+CASE WHEN name='expired' THEN interval '-1 hour' ELSE interval '7 days' END,
                now()+interval '29 days',name<>'ordinary',
                CASE WHEN name='approved' THEN now() END,
                CASE WHEN name='cancelled' THEN now() END,now()-interval '1 day'
             FROM owners JOIN fixtures ON email=name || '@example.invalid'
             RETURNING id,account_id,old_email,created_at
         )
         INSERT INTO account_email_change_mail(change_id,recipient,subject,body,
             next_attempt_at,created_at,delivered_at)
         SELECT proposals.id,CASE WHEN name='other-recipient' THEN 'wrong@example.invalid'
                                  ELSE old_email END,subject,'','infinity',
             proposals.created_at+CASE WHEN name='later-mail' THEN interval '1 second'
                                       ELSE interval '0 seconds' END,
             CASE WHEN name='already-delivered' THEN now() END
         FROM proposals JOIN owners ON owners.id=account_id
         JOIN fixtures ON owners.email=name || '@example.invalid'
         RETURNING id,recipient,subject",
    )
    .fetch_all(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_email_change_mail(change_id,recipient,subject,body,delivered_at)
         SELECT change_id,recipient,subject,'',now()
         FROM account_email_change_mail WHERE recipient='duplicate@example.invalid'",
    )
    .execute(&db.pool)
    .await?;
    let eligible: Vec<_> = rows
        .iter()
        .filter(|(_, recipient, _)| {
            matches!(
                recipient.as_str(),
                "en@example.invalid" | "pl@example.invalid"
            )
        })
        .collect();
    let state = || {
        sqlx::query_as::<_, (Uuid, bool, bool)>(
            "SELECT id, delivered_at IS NOT NULL, next_attempt_at='infinity'
             FROM account_email_change_mail ORDER BY id",
        )
        .fetch_all(&db.pool)
    };
    let before = state().await?;
    let sender = Arc::new(Recorder::default());
    let worker = |service| Worker {
        service,
        sender: sender.clone(),
    };
    service.enabled = false;
    assert!(worker(service.clone()).clean().await.is_err());
    assert!(sender.0.lock().unwrap().is_empty());
    assert_eq!(state().await?, before);

    service.enabled = true;
    assert!(
        worker(Service {
            origin: "https://user@portal.example.invalid".into(),
            ..service.clone()
        })
        .clean()
        .await
        .is_err()
    );
    assert!(sender.0.lock().unwrap().is_empty());
    assert_eq!(state().await?, before);

    worker(service.clone()).clean().await?;
    assert_eq!(
        sender.0.lock().unwrap().len(),
        2,
        "both old notices must be reissued"
    );
    for (id, recipient, _) in &eligible {
        let locale = recipient.split_once('@').unwrap().0;
        let link = format!("{}/{locale}/account/security/email", service.origin);
        let (body, attempts, backed_off, unsent): (String, i32, bool, bool) = sqlx::query_as(
            "SELECT body, delivery_attempts, next_attempt_at>clock_timestamp(), delivered_at IS NULL
             FROM account_email_change_mail WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!((attempts, backed_off, unsent), (1, true, true));
        assert!(body.ends_with(&format!("\n\n{link}")));
        assert!(!body.contains("/email-change/"));
        assert!(
            sender
                .0
                .lock()
                .unwrap()
                .contains(&(*id, recipient.clone(), body))
        );
    }
    worker(service.clone()).clean().await?;
    assert_eq!(
        sender.0.lock().unwrap().len(),
        2,
        "the restart must respect backoff"
    );
    sqlx::query(
        "UPDATE account_email_change_mail SET next_attempt_at=now() WHERE delivery_attempts=1",
    )
    .execute(&db.pool)
    .await?;
    let first = worker(service.clone());
    let second = worker(service);
    tokio::try_join!(first.clean(), second.clean())?;
    first.clean().await?;
    assert_eq!(
        sender.0.lock().unwrap().len(),
        4,
        "one retry for each stable mail ID"
    );
    let after: Vec<(Uuid, bool, bool, bool)> = sqlx::query_as(
        "SELECT id, delivered_at IS NOT NULL, next_attempt_at='infinity', body=''
         FROM account_email_change_mail ORDER BY id",
    )
    .fetch_all(&db.pool)
    .await?;
    let expected: Vec<_> = before
        .into_iter()
        .map(|(id, delivered, quarantined)| {
            if eligible.iter().any(|(mail, _, _)| *mail == id) {
                (id, true, false, true)
            } else {
                (id, delivered, quarantined, true)
            }
        })
        .collect();
    assert_eq!(after, expected);

    // The owner export reads delivery metadata from the same row.
    let token = "a".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
             idle_expires_at,absolute_expires_at,sudo_until)
         SELECT $1,id,$2,'mail test',now()+interval '1 hour',now()+interval '1 day',
             now()+interval '5 minutes' FROM accounts WHERE email='en@example.invalid'",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind("c".repeat(64))
    .execute(&db.pool)
    .await?;
    let export = crate::export::download(
        &db.pool,
        &crate::export::ExportConfig { enabled: true },
        &token,
    )
    .await
    .map_err(|status| status.to_string())?;
    let notices = export["account_email_change_mail"]
        .as_array()
        .ok_or("missing export section")?;
    let (id, recipient, subject) = eligible
        .iter()
        .find(|(_, address, _)| address == "en@example.invalid")
        .unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["id"], id.to_string());
    assert_eq!(notices[0]["recipient"], recipient.as_str());
    assert_eq!(notices[0]["subject"], subject.as_str());
    assert!(notices[0]["delivered_at"].is_string());
    assert!(notices[0].get("body").is_none());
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
        sender: Arc::new(RejectRecipient("old@example.invalid")),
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

#[tokio::test]
async fn delayed_primary_requires_old_address_notice_and_cancellation_window() -> TestResult {
    for (locale, assisted, confirm_late, cancel) in [
        ("en", false, false, false),
        ("pl", true, false, false),
        ("pl", false, true, true),
        ("en", true, true, true),
    ] {
        let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
        sqlx::query("UPDATE accounts SET locale=$2 WHERE id=$1")
            .bind(account)
            .bind(locale)
            .execute(&db.pool)
            .await?;
        let worker_pool =
            database::Database::connect(&db.schema, &db.pool.connect_options()).await?;
        if assisted {
            // Seed the staff panel's unapproved proposal and deliver its settings link.
            // Owner proof must create a separate request with a separate cancellation link.
            let mut tx = db.pool.begin().await?;
            let proposal: Uuid = sqlx::query_scalar(
                "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
                    confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until,
                    initiated_by_staff)
                 VALUES($1,'primary','old@example.invalid','new@example.invalid',
                    $2,$3,false,now()+interval '7 days',now()+interval '8 days',
                    now()+interval '30 days',true) RETURNING id",
            )
            .bind(account)
            .bind(token_hash(&"a".repeat(64)))
            .bind(token_hash(&"b".repeat(64)))
            .fetch_one(&mut *tx)
            .await?;
            mail::enqueue(
                &mut tx,
                proposal,
                "old@example.invalid",
                locale,
                "assisted",
                &format!("{}/{locale}/account/security/email", service.origin),
            )
            .await?;
            tx.commit().await?;
            let worker = Worker {
                service: Service {
                    pool: worker_pool.clone(),
                    ..service.clone()
                },
                sender: Arc::new(oteryn_notify::CaptureSender::default()),
            };
            oteryn_db::outbox::Cleanup::clean(&worker).await?;
            assert_eq!(service.confirm(&"a".repeat(64)).await?, Outcome::Refused);
            // Age the unrelated receipt so it would otherwise satisfy the wait.
            sqlx::query("UPDATE account_email_change_mail SET delivered_at=delivered_at-interval '8 days' WHERE change_id=$1")
                .bind(proposal)
                .execute(&db.pool)
                .await?;
        }

        assert_eq!(
            service.request(account, input(false, false)).await?,
            Outcome::Requested
        );
        let (confirm, _) = tokens(&db.pool).await?;
        let change: Uuid = sqlx::query_scalar(
            "SELECT id FROM account_email_changes WHERE account_id=$1
               AND cancelled_at IS NULL AND initiated_by_staff=$2
               AND (NOT initiated_by_staff OR owner_approved_at IS NOT NULL)",
        )
        .bind(account)
        .bind(assisted)
        .fetch_one(&db.pool)
        .await?;
        let state = || {
            sqlx::query_as::<_, (String, bool, bool)>(
                "SELECT a.email, c.applied_at IS NOT NULL, c.cancelled_at IS NOT NULL
                 FROM account_email_changes c JOIN accounts a ON a.id=c.account_id WHERE c.id=$1",
            )
            .bind(change)
            .fetch_one(&db.pool)
        };
        let mail_state = || {
            sqlx::query_as::<_, (bool, bool, i32)>(
                "SELECT
                    count(*) FILTER (WHERE recipient='new@example.invalid' AND delivered_at IS NOT NULL)=1,
                    count(*) FILTER (WHERE recipient='old@example.invalid' AND delivered_at IS NOT NULL)=1,
                    max(delivery_attempts)
                 FROM account_email_change_mail WHERE change_id=$1",
            )
            .bind(change)
            .fetch_one(&db.pool)
        };
        let worker = Worker {
            service: Service {
                pool: worker_pool.clone(),
                ..service.clone()
            },
            sender: Arc::new(RejectOld),
        };
        oteryn_db::outbox::Cleanup::clean(&worker).await?;
        assert_eq!(mail_state().await?, (true, false, 1));
        if !confirm_late {
            assert_eq!(service.confirm(&confirm).await?, Outcome::Confirmed);
        }
        sqlx::query(
            "UPDATE account_email_changes SET apply_after=now()-interval '1 second' WHERE id=$1",
        )
        .bind(change)
        .execute(&db.pool)
        .await?;
        if confirm_late {
            assert_eq!(service.confirm(&confirm).await?, Outcome::Confirmed);
        }
        assert_eq!(service.confirm(&confirm).await?, Outcome::Refused);
        oteryn_db::outbox::Cleanup::clean(&worker).await?;
        assert_eq!(state().await?, ("old@example.invalid".into(), false, false));
        assert_eq!(mail_state().await?, (true, false, 1));

        // Restart with a fresh database connection and allow the old-address retry.
        drop(worker);
        worker_pool.close().await;
        let sender = Arc::new(oteryn_notify::CaptureSender::default());
        let mut worker = Worker {
            service: Service {
                pool: database::Database::connect(&db.schema, &db.pool.connect_options()).await?,
                enabled: false,
                ..service.clone()
            },
            sender: sender.clone(),
        };
        sqlx::query(
            "UPDATE account_email_change_mail SET next_attempt_at=now() WHERE change_id=$1",
        )
        .bind(change)
        .execute(&db.pool)
        .await?;
        assert!(oteryn_db::outbox::Cleanup::clean(&worker).await.is_err());
        assert_eq!(mail_state().await?, (true, false, 1));
        worker.service.enabled = true;
        oteryn_db::outbox::Cleanup::clean(&worker).await?;
        assert_eq!(mail_state().await?, (true, true, 1));
        oteryn_db::outbox::Cleanup::clean(&worker).await?;
        assert_eq!(state().await?, ("old@example.invalid".into(), false, false));
        let revert = {
            let sent = sender.emails.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].recipient, "old@example.invalid");
            let (message, url) = sent[0].text.rsplit_once("\n\n").unwrap();
            assert_eq!(message, mail::text(locale, "revert")?);
            url.strip_prefix(&format!("{}/email-change/revert/", service.origin))
                .unwrap()
                .to_owned()
        };
        assert_eq!(service.revert("malformed").await?, Outcome::Refused);
        if cancel {
            assert_eq!(service.revert(&revert).await?, Outcome::Cancelled);
        }
        sqlx::query("UPDATE account_email_change_mail SET delivered_at=now()-interval '168 hours' WHERE change_id=$1 AND recipient='old@example.invalid'")
            .bind(change)
            .execute(&db.pool)
            .await?;
        oteryn_db::outbox::Cleanup::clean(&worker).await?;
        assert_eq!(
            state().await?,
            (
                if cancel {
                    "old@example.invalid"
                } else {
                    "new@example.invalid"
                }
                .into(),
                !cancel,
                cancel
            )
        );
        oteryn_db::outbox::Cleanup::clean(&worker).await?;
        assert_eq!(sender.emails.lock().unwrap().len(), 1);
        if cancel {
            assert_eq!(service.revert(&revert).await?, Outcome::Refused);
        } else {
            assert_eq!(service.revert(&revert).await?, Outcome::Reverted);
            assert_eq!(service.revert(&revert).await?, Outcome::Refused);
        }
        worker.service.pool.close().await;
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn delayed_primary_restored_receipt_and_request_expiry() -> TestResult {
    use futures_util::TryStreamExt;
    use sqlx::postgres::PgPoolCopyExt;

    for expired in [false, true] {
        let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
        assert_eq!(
            service.request(account, input(false, false)).await?,
            Outcome::Requested
        );
        let (confirm, _) = tokens(&db.pool).await?;
        assert_eq!(service.confirm(&confirm).await?, Outcome::Confirmed);
        age_delivered_notice(&service).await?;
        sqlx::query(
            "UPDATE account_email_changes SET apply_after=now()-interval '1 day',
               expires_at=now()+CASE WHEN $1 THEN interval '-1 second' ELSE interval '1 day' END",
        )
        .bind(expired)
        .execute(&db.pool)
        .await?;

        let snapshot: Vec<_> = db.pool.copy_out_raw(
            "COPY (SELECT * FROM account_email_change_mail WHERE recipient='old@example.invalid')
             TO STDOUT (FORMAT binary)",
        )
        .await?
        .try_collect()
        .await?;
        let deleted = sqlx::query(
            "DELETE FROM account_email_change_mail WHERE recipient='old@example.invalid'",
        )
        .execute(&db.pool)
        .await?;
        assert_eq!(deleted.rows_affected(), 1);
        let worker = Worker {
            service: Service {
                pool: database::Database::connect(&db.schema, &db.pool.connect_options()).await?,
                ..service.clone()
            },
            sender: Arc::new(oteryn_notify::CaptureSender::default()),
        };
        let applied = || {
            sqlx::query_scalar::<_, bool>(
                "SELECT applied_at IS NOT NULL FROM account_email_changes",
            )
            .fetch_one(&db.pool)
        };
        worker.tick().await?;
        assert!(
            !applied().await?,
            "a restored request without the old receipt must stay pending"
        );

        let mut restore = db
            .pool
            .copy_in_raw("COPY account_email_change_mail FROM STDIN (FORMAT binary)")
            .await?;
        for chunk in snapshot {
            restore.send(chunk).await?;
        }
        assert_eq!(restore.finish().await?, 1);
        worker.tick().await?;
        assert_eq!(applied().await?, !expired);
        worker.service.pool.close().await;
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn delayed_primary_pending_state_in_owner_export() -> TestResult {
    use crate::export::{ExportConfig, stream_download};

    let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
    let session = "d".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,
            absolute_expires_at,sudo_until)
         VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 day',
            now()+interval '5 minutes')",
    )
    .bind(token_hash(&session))
    .bind(account)
    .bind("c".repeat(64))
    .execute(&db.pool)
    .await?;
    assert_eq!(
        service.request(account, input(false, false)).await?,
        Outcome::Requested
    );
    let (confirm, _) = tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::Confirmed);
    sqlx::query("UPDATE account_email_changes SET apply_after=now()-interval '1 second'")
        .execute(&db.pool)
        .await?;
    Worker {
        service,
        sender: Arc::new(RejectOld),
    }
    .tick()
    .await?;

    let body = stream_download(&db.pool, &ExportConfig { enabled: true }, &session)
        .await
        .map_err(|status| format!("export failed with {status}"))?;
    let bytes = axum::body::to_bytes(body, 1024 * 1024).await?;
    let export: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(export["account"]["email"], "old@example.invalid");
    let change = &export["account_email_changes"][0];
    assert!(change["confirmed_at"].is_string());
    assert_eq!(change["applied_at"], serde_json::Value::Null);
    let mail = export["account_email_change_mail"]
        .as_array()
        .ok_or("missing mail section")?;
    let old_notice = mail
        .iter()
        .find(|row| row["recipient"] == "old@example.invalid")
        .ok_or("missing old-address notice")?;
    assert_eq!(old_notice["delivered_at"], serde_json::Value::Null);
    assert!(old_notice.get("body").is_none());
    db.close().await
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
    age_delivered_notice(&s).await?;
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
            age_delivered_notice(&s).await?;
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
        age_delivered_notice(&s).await?;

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
    age_old_address_notices(&db.pool).await?;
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
    age_delivered_notice(&service).await?;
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

#[tokio::test]
async fn r2_worker_sends_live_revert_without_expired_confirmation() -> TestResult {
    let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
    assert_eq!(
        service.request(account, input(false, false)).await?,
        Outcome::Requested
    );
    let (confirm, revert) = tokens(&db.pool).await?;
    sqlx::query(
        "UPDATE account_email_changes SET expires_at=clock_timestamp()-interval '1 second'",
    )
    .execute(&db.pool)
    .await?;
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    let worker = Worker {
        service,
        sender: sender.clone(),
    };
    worker.tick().await?;
    {
        let emails = sender.emails.lock().map_err(|_| "capture lock poisoned")?;
        assert_eq!(emails.len(), 1);
        assert_eq!(emails[0].recipient, "old@example.invalid");
        assert!(emails[0].text.contains(&revert));
        assert!(!emails[0].text.contains(&confirm));
    }
    assert_eq!(worker.service.confirm(&confirm).await?, Outcome::Refused);
    assert_eq!(worker.service.revert(&revert).await?, Outcome::Cancelled);
    db.close().await
}

#[tokio::test]
async fn r2_legacy_revert_preserves_only_backup_proven_to_predate_primary_lock() -> TestResult {
    for (offset, preserved) in [("-1 second", true), ("1 millisecond", false)] {
        let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
        assert_eq!(
            service.request(account, input(false, false)).await?,
            Outcome::Requested
        );
        let (confirm, revert) = tokens(&db.pool).await?;
        sqlx::query(
            "WITH legacy AS (UPDATE account_email_changes
                SET created_at=clock_timestamp()-interval '2 seconds', apply_after=clock_timestamp()
                RETURNING id,created_at)
             UPDATE account_email_change_mail m SET created_at=legacy.created_at
             FROM legacy WHERE m.change_id=legacy.id",
        )
        .execute(&db.pool)
        .await?;
        // For the second case the backup was verified after the old writer
        // emitted its first mail ID, while the primary change was pending.
        sqlx::query(
            "INSERT INTO account_backup_emails(account_id,email,verified_at)
             SELECT $1,'backup@example.invalid',min(uuid_extract_timestamp(id))+$2::text::interval
             FROM account_email_change_mail",
        )
        .bind(account)
        .bind(offset)
        .execute(&db.pool)
        .await?;
        // A delayed change waits for the old-address notice even once due.
        assert_eq!(service.confirm(&confirm).await?, Outcome::Confirmed);
        age_old_address_notices(&db.pool).await?;
        assert_eq!(service.apply_due().await?, 1);
        assert_eq!(service.revert(&revert).await?, Outcome::Reverted);
        let retained: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM account_backup_emails WHERE account_id=$1)",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(retained, preserved);
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn r2_email_recovery_waits_for_crypto_outside_writer() -> TestResult {
    let (db, mut service, account) = setup().await?.ok_or("PostgreSQL required")?;
    service.security = Arc::new(TransactionalSecurity(crate::mfa::Mfa::new(
        db.pool.clone(),
        [42; 32],
    )));
    let (raw, digest) = crate::recovery_key::Argon2Slot::acquire()
        .await?
        .generate_candidate()
        .await?;
    sqlx::query("INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at) VALUES($1,$2,clock_timestamp())")
        .bind(account).bind(&digest).execute(&db.pool).await?;
    let recovery = |proof: String| RecoveryRequest {
        current_email: "old@example.invalid".into(),
        email: "new@example.invalid".into(),
        email_confirmation: "new@example.invalid".into(),
        proof,
    };
    assert_eq!(
        service
            .recover(recovery("wrong recovery key".into()))
            .await?,
        Outcome::Refused
    );
    let slots = RECOVERY_SLOTS.acquire_many(2).await?;
    let request = recovery(raw.clone());
    let pending = tokio::spawn({
        let service = service.clone();
        async move { service.recover(request).await }
    });
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    drop(slots);
    assert_eq!(pending.await??, Outcome::Requested);
    assert_eq!(service.recover(recovery(raw)).await?, Outcome::Refused);
    db.close().await
}

#[tokio::test]
async fn signed_out_email_recovery_retries_only_expired_unapplied_proposal() -> TestResult {
    let (db, mut service, account) = setup().await?.ok_or("PostgreSQL required")?;
    service.security = Arc::new(TransactionalSecurity(crate::mfa::Mfa::new(
        db.pool.clone(),
        [42; 32],
    )));
    let (raw, digest) = crate::recovery_key::Argon2Slot::acquire()
        .await?
        .generate_candidate()
        .await?;
    sqlx::query("INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at) VALUES($1,$2,clock_timestamp())")
        .bind(account).bind(&digest).execute(&db.pool).await?;
    let recovery = |email: &str, proof: &str| RecoveryRequest {
        current_email: "old@example.invalid".into(),
        email: email.into(),
        email_confirmation: email.into(),
        proof: proof.into(),
    };
    let first_email = "original@example.invalid";
    assert_eq!(
        service.recover(recovery(first_email, &raw)).await?,
        Outcome::Requested
    );
    let (old_confirmation, _) = tokens(&db.pool).await?;
    assert_eq!(
        service.recover(recovery(first_email, &raw)).await?,
        Outcome::Refused
    );
    sqlx::query(
        "UPDATE account_email_changes SET expires_at=clock_timestamp()-interval '1 second'",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(
        service.recover(recovery(first_email, "wrong key")).await?,
        Outcome::Refused
    );
    let deadline: OffsetDateTime =
        sqlx::query_scalar("SELECT retry_until FROM account_email_changes")
            .fetch_one(&db.pool)
            .await?;
    sqlx::query(
        "UPDATE account_email_changes SET retry_until=clock_timestamp()-interval '1 second'",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(
        service.recover(recovery(first_email, &raw)).await?,
        Outcome::Refused
    );
    sqlx::query("UPDATE account_email_changes SET retry_until=$1")
        .bind(deadline)
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE account_email_changes SET retry_generation=retry_generation+1")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        service.recover(recovery(first_email, &raw)).await?,
        Outcome::Refused
    );
    sqlx::query("UPDATE account_email_changes SET retry_generation=retry_generation-1")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        service.recover(recovery(first_email, &raw)).await?,
        Outcome::Requested
    );
    let renewed_deadline: OffsetDateTime = sqlx::query_scalar(
        "SELECT retry_until FROM account_email_changes WHERE cancelled_at IS NULL",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(renewed_deadline, deadline);
    assert_eq!(service.confirm(&old_confirmation).await?, Outcome::Refused);
    let (confirmation, _) = latest_tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirmation).await?, Outcome::Changed);
    assert_eq!(service.confirm(&confirmation).await?, Outcome::Refused);
    let uses: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM account_recovery_key_events WHERE account_id=$1 AND kind='used'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(uses, 1);
    db.close().await
}

#[tokio::test]
async fn blocked_email_application_leaves_time_for_unrelated_mail() -> TestResult {
    let (db, service, first) = setup().await?.ok_or("PostgreSQL required")?;
    assert_eq!(
        service.request(first, input(false, false)).await?,
        Outcome::Requested
    );
    let (confirm, _) = tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::Confirmed);
    sqlx::query(
        "UPDATE account_email_changes SET apply_after=clock_timestamp()-interval '1 second'",
    )
    .execute(&db.pool)
    .await?;
    let second: Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) SELECT 'second@example.invalid',password_hash,'active','en',now() FROM accounts WHERE id=$1 RETURNING id")
        .bind(first).fetch_one(&db.pool).await?;
    let mut request = input(false, true);
    request.email = "second-backup@example.invalid".into();
    request.email_confirmation = request.email.clone();
    assert_eq!(service.request(second, request).await?, Outcome::Requested);
    let mut lock = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(first)
        .execute(&mut *lock)
        .await?;
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    let worker = Worker {
        service,
        sender: sender.clone(),
    };
    tokio::time::timeout(std::time::Duration::from_secs(12), worker.tick()).await??;
    let unapplied: bool = sqlx::query_scalar(
        "SELECT applied_at IS NULL FROM account_email_changes WHERE account_id=$1",
    )
    .bind(first)
    .fetch_one(&db.pool)
    .await?;
    assert!(unapplied, "the worker must not apply the locked change");
    {
        let mail = sender.emails.lock().map_err(|_| "capture lock poisoned")?;
        assert!(
            mail.iter()
                .any(|mail| mail.recipient == "second-backup@example.invalid")
        );
    }
    lock.rollback().await?;
    age_old_address_notices(&db.pool).await?;
    assert_eq!(worker.service.apply_due().await?, 1);
    db.close().await
}

#[tokio::test]
async fn backup_confirmation_and_removal_leave_outgoing_hold_unchanged() -> TestResult {
    let (db, service, id) = setup().await?.ok_or("PostgreSQL required")?;
    assert_eq!(
        service.request(id, input(false, true)).await?,
        Outcome::Requested
    );
    let (confirmation, revert) = tokens(&db.pool).await?;
    assert_eq!(
        service.confirm(&confirmation).await?,
        Outcome::BackupConfirmed
    );
    let hold = || {
        sqlx::query_scalar::<_, Option<OffsetDateTime>>("SELECT wallet_recovery_hold_deadline($1)")
            .bind(id)
            .fetch_one(&db.pool)
    };
    assert_eq!(hold().await?, None);
    assert_eq!(service.revert(&revert).await?, Outcome::BackupRemoved);
    assert_eq!(service.revert(&revert).await?, Outcome::Refused);
    assert_eq!(hold().await?, None);
    sqlx::query("DELETE FROM account_email_change_mail")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        service.request(id, input(true, false)).await?,
        Outcome::Requested
    );
    let (confirmation, _) = tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirmation).await?, Outcome::Changed);
    assert!(hold().await?.is_some());
    db.close().await
}

#[tokio::test]
async fn email_change_backlog_only_sends_links_with_live_deadlines() -> TestResult {
    #[derive(Debug, Default)]
    struct Deliveries(std::sync::Mutex<Vec<(String, String)>>);

    impl oteryn_notify::EmailSender for Deliveries {
        fn send<'a>(
            &'a self,
            email: &'a oteryn_notify::Email,
        ) -> oteryn_notify::NotifyFuture<'a, ()> {
            Box::pin(async move {
                self.0
                    .lock()
                    .map_err(|_| "delivery capture unavailable")?
                    .push((email.recipient.clone(), email.text.clone()));
                Ok(())
            })
        }
    }

    let (db, service, account) = setup().await?.ok_or("PostgreSQL is required")?;
    assert_eq!(
        service.request(account, input(false, false)).await?,
        Outcome::Requested
    );
    let (confirm, revert) = tokens(&db.pool).await?;
    sqlx::query(
        "UPDATE account_email_changes SET expires_at=now()-interval '1 day',
                apply_after=now()-interval '2 days'",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::Refused);
    let sender = Arc::new(Deliveries::default());
    let worker = Worker {
        service,
        sender: sender.clone(),
    };
    worker.tick().await?;
    let sent = sender
        .0
        .lock()
        .map_err(|_| "delivery capture unavailable")?
        .clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "old@example.invalid");
    assert!(
        sent[0]
            .1
            .ends_with(&format!("/email-change/revert/{revert}"))
    );
    assert_eq!(worker.service.revert(&revert).await?, Outcome::Cancelled);
    let confirmation: (bool, bool) = sqlx::query_as(
        "SELECT body='', delivered_at IS NULL FROM account_email_change_mail
         WHERE recipient='new@example.invalid'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(confirmation, (true, true));
    db.close().await
}

#[tokio::test]
async fn rollback_worker_delivers_localized_pending_staff_email_notices() -> TestResult {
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

    let Some(db) = database::Database::open_ready().await? else {
        return Ok(());
    };
    // Database::open already applies the panels migration. A rolled-back worker
    // runs against that same schema and must still deliver the pending notices.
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
            ("expired notice", false, true, true, 0),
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

async fn latest_tokens(pool: &PgPool) -> Result<(String, String), sqlx::Error> {
    sqlx::query_as(
        "SELECT split_part(confirm.body,'/',-1),split_part(revert.body,'/',-1)
         FROM account_email_changes c
         JOIN account_email_change_mail confirm ON confirm.change_id=c.id AND confirm.body LIKE '%/confirm/%'
         JOIN account_email_change_mail revert ON revert.change_id=c.id AND revert.body LIKE '%/revert/%'
         ORDER BY c.created_at DESC,c.id DESC LIMIT 1",
    )
    .fetch_one(pool)
    .await
}

#[tokio::test]
async fn backup_rollback_restores_only_an_available_predecessor() -> TestResult {
    for (primary, claimed) in [(false, false), (false, true), (true, false)] {
        let (db, service, id) = setup().await?.ok_or("PostgreSQL required")?;
        let prior = "prior-backup@example.invalid";
        sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,now()-interval '1 hour')")
            .bind(id).bind(prior).execute(&db.pool).await?;
        let primary_revert = if primary {
            assert_eq!(
                service.request(id, input(false, false)).await?,
                Outcome::Requested
            );
            let (confirm, revert) = latest_tokens(&db.pool).await?;
            assert_eq!(service.confirm(&confirm).await?, Outcome::Confirmed);
            Some(revert)
        } else {
            None
        };
        let backup = Request {
            email: "replacement@example.invalid".into(),
            email_confirmation: "replacement@example.invalid".into(),
            ..input(false, true)
        };
        assert_eq!(service.request(id, backup).await?, Outcome::Requested);
        let (confirm, revert) = latest_tokens(&db.pool).await?;
        assert_eq!(service.confirm(&confirm).await?, Outcome::BackupConfirmed);
        if !primary && !claimed {
            let mut held = db.pool.begin().await?;
            crate::accounts::claim_lock(&mut held, prior).await?;
            assert_eq!(service.revert(&revert).await?, Outcome::Refused);
            let current: String =
                sqlx::query_scalar("SELECT email FROM account_backup_emails WHERE account_id=$1")
                    .bind(id)
                    .fetch_one(&db.pool)
                    .await?;
            assert_eq!(current, "replacement@example.invalid");
            held.rollback().await?;
        }
        if claimed {
            let mut tx = db.pool.begin().await?;
            assert!(
                crate::accounts::Accounts::create(&mut tx, prior, "unused", "en")
                    .await?
                    .is_some()
            );
            tx.commit().await?;
        }
        if let Some(revert) = primary_revert {
            sqlx::query("UPDATE account_email_changes SET apply_after=clock_timestamp() WHERE kind='primary'")
                .execute(&db.pool).await?;
            age_old_address_notices(&db.pool).await?;
            assert_eq!(service.apply_due().await?, 1);
            assert_eq!(service.revert(&revert).await?, Outcome::Reverted);
        } else {
            assert_eq!(
                service.revert(&revert).await?,
                if claimed {
                    Outcome::BackupRemoved
                } else {
                    Outcome::BackupRestored
                }
            );
            assert_eq!(service.revert(&revert).await?, Outcome::Refused);
        }
        let backup: Option<String> =
            sqlx::query_scalar("SELECT email FROM account_backup_emails WHERE account_id=$1")
                .bind(id)
                .fetch_optional(&db.pool)
                .await?;
        assert_eq!(backup.as_deref(), (!claimed).then_some(prior));
        db.close().await?;
    }
    Ok(())
}

#[derive(Debug)]
struct RejectDelivery;
impl oteryn_notify::EmailSender for RejectDelivery {
    fn send<'a>(&'a self, _: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async { Err("test delivery refused".into()) })
    }
}

const RECOVERY_RETRY_TARGET: &str = "unreachable@example.invalid";

fn recovery_request(address: &str, proof: &str) -> RecoveryRequest {
    RecoveryRequest {
        current_email: "old@example.invalid".into(),
        email: address.into(),
        email_confirmation: address.into(),
        proof: proof.into(),
    }
}

async fn start_recovery_attempt()
-> Result<(database::Database, Service, Uuid, String), Box<dyn std::error::Error>> {
    let (db, mut service, account) = setup().await?.ok_or("PostgreSQL required")?;
    service.security = Arc::new(TransactionalSecurity(crate::mfa::Mfa::new(
        db.pool.clone(),
        [9; 32],
    )));
    let (key, digest) = crate::recovery_key::Argon2Slot::acquire()
        .await?
        .generate_candidate()
        .await?;
    sqlx::query(
        "INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at) VALUES($1,$2,now())",
    )
    .bind(account)
    .bind(digest)
    .execute(&db.pool)
    .await?;
    assert_eq!(
        service
            .recover(recovery_request(RECOVERY_RETRY_TARGET, &key))
            .await?,
        Outcome::Requested
    );
    Ok((db, service, account, key))
}

#[tokio::test]
async fn failed_recovery_delivery_can_retry_with_the_same_key_once_per_live_attempt() -> TestResult
{
    let (db, service, account, key) = start_recovery_attempt().await?;
    let (expired, _) = latest_tokens(&db.pool).await?;
    let (deadline, has_thirty_day_cap): (OffsetDateTime, bool) = sqlx::query_as(
        "SELECT recovery_retry_until,recovery_retry_until=created_at+interval '30 days'
         FROM account_email_changes",
    )
    .fetch_one(&db.pool)
    .await?;
    assert!(has_thirty_day_cap);
    let worker = Worker {
        service: service.clone(),
        sender: Arc::new(RejectDelivery),
    };
    worker.tick().await?;
    let failures: i32 = sqlx::query_scalar(
        "SELECT delivery_attempts FROM account_email_change_mail WHERE recipient=$1",
    )
    .bind(RECOVERY_RETRY_TARGET)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(failures, 1);
    assert_eq!(
        service
            .recover(recovery_request(RECOVERY_RETRY_TARGET, &key))
            .await?,
        Outcome::Refused
    );
    sqlx::query("UPDATE account_email_changes SET expires_at=clock_timestamp()")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        service
            .recover(recovery_request(RECOVERY_RETRY_TARGET, "bad key"))
            .await?,
        Outcome::Refused
    );
    assert_eq!(
        service
            .recover(recovery_request(" UNREACHABLE@example.invalid ", &key))
            .await?,
        Outcome::Requested
    );
    let (mailbox, retry_deadline): (String, OffsetDateTime) = sqlx::query_as(
        "SELECT new_email,recovery_retry_until FROM account_email_changes WHERE cancelled_at IS NULL",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(mailbox, RECOVERY_RETRY_TARGET);
    assert_eq!(retry_deadline, deadline);
    assert_eq!(service.confirm(&expired).await?, Outcome::Refused);
    let (active, _) = latest_tokens(&db.pool).await?;
    assert_eq!(service.confirm(&active).await?, Outcome::Changed);
    assert_eq!(service.confirm(&active).await?, Outcome::Refused);
    assert_eq!(
        service
            .recover(recovery_request(RECOVERY_RETRY_TARGET, &key))
            .await?,
        Outcome::Refused
    );
    let uses: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM account_recovery_key_events WHERE account_id=$1 AND kind='used'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(uses, 1);
    db.close().await
}

async fn assert_no_recovery_retry_side_effects(pool: &PgPool, account: Uuid) -> TestResult {
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM account_email_changes WHERE account_id=$1),
                (SELECT count(*) FROM account_email_change_mail m
                    JOIN account_email_changes c ON c.id=m.change_id WHERE c.account_id=$1),
                (SELECT count(*) FROM account_recovery_key_events WHERE account_id=$1 AND kind='used')",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        counts,
        (1, 2, 1),
        "only the original attempt, mail and key use"
    );
    Ok(())
}

#[tokio::test]
async fn recovery_retry_with_used_key_refuses_a_different_mailbox() -> TestResult {
    let (db, service, account, key) = start_recovery_attempt().await?;
    sqlx::query("UPDATE account_email_changes SET expires_at=clock_timestamp()")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        service
            .recover(recovery_request("reachable@example.invalid", &key))
            .await?,
        Outcome::Refused
    );
    assert_no_recovery_retry_side_effects(&db.pool, account).await?;
    db.close().await
}

#[tokio::test]
async fn recovery_retry_after_retry_window_is_refused() -> TestResult {
    let (db, service, account, key) = start_recovery_attempt().await?;
    sqlx::query("UPDATE account_email_changes SET expires_at=clock_timestamp(), recovery_retry_until=clock_timestamp()")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        service
            .recover(recovery_request(RECOVERY_RETRY_TARGET, &key))
            .await?,
        Outcome::Refused
    );
    assert_no_recovery_retry_side_effects(&db.pool, account).await?;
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
async fn contested_email_application_preserves_later_application_and_mail_delivery() -> TestResult {
    let (db, service, first) = setup().await?.ok_or("PostgreSQL required")?;
    let second: Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
        SELECT 'second@example.invalid',password_hash,status,locale,email_verified_at FROM accounts WHERE id=$1 RETURNING id")
        .bind(first).fetch_one(&db.pool).await?;
    assert_eq!(
        service.request(first, input(false, false)).await?,
        Outcome::Requested
    );
    let (confirmation, _) = latest_tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirmation).await?, Outcome::Confirmed);
    assert_eq!(
        service
            .request(
                second,
                Request {
                    email: "second-new@example.invalid".into(),
                    email_confirmation: "second-new@example.invalid".into(),
                    ..input(false, false)
                }
            )
            .await?,
        Outcome::Requested
    );
    let (confirmation, _) = latest_tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirmation).await?, Outcome::Confirmed);
    sqlx::query("UPDATE account_email_changes SET apply_after=created_at")
        .execute(&db.pool)
        .await?;
    age_old_address_notices(&db.pool).await?;
    let mut lock = db.pool.begin().await?;
    crate::accounts::claim_lock(&mut lock, "new@example.invalid").await?;
    let worker = Worker {
        service: service.clone(),
        sender: Arc::new(RejectOld),
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), worker.tick()).await??;
    let applied: Vec<Uuid> = sqlx::query_scalar(
        "SELECT account_id FROM account_email_changes WHERE applied_at IS NOT NULL",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(applied, [second]);
    let delivered: bool = sqlx::query_scalar("SELECT delivered_at IS NOT NULL FROM account_email_change_mail WHERE recipient='second-new@example.invalid'")
        .fetch_one(&db.pool).await?;
    assert!(delivered);
    lock.rollback().await?;
    let restarted = Worker {
        service,
        sender: Arc::new(RejectOld),
    };
    restarted.tick().await?;
    let applied: Vec<Uuid> = sqlx::query_scalar(
        "SELECT account_id FROM account_email_changes WHERE applied_at IS NOT NULL ORDER BY account_id",
    )
    .fetch_all(&db.pool)
    .await?;
    let mut expected = [first, second];
    expected.sort();
    assert_eq!(applied, expected);
    assert_eq!(restarted.service.apply_due().await?, 0);
    db.close().await
}

#[tokio::test]
async fn postgres_email_request_rechecks_session_after_pending_change_wait() -> TestResult {
    let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let mut initial = input(false, false);
    initial.email = "pending@example.invalid".into();
    initial.email_confirmation = initial.email.clone();
    assert_eq!(service.request(account, initial).await?, Outcome::Requested);

    for revoke in [true, false] {
        let raw = Uuid::now_v7().simple().to_string().repeat(2);
        let csrf = Uuid::now_v7().simple().to_string().repeat(2);
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
            SELECT sha256($1::bytea),id,$3,'test',now()+interval '1 hour',now()+interval '2 hours',native_security_generation
            FROM accounts WHERE id=$2")
            .bind(raw.as_bytes()).bind(account).bind(&csrf).execute(pool).await?;
        let mut blocker = pool.begin().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid() FROM account_email_changes WHERE account_id=$1 AND cancelled_at IS NULL FOR UPDATE")
            .bind(account).fetch_one(&mut *blocker).await?;
        let service = service.clone();
        let actor = crate::mutation_actor::MutationActor::browser(account, csrf);
        let request =
            tokio::spawn(async move { service.request(actor, input(false, false)).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                )
                .bind(pid)
                .fetch_one(pool)
                .await?;
                if waiting {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        }).await??;
        if revoke {
            sqlx::query("DELETE FROM web_sessions WHERE id_hash=sha256($1::bytea)")
                .bind(raw.as_bytes())
                .execute(pool)
                .await?;
        }
        blocker.rollback().await?;
        let outcome = request.await??;
        assert_eq!(
            outcome,
            if revoke {
                Outcome::Refused
            } else {
                Outcome::Requested
            }
        );
        let state: (String, i64, i64) = sqlx::query_as(
            "SELECT new_email, (SELECT count(*) FROM account_email_changes),
                    (SELECT count(*) FROM account_email_change_mail)
             FROM account_email_changes WHERE account_id=$1 AND cancelled_at IS NULL",
        )
        .bind(account)
        .fetch_one(pool)
        .await?;
        let expected = if revoke {
            ("pending@example.invalid".to_owned(), 1, 2)
        } else {
            ("new@example.invalid".to_owned(), 2, 4)
        };
        assert_eq!(state, expected);
    }
    db.close().await
}

#[tokio::test]
async fn postgres_recovery_renews_failed_delivery_with_original_revert_and_retry_limit()
-> TestResult {
    let (db, service, account, key) = start_recovery_attempt().await?;
    let (first_confirmation, revert) = latest_tokens(&db.pool).await?;
    let deadline: OffsetDateTime =
        sqlx::query_scalar("SELECT revert_until FROM account_email_changes")
            .fetch_one(&db.pool)
            .await?;
    for _ in 0..3 {
        sqlx::query(
            "UPDATE account_email_change_mail SET delivery_attempts=3
             WHERE recipient=$1 AND delivered_at IS NULL AND body<>''",
        )
        .bind(RECOVERY_RETRY_TARGET)
        .execute(&db.pool)
        .await?;
        assert_eq!(
            service
                .recover(recovery_request(RECOVERY_RETRY_TARGET, "bad key"))
                .await?,
            Outcome::Refused
        );
        assert_eq!(
            service
                .recover(recovery_request(RECOVERY_RETRY_TARGET, &key))
                .await?,
            Outcome::Requested
        );
        assert_eq!(
            service
                .recover(recovery_request(RECOVERY_RETRY_TARGET, &key))
                .await?,
            Outcome::Refused
        );
    }
    sqlx::query(
        "UPDATE account_email_changes SET expires_at=clock_timestamp() WHERE account_id=$1",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    assert_eq!(
        service
            .recover(recovery_request(RECOVERY_RETRY_TARGET, &key))
            .await?,
        Outcome::Refused
    );
    let saved_deadline: OffsetDateTime = sqlx::query_scalar(
        "SELECT revert_until FROM account_email_changes WHERE cancelled_at IS NULL",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(saved_deadline, deadline);
    assert_eq!(
        service.confirm(&first_confirmation).await?,
        Outcome::Refused
    );
    assert_eq!(service.revert(&revert).await?, Outcome::Cancelled);
    db.close().await
}

#[tokio::test]
async fn postgres_recovery_retry_cancels_other_pending_changes() -> TestResult {
    let (db, service, account, key) = start_recovery_attempt().await?;
    let retry_id: Uuid = sqlx::query_scalar("SELECT id FROM account_email_changes")
        .fetch_one(&db.pool)
        .await?;
    let ordinary = Service {
        security: Arc::new(Authority),
        ..service.clone()
    };
    assert_eq!(
        ordinary.request(account, input(false, true)).await?,
        Outcome::Requested
    );
    let other_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM account_email_changes WHERE account_id=$1 AND kind='backup' AND cancelled_at IS NULL",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    sqlx::query("UPDATE account_email_changes SET expires_at=clock_timestamp() WHERE id=$1")
        .bind(retry_id)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        service
            .recover(recovery_request(RECOVERY_RETRY_TARGET, &key))
            .await?,
        Outcome::Requested
    );
    let changes: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT id,cancelled_at IS NOT NULL FROM account_email_changes WHERE account_id=$1
         ORDER BY kind DESC",
    )
    .bind(account)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(changes, [(retry_id, false), (other_id, true)]);
    db.close().await
}

#[tokio::test]
async fn postgres_primary_revert_restores_backup_across_delayed_swap_and_replacements() -> TestResult
{
    let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
    let original: OffsetDateTime = sqlx::query_scalar(
        "INSERT INTO account_backup_emails(account_id,email,verified_at)
         VALUES($1,'first@example.invalid',clock_timestamp()) RETURNING verified_at",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_password_resets(account_id,token_hash,expires_at,recovery_email,backup_verified_at)
         VALUES($1,sha256(uuidv7()::text::bytea),now()+interval '1 hour','first@example.invalid',$2)",
    )
    .bind(account)
    .bind(original)
    .execute(&db.pool)
    .await?;
    assert_eq!(
        service.request(account, input(false, false)).await?,
        Outcome::Requested
    );
    let (primary, revert) = latest_tokens(&db.pool).await?;
    assert_eq!(service.confirm(&primary).await?, Outcome::Confirmed);
    assert_eq!(
        service.request(account, input(false, true)).await?,
        Outcome::Requested
    );
    let (confirm, _) = latest_tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::BackupConfirmed);
    sqlx::query(
        "UPDATE account_email_changes SET apply_after=clock_timestamp() WHERE kind='primary'",
    )
    .execute(&db.pool)
    .await?;
    age_old_address_notices(&db.pool).await?;
    assert_eq!(service.apply_due().await?, 1);
    sqlx::query("UPDATE accounts SET email_change_blocked_until=clock_timestamp() WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    let backup = Request {
        email: "last@example.invalid".into(),
        email_confirmation: "last@example.invalid".into(),
        ..input(false, true)
    };
    assert_eq!(service.request(account, backup).await?, Outcome::Requested);
    let (confirm, later_revert) = latest_tokens(&db.pool).await?;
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
    let reset_retired: bool = sqlx::query_scalar(
        "SELECT used_at IS NOT NULL FROM account_password_resets WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert!(reset_retired);
    assert_eq!(service.revert(&later_revert).await?, Outcome::Refused);
    assert_eq!(service.revert(&revert).await?, Outcome::Refused);
    db.close().await
}

#[tokio::test]
async fn postgres_signed_in_backup_recovery_resumes_only_its_original_kind() -> TestResult {
    let (db, mut service, account) = setup().await?.ok_or("PostgreSQL required")?;
    service.security = Arc::new(TransactionalSecurity(crate::mfa::Mfa::new(
        db.pool.clone(),
        [9; 32],
    )));
    let (key, digest) = crate::recovery_key::Argon2Slot::acquire()
        .await?
        .generate_candidate()
        .await?;
    sqlx::query(
        "INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at) VALUES($1,$2,now())",
    )
    .bind(account)
    .bind(digest)
    .execute(&db.pool)
    .await?;
    let request = |backup| Request {
        proof: key.clone(),
        ..input(true, backup)
    };
    assert_eq!(
        service.request(account, request(true)).await?,
        Outcome::Requested
    );
    let (old_confirmation, _) = latest_tokens(&db.pool).await?;
    sqlx::query(
        "UPDATE account_email_changes SET expires_at=clock_timestamp() WHERE account_id=$1",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    assert_eq!(
        service.request(account, request(false)).await?,
        Outcome::Refused
    );
    assert_eq!(
        service.request(account, request(true)).await?,
        Outcome::Requested
    );
    assert_eq!(service.confirm(&old_confirmation).await?, Outcome::Refused);
    let (fresh_confirmation, _) = latest_tokens(&db.pool).await?;
    assert_eq!(
        service.confirm(&fresh_confirmation).await?,
        Outcome::BackupConfirmed
    );
    assert_eq!(
        service.confirm(&fresh_confirmation).await?,
        Outcome::Refused
    );
    db.close().await
}

#[tokio::test]
async fn superseded_confirmation_is_refused_after_waiting_for_address_claim() -> TestResult {
    let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
    assert_eq!(
        service.request(account, input(false, true)).await?,
        Outcome::Requested
    );
    let (stale, _) = latest_tokens(&db.pool).await?;
    let fresh = random_token()?;
    let mut held = db.pool.begin().await?;
    crate::accounts::claim_lock(&mut held, "new@example.invalid").await?;
    let holder = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *held)
        .await?;
    let waiting_service = service.clone();
    let waiting = tokio::spawn(async move { waiting_service.confirm(&stale).await });
    wait_for_claim(&db.pool, holder).await?;

    // Replay the hash replacement made by an in-place recovery retry.
    sqlx::query("UPDATE account_email_changes SET confirmation_hash=$2 WHERE account_id=$1")
        .bind(account)
        .bind(token_hash(&fresh))
        .execute(&mut *held)
        .await?;
    held.commit().await?;
    assert_eq!(waiting.await??, Outcome::Refused);
    assert_eq!(service.confirm(&fresh).await?, Outcome::BackupConfirmed);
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
    let (key, digest) = crate::recovery_key::Argon2Slot::acquire()
        .await?
        .generate_candidate()
        .await?;
    sqlx::query(
        "INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at) VALUES($1,$2,now())",
    )
    .bind(account)
    .bind(digest)
    .execute(&db.pool)
    .await?;
    let version: String = sqlx::query_scalar(
        "INSERT INTO account_backup_emails(account_id,email,verified_at)
         VALUES($1,'backup@example.invalid',now()) RETURNING extract(epoch FROM verified_at)::text",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    let csrf = "a".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
         SELECT sha256('owner session'::bytea),id,$2,'fixture',now()+interval '1 hour',now()+interval '2 hours',native_security_generation FROM accounts WHERE id=$1",
    ).bind(account).bind(&csrf).execute(&db.pool).await?;
    let manage = |binding: String| {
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
    assert_eq!(manage("b".repeat(64)).await?, Outcome::Refused);
    assert!(confirmed_backup(&db.pool, account).await?);
    assert_eq!(manage(csrf.clone()).await?, Outcome::BackupRemoved);
    assert_eq!(manage(csrf).await?, Outcome::Refused);
    let (sessions, uses): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM web_sessions WHERE account_id=$1),
                (SELECT count(*) FROM account_recovery_key_events WHERE account_id=$1 AND kind='used')",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!((sessions, uses), (0, 1));
    assert!(!confirmed_backup(&db.pool, account).await?);
    db.close().await
}

#[tokio::test]
async fn legacy_email_recovery_retries_original_target_and_preserves_fences() -> TestResult {
    let mut db = database::Database::before_email_retry().await?;
    let (raw, digest) = crate::recovery_key::Argon2Slot::acquire()
        .await?
        .generate_candidate()
        .await?;
    let old = "old@example.invalid";
    let target = "original@example.invalid";
    let (account, proposal) =
        database::legacy_recovery(&db.pool, old, target, "en", &digest).await?;
    let (unrelated, old_unrelated_proposal) = database::legacy_recovery(
        &db.pool,
        "another@example.invalid",
        "another-target@example.invalid",
        "en",
        &digest,
    )
    .await?;
    let (_, stale_proposal) = database::legacy_recovery(
        &db.pool,
        "fenced@example.invalid",
        "fenced-target@example.invalid",
        "en",
        &digest,
    )
    .await?;
    // A consumed key and a matching generation alone cannot prove this proposal.
    sqlx::query("UPDATE account_email_change_mail SET created_at=created_at+interval '1 second' WHERE change_id=$1")
        .bind(old_unrelated_proposal).execute(&db.pool).await?;
    sqlx::query(
        "UPDATE accounts SET native_security_generation=native_security_generation+1
                 WHERE id=(SELECT account_id FROM account_email_changes WHERE id=$1)",
    )
    .bind(stale_proposal)
    .execute(&db.pool)
    .await?;
    oteryn_db::migrate(&db.pool).await?;
    db.restart_pool().await?;
    // Both roles advertise the mail origin, as a ready deployment does.
    let presence = db.advertise_email_change().await?;

    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        security: Arc::new(TransactionalSecurity(crate::mfa::Mfa::new(
            db.pool.clone(),
            [42; 32],
        ))),
        origin: "https://portal.example.invalid".into(),
    };
    let recovery = |current: &str, email: &str, key: &str| RecoveryRequest {
        current_email: current.into(),
        email: email.into(),
        email_confirmation: email.into(),
        proof: key.into(),
    };
    let deadline: OffsetDateTime =
        sqlx::query_scalar("SELECT revert_until FROM account_email_changes WHERE id=$1")
            .bind(proposal)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(
        service.recover(recovery(old, target, &raw)).await?,
        Outcome::Refused
    );
    sqlx::query(
        "UPDATE account_email_changes SET expires_at=clock_timestamp()-interval '1 second'",
    )
    .execute(&db.pool)
    .await?;
    for (current, address, key) in [
        (old, target, "wrong key"),
        (old, "different@example.invalid", raw.as_str()),
        (
            "another@example.invalid",
            "another-target@example.invalid",
            raw.as_str(),
        ),
        (
            "fenced@example.invalid",
            "fenced-target@example.invalid",
            raw.as_str(),
        ),
    ] {
        assert_eq!(
            service.recover(recovery(current, address, key)).await?,
            Outcome::Refused
        );
    }
    let mut disabled = service.clone();
    disabled.enabled = false;
    assert_eq!(
        disabled.recover(recovery(old, target, &raw)).await?,
        Outcome::Refused
    );

    // Address ownership can change after the lease expires. A refusal must
    // leave the original retry available if the address becomes available again.
    sqlx::query("UPDATE accounts SET email=$2 WHERE id=$1")
        .bind(unrelated)
        .bind(target)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        service.recover(recovery(old, target, &raw)).await?,
        Outcome::Refused
    );
    sqlx::query("UPDATE accounts SET email='another@example.invalid' WHERE id=$1")
        .bind(unrelated)
        .execute(&db.pool)
        .await?;

    let (first, second) = tokio::join!(
        service.recover(recovery(old, target, &raw)),
        service.recover(recovery(old, target, &raw)),
    );
    assert!(matches!(
        (first?, second?),
        (Outcome::Requested, Outcome::Refused) | (Outcome::Refused, Outcome::Requested)
    ));
    let (renewed, until): (Uuid, OffsetDateTime) = sqlx::query_as(
        "SELECT id,retry_until FROM account_email_changes WHERE account_id=$1 AND cancelled_at IS NULL",
    ).bind(account).fetch_one(&db.pool).await?;
    assert_ne!(renewed, proposal);
    assert_eq!(until, deadline);
    let accepted_by_old_binary: bool = sqlx::query_scalar(
        "SELECT c.retry_key_fingerprint=sha256(convert_to(k.key_hash,'UTF8'))
         FROM account_email_changes c JOIN account_recovery_keys k USING (account_id) WHERE c.id=$1",
    )
    .bind(renewed)
    .fetch_one(&db.pool)
    .await?;
    assert!(!accepted_by_old_binary);

    sqlx::query("UPDATE account_email_changes SET expires_at=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(renewed).execute(&db.pool).await?;
    assert_eq!(
        service
            .recover(recovery(old, "different@example.invalid", &raw))
            .await?,
        Outcome::Refused
    );
    assert_eq!(
        service.recover(recovery(old, target, &raw)).await?,
        Outcome::Requested
    );
    let (mail_id, confirmation): (Uuid, String) = sqlx::query_as(
        "SELECT m.id,m.body FROM account_email_change_mail m JOIN account_email_changes c ON c.id=m.change_id
         WHERE c.account_id=$1 AND c.cancelled_at IS NULL AND m.recipient=$2",
    ).bind(account).bind(target).fetch_one(&db.pool).await?;
    let worker = Worker {
        service: service.clone(),
        sender: Arc::new(RejectOld),
    };
    worker.tick().await?;
    let delivered: bool = sqlx::query_scalar(
        "SELECT delivered_at IS NOT NULL FROM account_email_change_mail WHERE id=$1",
    )
    .bind(mail_id)
    .fetch_one(&db.pool)
    .await?;
    assert!(delivered);
    let token = confirmation
        .rsplit('/')
        .next()
        .ok_or("missing confirmation")?;
    assert_eq!(service.confirm(token).await?, Outcome::Changed);
    assert_eq!(service.confirm(token).await?, Outcome::Refused);
    let state: (String, i64) = sqlx::query_as(
        "SELECT email,(SELECT count(*) FROM account_recovery_key_events WHERE account_id=$1 AND kind='used')
         FROM accounts WHERE id=$1",
    ).bind(account).fetch_one(&db.pool).await?;
    assert_eq!(state, (target.into(), 1));

    let revert: String = sqlx::query_scalar(
        "SELECT m.body FROM account_email_change_mail m JOIN account_email_changes c ON c.id=m.change_id
         WHERE c.account_id=$1 AND c.applied_at IS NOT NULL AND m.recipient=$2",
    )
    .bind(account)
    .bind(old)
    .fetch_one(&db.pool)
    .await?;
    let token = revert.rsplit('/').next().ok_or("missing revert token")?;
    assert_eq!(service.revert(token).await?, Outcome::Reverted);
    assert_eq!(service.revert(token).await?, Outcome::Refused);
    let restored: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(restored, old);
    assert_eq!(
        service.recover(recovery(old, target, &raw)).await?,
        Outcome::Refused
    );
    drop(presence);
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
    let (old_token, _) = latest_tokens(&db.pool).await?;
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
    let replacement = "replacement@example.invalid";
    let request = Request {
        email: replacement.into(),
        email_confirmation: replacement.into(),
        ..input(false, true)
    };
    assert_eq!(service.request(account, request).await?, Outcome::Requested);
    let (confirm, revert) = latest_tokens(&db.pool).await?;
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
async fn postgres_migration_recovers_proven_legacy_backup_predecessors_only() -> TestResult {
    let db = database::Database::before_email_retry().await?;
    let mut fixtures = Vec::new();
    for ambiguous in [false, true] {
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,'!fixture','active','en',now()) RETURNING id",
        )
        .bind(format!("owner-{ambiguous}@example.invalid"))
        .fetch_one(&db.pool)
        .await?;
        let original = format!("original-{ambiguous}@example.invalid");
        let replacement = format!("replacement-{ambiguous}@example.invalid");
        let token = format!("{:064x}", Uuid::now_v7().as_u128());
        let (earlier, later): (OffsetDateTime, OffsetDateTime) = sqlx::query_as(
            "WITH old_backup AS (
                INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,revert_hash,
                    immediate,confirmed_at,applied_at,apply_after,expires_at,revert_until)
                SELECT id,'backup',email,$3,sha256(id::text::bytea),
                    sha256((id::text||'-original')::bytea),true,now()-interval '3 days',
                    now()-interval '3 days',now()-interval '3 days',now()+interval '1 day',now()+interval '20 days'
                FROM accounts WHERE id=$1 RETURNING applied_at
             ), replacement AS (
                INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,revert_hash,
                    immediate,confirmed_at,applied_at,apply_after,expires_at,revert_until)
                SELECT id,'backup',email,$4,sha256((id::text||'-later')::bytea),
                    $2,true,now()-interval '1 day',now()-interval '1 day',now()-interval '1 day',
                    now()+interval '1 day',now()+interval '29 days'
                FROM accounts WHERE id=$1 RETURNING applied_at
             ) SELECT old_backup.applied_at,replacement.applied_at FROM old_backup,replacement",
        )
        .bind(account)
        .bind(token_hash(&token))
        .bind(&original)
        .bind(&replacement)
        .fetch_one(&db.pool)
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
        .bind(replacement)
        .bind(later)
        .execute(&db.pool)
        .await?;
        fixtures.push((account, token, original, earlier, ambiguous));
    }
    oteryn_db::migrate(&db.pool).await?;
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(Authority),
    };
    for (account, token, original, earlier, ambiguous) in fixtures {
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
            assert_eq!(backup, Some((original, earlier)));
        }
    }
    db.close().await
}

#[tokio::test]
async fn issued_close_fences_signed_in_primary_backup_and_recovery_requests() -> TestResult {
    let (db, s, id) = setup().await?.ok_or("PostgreSQL required")?;
    let closure: Uuid = sqlx::query_scalar(
        "INSERT INTO account_terminations(account_id,scheduled_for)
         VALUES($1,now()+interval '14 days') RETURNING id",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(s.request(id, input(false, true)).await?, Outcome::Requested);
    let (_, undo) = tokens(&db.pool).await?;
    assert_eq!(s.revert(&undo).await?, Outcome::Cancelled);
    sqlx::query(
        "INSERT INTO plat3_closure_work(termination_id,account_id,generation,close_operation_id)
         VALUES($1,$2,1,uuidv7())",
    )
    .bind(closure)
    .bind(id)
    .execute(&db.pool)
    .await?;
    for backup in [false, true] {
        assert_eq!(s.request(id, input(false, backup)).await?, Outcome::Refused);
    }
    let recovery = || RecoveryRequest {
        current_email: "old@example.invalid".into(),
        email: "recovery@example.invalid".into(),
        email_confirmation: "recovery@example.invalid".into(),
        proof: "verified-test-proof".into(),
    };
    assert_eq!(s.recover(recovery()).await?, Outcome::Refused);
    let live = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM account_email_changes WHERE account_id=$1 AND cancelled_at IS NULL)",
        )
        .bind(id)
        .fetch_one(&db.pool)
    };
    assert!(!live().await?);
    sqlx::query("UPDATE account_terminations SET cancelled_at=now() WHERE id=$1")
        .bind(closure)
        .execute(&db.pool)
        .await?;
    assert_eq!(s.recover(recovery()).await?, Outcome::Requested);
    assert!(live().await?);
    db.close().await
}

/// A primary revert and an address-first writer for the backup it restores
/// share one order: address claims, then the account row.
#[tokio::test]
async fn postgres_primary_revert_claims_restored_backup_before_account_row() -> TestResult {
    let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
    let prior = "first@example.invalid";
    let verified_at: OffsetDateTime = sqlx::query_scalar(
        "INSERT INTO account_backup_emails(account_id,email,verified_at)
         VALUES($1,$2,clock_timestamp()) RETURNING verified_at",
    )
    .bind(account)
    .bind(prior)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        service.request(account, input(true, false)).await?,
        Outcome::Requested
    );
    let (confirm, revert) = latest_tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::Changed);
    sqlx::query("UPDATE accounts SET email_change_blocked_until=clock_timestamp() WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    let replacement = Request {
        email: "replacement@example.invalid".into(),
        email_confirmation: "replacement@example.invalid".into(),
        ..input(false, true)
    };
    assert_eq!(
        service.request(account, replacement).await?,
        Outcome::Requested
    );
    let (confirm, _) = latest_tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::BackupConfirmed);

    // Park the revert on its change row, after it has taken the account row.
    let mut gate = db.pool.begin().await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    sqlx::query("SELECT id FROM account_email_changes WHERE kind='primary' FOR UPDATE")
        .execute(&mut *gate)
        .await?;
    let reverting = tokio::spawn({
        let service = service.clone();
        async move { service.revert(&revert).await }
    });
    wait_for_claim(&db.pool, gate_pid).await?;
    let revert_pid: i32 =
        sqlx::query_scalar("SELECT pid FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid))")
            .bind(gate_pid)
            .fetch_one(&db.pool)
            .await?;
    // The owner asks for the same backup address while the revert is open.
    let requesting = tokio::spawn({
        let service = service.clone();
        let request = Request {
            email: prior.into(),
            email_confirmation: prior.into(),
            ..input(false, true)
        };
        async move { service.request(account, request).await }
    });
    wait_for_claim(&db.pool, revert_pid).await?;
    gate.commit().await?;

    let (reverted, requested) = (reverting.await?, requesting.await?);
    assert!(
        matches!(reverted, Ok(Outcome::Reverted)) && matches!(requested, Ok(Outcome::Refused)),
        "revert: {reverted:?}, request: {requested:?}"
    );
    let restored: (String, String, OffsetDateTime) = sqlx::query_as(
        "SELECT a.email,b.email,b.verified_at FROM accounts a
         JOIN account_backup_emails b ON b.account_id=a.id WHERE a.id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        restored,
        ("old@example.invalid".into(), prior.into(), verified_at)
    );
    db.close().await
}

/// A restored backup that changed after the claims is never waited for: the
/// revert leaves the account as it was and the same link still works.
#[tokio::test]
async fn postgres_primary_revert_refuses_unclaimed_backup_and_keeps_link() -> TestResult {
    let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
    sqlx::query(
        "INSERT INTO account_backup_emails(account_id,email,verified_at)
         VALUES($1,'first@example.invalid',clock_timestamp())",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    assert_eq!(
        service.request(account, input(true, false)).await?,
        Outcome::Requested
    );
    let (confirm, revert) = latest_tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::Changed);
    sqlx::query("UPDATE accounts SET email_change_blocked_until=clock_timestamp() WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    let replacement = Request {
        email: "replacement@example.invalid".into(),
        email_confirmation: "replacement@example.invalid".into(),
        ..input(false, true)
    };
    assert_eq!(
        service.request(account, replacement).await?,
        Outcome::Requested
    );
    let (confirm, _) = latest_tokens(&db.pool).await?;
    assert_eq!(service.confirm(&confirm).await?, Outcome::BackupConfirmed);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at)
         VALUES(decode(repeat('07',32),'hex'),$1,'test',repeat('c',64),now()+interval '1 hour',now()+interval '1 day')",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    let state = "SELECT a.email,b.email,
            (SELECT count(*) FROM web_sessions WHERE account_id=a.id)
         FROM accounts a JOIN account_backup_emails b ON b.account_id=a.id WHERE a.id=$1";
    let before: (String, String, i64) = sqlx::query_as(state)
        .bind(account)
        .fetch_one(&db.pool)
        .await?;

    let mut held = db.pool.begin().await?;
    crate::accounts::claim_lock(&mut held, "other@example.invalid").await?;
    let mut gate = db.pool.begin().await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *gate)
        .await?;
    let reverting = tokio::spawn({
        let (service, revert) = (service.clone(), revert.clone());
        async move { service.revert(&revert).await }
    });
    wait_for_claim(&db.pool, gate_pid).await?;
    let changed = sqlx::query(
        "UPDATE account_email_changes SET previous_backup_email='other@example.invalid'
         WHERE account_id=$1 AND kind='backup' AND applied_at IS NOT NULL",
    )
    .bind(account)
    .execute(&mut *gate)
    .await?;
    assert_eq!(changed.rows_affected(), 1);
    gate.commit().await?;
    assert_eq!(reverting.await??, Outcome::Refused);
    let after: (String, String, i64) = sqlx::query_as(state)
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(after, before);

    held.rollback().await?;
    assert_eq!(service.revert(&revert).await?, Outcome::Reverted);
    let after: (String, String, i64) = sqlx::query_as(state)
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(
        after,
        (
            "old@example.invalid".into(),
            "other@example.invalid".into(),
            0
        )
    );
    db.close().await
}

/// A revert waits only for a backup it restores: a holder of any other backup
/// claim cannot delay the safety link.
#[tokio::test]
async fn postgres_primary_revert_ignores_claim_on_backup_it_keeps() -> TestResult {
    for applied in [true, false] {
        let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
        let prior = "first@example.invalid";
        sqlx::query(
            "INSERT INTO account_backup_emails(account_id,email,verified_at)
             VALUES($1,$2,clock_timestamp())",
        )
        .bind(account)
        .bind(prior)
        .execute(&db.pool)
        .await?;
        assert_eq!(
            service.request(account, input(applied, false)).await?,
            Outcome::Requested
        );
        let (confirm, revert) = latest_tokens(&db.pool).await?;
        let kept = if applied {
            assert_eq!(service.confirm(&confirm).await?, Outcome::Changed);
            prior
        } else {
            // The backup was replaced later, but a pending change restores nothing.
            let replacement = Request {
                email: "replacement@example.invalid".into(),
                email_confirmation: "replacement@example.invalid".into(),
                ..input(false, true)
            };
            assert_eq!(
                service.request(account, replacement).await?,
                Outcome::Requested
            );
            let (confirm, _) = latest_tokens(&db.pool).await?;
            assert_eq!(service.confirm(&confirm).await?, Outcome::BackupConfirmed);
            "replacement@example.invalid"
        };

        let mut held = db.pool.begin().await?;
        crate::accounts::claim_lock(&mut held, prior).await?;
        let reverted = service.revert(&revert).await;
        let expected = if applied {
            Outcome::Reverted
        } else {
            Outcome::Cancelled
        };
        assert!(
            matches!(&reverted, Ok(outcome) if *outcome == expected),
            "applied {applied}: {reverted:?}"
        );
        held.rollback().await?;
        let emails: (String, String) = sqlx::query_as(
            "SELECT a.email,b.email FROM accounts a
             JOIN account_backup_emails b ON b.account_id=a.id WHERE a.id=$1",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(emails, ("old@example.invalid".into(), kept.into()));
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_change_cleanup_skips_locked_mail_and_replays() -> TestResult {
    let (db, service, account) = setup().await?.ok_or("PostgreSQL required")?;
    assert_eq!(
        service.request(account, input(false, false)).await?,
        Outcome::Requested
    );
    let (_, revert) = tokens(&db.pool).await?;
    assert_eq!(service.revert(&revert).await?, Outcome::Cancelled);
    sqlx::query("UPDATE account_email_change_mail SET next_attempt_at=now()+interval '1 day'")
        .execute(&db.pool)
        .await?;
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    let worker = Worker {
        service,
        sender: sender.clone(),
    };
    let mut lease = db.pool.begin().await?;
    sqlx::query(
        "SELECT id FROM account_email_change_mail WHERE recipient='old@example.invalid' FOR UPDATE",
    )
    .execute(&mut *lease)
    .await?;
    worker.tick().await?;
    let retired = || {
        sqlx::query_scalar::<_,i64>(
        "SELECT count(*) FROM account_email_change_mail WHERE body='' AND next_attempt_at='infinity' AND delivered_at IS NULL"
    ).fetch_one(&db.pool)
    };
    assert_eq!(retired().await?, 1);
    lease.rollback().await?;
    let (a, b) = tokio::join!(worker.tick(), worker.tick());
    a?;
    b?;
    assert_eq!(retired().await?, 2);
    assert!(sender.emails.lock().unwrap().is_empty());
    db.close().await
}
