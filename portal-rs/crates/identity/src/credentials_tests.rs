use super::*;
use crate::breach::tests::{Mock, Reply, range};
use crate::credentials_test_db as database;
use crate::password_replacement_test_support as independent_credentials;
#[derive(Debug)]
struct Accounts(crate::accounts::Accounts);
impl oteryn_notify::AccountState for Accounts {
    fn active_verified(
        &self,
        id: AccountId,
    ) -> oteryn_notify::NotifyFuture<'_, Option<oteryn_notify::Account>> {
        Box::pin(async move {
            Ok(self
                .0
                .find_by_id(id)
                .await?
                .filter(|a| a.status == "active" && a.email_verified_at.is_some())
                .map(|a| oteryn_notify::Account {
                    email: a.email,
                    locale: oteryn_notify::Locale::En,
                }))
        })
    }
}
struct Revoke {
    fail: bool,
}
impl AuthorizationRevoker for Revoke {
    fn revoke<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
    ) -> EffectFuture<'a> {
        Box::pin(async move {
            sqlx::query("UPDATE test_authorizations SET revoked=true WHERE account_id=$1")
                .bind(account)
                .execute(&mut **tx)
                .await?;
            if self.fail {
                return Err(sqlx::Error::Protocol("test refusal".into()));
            }
            Ok(())
        })
    }
}
fn input(current: &str, new: &str) -> PasswordChange {
    PasswordChange {
        current_password: current.into(),
        password: new.into(),
        password_confirmation: new.into(),
        step_up: String::new(),
    }
}
#[test]
fn validates_password_change() {
    assert!(input("old password", "new password").valid());
    assert!(!input("old password", "old password").valid());
    assert!(!input("", "new password").valid());
    assert!(!input("old password", "short").valid());
    let mut change = input("old password", "new password");
    change.password_confirmation.clear();
    assert!(!change.valid());
}
#[tokio::test]
async fn postgres_change_revocation_rollback_and_sudo() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = db.pool.clone();
    sqlx::query(
        "CREATE TABLE test_authorizations(account_id uuid,kind text,revoked boolean DEFAULT false)",
    )
    .execute(&pool)
    .await?;
    let hash = password::hash("old password")?;
    let id:AccountId=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(format!("{}@example.test",AccountId::now_v7())).bind(&hash).fetch_one(&pool).await?;
    for kind in [
        "oauth_code",
        "oauth_access",
        "oauth_refresh",
        "device",
        "trusted_device",
    ] {
        sqlx::query("INSERT INTO test_authorizations(account_id,kind) VALUES($1,$2)")
            .bind(id)
            .bind(kind)
            .execute(&pool)
            .await?;
    }
    for clean in ["new password", "next password"] {
        crate::breach::tests::allow(&pool, clean).await?;
    }
    let token = vec![1u8; 32];
    for n in [1u8, 2] {
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))").bind(vec![n;32]).bind(id).bind("a".repeat(64)).execute(&pool).await?;
    }
    let notifications = Arc::new(oteryn_notify::Notifications {
        pool: pool.clone(),
        accounts: Arc::new(Accounts(crate::accounts::Accounts { pool: pool.clone() })),
        unsubscribe: oteryn_notify::Unsubscribe::new(
            vec![7; 32],
            "https://example.test/unsubscribe".into(),
        )
        .map_err(|e| e.to_string())?,
    });
    let mut service = Credentials {
        pool: pool.clone(),
        enabled: false,
        revoker: Arc::new(Revoke { fail: false }),
        notifications,
    };
    assert_eq!(
        service
            .change(&token, input("old password", "new password"))
            .await?,
        Outcome::Refused
    );
    service.enabled = true;
    assert_eq!(
        service
            .change(&token, input("bad password", "new password"))
            .await?,
        Outcome::Refused
    );
    assert_eq!(
        service
            .change(&token, input("old password", "short"))
            .await?,
        Outcome::Invalid
    );
    assert_eq!(
        service
            .change(&[9; 32], input("old password", "new password"))
            .await?,
        Outcome::Refused
    );
    assert_eq!(service.require_sudo(&token).await?, None);
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '10 minutes' WHERE id_hash=$1")
        .bind(&token)
        .execute(&pool)
        .await?;
    assert_eq!(service.require_sudo(&token).await?, Some(id));
    sqlx::query("UPDATE web_sessions SET sudo_until=now() WHERE id_hash=$1")
        .bind(&token)
        .execute(&pool)
        .await?;
    assert_eq!(service.require_sudo(&token).await?, None);
    service.revoker = Arc::new(Revoke { fail: true });
    assert!(
        service
            .change(&token, input("old password", "new password"))
            .await
            .is_err()
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM test_authorizations WHERE revoked")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
    let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(stored, hash);
    service.revoker = Arc::new(UnavailableRevoker);
    assert!(
        service
            .change(&token, input("old password", "new password"))
            .await
            .is_err()
    );
    service.revoker = Arc::new(Revoke { fail: false });
    sqlx::query(
        "ALTER TABLE email_outbox ADD CONSTRAINT reject_test_email CHECK (false) NOT VALID",
    )
    .execute(&pool)
    .await?;
    assert!(
        service
            .change(&token, input("old password", "new password"))
            .await
            .is_err()
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM test_authorizations WHERE revoked")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 2);
    sqlx::query("ALTER TABLE email_outbox DROP CONSTRAINT reject_test_email")
        .execute(&pool)
        .await?;
    assert_eq!(
        oteryn_db::test_support::contend_authority_writer(
            &pool,
            &token,
            service.change(&token, input("old password", "new password")),
        )
        .await??,
        Outcome::Changed
    );
    let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert!(password::verify("new password", &stored));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM test_authorizations WHERE revoked")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 5);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM email_outbox WHERE account_id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    let generation: i64 =
        sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(generation, 2);
    assert_eq!(
        service
            .change(&token, input("new password", "next password"))
            .await?,
        Outcome::Refused
    );
    db.close().await?;
    Ok(())
}

/// The confirmed recovery key seeded for the changing account.
const STEP_UP_KEY: &str = "OTERYN-STEP-UP0-TEST-KEY0";

async fn integrated_change(
    current: &str,
    new: &str,
    reply: Reply,
    expected: Outcome,
) -> Result<(), Box<dyn std::error::Error>> {
    integrated_change_with(current, new, reply, expected, true, STEP_UP_KEY).await
}

async fn integrated_change_with(
    current: &str,
    new: &str,
    reply: Reply,
    expected: Outcome,
    confirmed_key: bool,
    step_up: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let range = Mock::start(reply).await?;
    let pool = db.pool.clone();
    let id: AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id")
        .bind(format!("{}@example.test",AccountId::now_v7())).bind(password::hash("old password")?).fetch_one(&pool).await?;
    let other: AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,'unusable','active','en',now()) RETURNING id")
        .bind(format!("{}@example.test",AccountId::now_v7())).fetch_one(&pool).await?;
    for (account, n) in [(id, 1u8), (id, 2u8), (other, 3u8)] {
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))").bind(vec![n;32]).bind(account).bind("a".repeat(64)).execute(&pool).await?;
    }
    for account in [id, other] {
        independent_credentials::seed(&pool, account, account != id || confirmed_key).await?;
        sqlx::query("INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash) VALUES(uuidv7(),$1,'test',decode(repeat('00',32),'hex'))").bind(account).execute(&pool).await?;
        sqlx::query("INSERT INTO oauth_authorization_codes(code_hash,account_id,client_id,redirect_uri,challenge,credential_hash) VALUES($1,$2,'test','https://example.test/callback','test',$1)").bind(account.as_bytes().repeat(2)).bind(account).execute(&pool).await?;
        sqlx::query("INSERT INTO device_sessions(id,account_id,client_id,enrollment_token_id,game_generation,native_generation,absolute_expires_at,idle_expires_at) VALUES(uuidv7(),$1,uuidv7(),$2,1,1,9999999999,9999999999)").bind(account).bind(account.to_string()).execute(&pool).await?;
    }
    sqlx::query("UPDATE account_recovery_keys SET key_hash=$2 WHERE account_id=$1")
        .bind(id)
        .bind(password::hash(&crate::recovery_key::normalize(
            STEP_UP_KEY,
        ))?)
        .execute(&pool)
        .await?;
    let own_handle = crate::native_recovery_test_support::handle(&pool, id).await?;
    let other_handle = crate::native_recovery_test_support::handle(&pool, other).await?;
    let service = Credentials {
        pool: pool.clone(),
        enabled: true,
        revoker: Arc::new(TransactionalRevoker),
        notifications: Arc::new(oteryn_notify::Notifications {
            pool: pool.clone(),
            accounts: Arc::new(Accounts(crate::accounts::Accounts { pool: pool.clone() })),
            unsubscribe: oteryn_notify::Unsubscribe::new(
                vec![7; 32],
                "https://example.test/unsubscribe".into(),
            )
            .map_err(|e| e.to_string())?,
        }),
    };
    sqlx::query("INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,revert_hash,immediate,confirmed_at,apply_after,expires_at,revert_until) SELECT id,'primary',email,'pending@example.test',$2,$3,false,now(),now()+interval '7 days',now()+interval '8 days',now()+interval '30 days' FROM accounts WHERE id=$1").bind(id).bind(vec![1u8;32]).bind(vec![2u8;32]).execute(&pool).await?;
    let changed = expected == Outcome::Changed;
    assert_eq!(
        service
            .change_with(
                &range.checker(&pool),
                &[1; 32],
                PasswordChange {
                    step_up: step_up.into(),
                    ..input(current, new)
                }
            )
            .await?,
        expected
    );
    // Malformed input is refused before the range is requested.
    assert_eq!(range.hits(), usize::from(expected != Outcome::Invalid));
    let cancelled: bool = sqlx::query_scalar(
        "SELECT cancelled_at IS NOT NULL FROM account_email_changes WHERE account_id=$1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(cancelled, changed, "pending email change cancellation");
    for (account, revoked, sessions, generation) in [
        (
            id,
            changed,
            if changed { 0i64 } else { 2 },
            if changed { 2i64 } else { 1 },
        ),
        (other, false, 1, 1),
    ] {
        let row:(i64,i64,i64,i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM web_sessions WHERE account_id=$1),(SELECT count(*) FROM oauth_token_families WHERE account_id=$1 AND revoked_at IS NOT NULL),(SELECT count(*) FROM device_sessions WHERE account_id=$1 AND revoked_at IS NOT NULL),(SELECT count(*) FROM oauth_authorization_codes WHERE account_id=$1 AND revoked_at IS NOT NULL),native_security_generation FROM accounts WHERE id=$1").bind(account).fetch_one(&pool).await?;
        assert_eq!(
            row,
            (
                sessions,
                i64::from(revoked),
                i64::from(revoked),
                i64::from(revoked),
                generation
            )
        );
        independent_credentials::assert_revoked(&pool, account, revoked).await?;
    }
    // The change ends the account's native recovery handles in its transaction.
    assert_eq!(
        crate::native_recovery_test_support::revoked(&pool, &own_handle).await?,
        changed
    );
    assert!(!crate::native_recovery_test_support::revoked(&pool, &other_handle).await?);
    let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert!(password::verify(
        if changed { new } else { "old password" },
        &stored
    ));
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn postgres_integrated_password_change_revokes_other_authorizations()
-> Result<(), Box<dyn std::error::Error>> {
    let clean = Reply::Ok(range("new password", false));
    integrated_change("old password", "new password", clean, Outcome::Changed).await
}
#[tokio::test]
async fn password_change_with_confirmed_key_refuses_password_only()
-> Result<(), Box<dyn std::error::Error>> {
    for step_up in ["", "OTERYN-WRON-GKEY-0000-0000"] {
        let clean = Reply::Ok(range("new password", false));
        integrated_change_with(
            "old password",
            "new password",
            clean,
            Outcome::Refused,
            true,
            step_up,
        )
        .await?;
    }
    Ok(())
}
#[tokio::test]
async fn password_change_without_confirmed_key_needs_only_the_password()
-> Result<(), Box<dyn std::error::Error>> {
    let clean = Reply::Ok(range("new password", false));
    integrated_change_with(
        "old password",
        "new password",
        clean,
        Outcome::Changed,
        false,
        "",
    )
    .await
}
#[tokio::test]
async fn postgres_integrated_password_change_wrong_current_refused()
-> Result<(), Box<dyn std::error::Error>> {
    let clean = Reply::Ok(range("new password", false));
    integrated_change("wrong password", "new password", clean, Outcome::Refused).await
}
#[tokio::test]
async fn postgres_integrated_password_change_bad_input() -> Result<(), Box<dyn std::error::Error>> {
    integrated_change(
        "old password",
        "short",
        Reply::Status(500),
        Outcome::Invalid,
    )
    .await
}
#[tokio::test]
async fn postgres_breached_new_password_is_refused_without_effects()
-> Result<(), Box<dyn std::error::Error>> {
    let breached = Reply::Ok(range("new password", true));
    integrated_change("old password", "new password", breached, Outcome::Breached).await
}
#[tokio::test]
async fn postgres_range_outage_refuses_password_change() -> Result<(), Box<dyn std::error::Error>> {
    integrated_change(
        "old password",
        "new password",
        Reply::Status(500),
        Outcome::Unavailable,
    )
    .await?;
    integrated_change(
        "old password",
        "new password",
        Reply::Hang,
        Outcome::Unavailable,
    )
    .await
}

#[tokio::test]
async fn postgres_password_change_rechecks_session_after_email_change_wait()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let old_hash = password::hash("old password")?;
    let account: AccountId = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('password@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(&old_hash)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until)
         VALUES($1,'primary','password@example.test','pending@example.test',$2,$3,false,now()+interval '7 days',now()+interval '8 days',now()+interval '30 days')",
    )
    .bind(account)
    .bind([3u8; 32].as_slice())
    .bind([4u8; 32].as_slice())
    .execute(pool)
    .await?;
    let service = Credentials {
        pool: pool.clone(),
        enabled: true,
        revoker: Arc::new(TransactionalRevoker),
        notifications: Arc::new(oteryn_notify::Notifications {
            pool: pool.clone(),
            accounts: Arc::new(Accounts(crate::accounts::Accounts { pool: pool.clone() })),
            unsubscribe: oteryn_notify::Unsubscribe::new(
                vec![7; 32],
                "https://example.test/unsubscribe".into(),
            )
            .map_err(|e| e.to_string())?,
        }),
    };
    let range = Mock::start(Reply::Ok(range("new password", false))).await?;
    for (session, expire) in [(1u8, true), (2u8, false)] {
        let token = vec![session; 32];
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,repeat('a',64),'test',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))")
            .bind(&token).bind(account).execute(pool).await?;
        let mut blocker = pool.begin().await?;
        let pid: i32 = sqlx::query_scalar(
            "SELECT pg_backend_pid() FROM account_email_changes WHERE account_id=$1 FOR UPDATE",
        )
        .bind(account)
        .fetch_one(&mut *blocker)
        .await?;
        let checker = range.checker(pool);
        let service = service.clone();
        let request_token = token.clone();
        let request = tokio::spawn(async move {
            service
                .change_with(
                    &checker,
                    &request_token,
                    input("old password", "new password"),
                )
                .await
        });
        crate::last_wait_tests::wait_for_blocker(pool, pid).await?;
        if expire {
            sqlx::query(
                "UPDATE web_sessions SET idle_expires_at=clock_timestamp() WHERE id_hash=$1",
            )
            .bind(token)
            .execute(pool)
            .await?;
        }
        blocker.rollback().await?;
        assert_eq!(
            request.await??,
            if expire {
                Outcome::Refused
            } else {
                Outcome::Changed
            }
        );
        let (hash, cancelled, events): (String, bool, i64) = sqlx::query_as(
            "SELECT a.password_hash, c.cancelled_at IS NOT NULL,
                    (SELECT count(*) FROM credential_security_events WHERE account_id=a.id)
             FROM accounts a JOIN account_email_changes c ON c.account_id=a.id WHERE a.id=$1",
        )
        .bind(account)
        .fetch_one(pool)
        .await?;
        assert_eq!((cancelled, events), (!expire, i64::from(!expire)));
        if expire {
            assert_eq!(hash, old_hash);
        } else {
            assert!(password::verify("new password", &hash));
        }
    }
    db.close().await
}

#[tokio::test]
async fn password_proof_covers_only_the_verified_hash() -> Result<(), Box<dyn std::error::Error>> {
    let stored = password::hash("old password")?;
    let proof = prove(Some(stored.clone()), "old password".into()).await?;
    assert!(proof.proves(&stored));
    assert!(!proof.proves(&password::hash("old password")?));
    assert!(!format!("{proof:?}").contains("argon2"));
    for (hash, secret) in [
        (Some(stored.clone()), "wrong password".to_owned()),
        (Some(stored.clone()), String::new()),
        (Some(stored.clone()), "x".repeat(1025)),
        (None, "old password".to_owned()),
    ] {
        assert!(!prove(hash, secret).await?.proves(&stored));
    }
    assert!(!PasswordProof::default().proves(""));
    Ok(())
}

#[tokio::test]
async fn postgres_sudo_refuses_a_proof_older_than_the_locked_password()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = &db.pool;
    let stored = password::hash("old password")?;
    let id: AccountId = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('sudo-proof@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(&stored)
    .fetch_one(pool)
    .await?;
    let session = [7u8; 32];
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,repeat('a',64),'test',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))")
        .bind(session.as_slice()).bind(id).execute(pool).await?;
    let proof = prove_password(pool, &session, "old password".into()).await?;
    let absent = prove_password(pool, &[8; 32], "old password".into()).await?;
    assert!(!absent.proves(&stored));

    let mut tx = pool.begin().await?;
    let (account, locked) = authenticated(&mut tx, &session)
        .await?
        .ok_or("live session refused")?;
    assert_eq!(
        verify_sudo(pool, &mut tx, account, &proof, &locked, None, false).await?,
        Some(SudoProof::Password)
    );
    // The same password under a hash written after the proof is refused too.
    let changed = password::hash("old password")?;
    assert_eq!(
        verify_sudo(pool, &mut tx, account, &proof, &changed, None, false).await?,
        None
    );
    tx.rollback().await?;

    sqlx::query("UPDATE web_sessions SET idle_expires_at=clock_timestamp() WHERE id_hash=$1")
        .bind(session.as_slice())
        .execute(pool)
        .await?;
    let expired = prove_password(pool, &session, "old password".into()).await?;
    assert!(!expired.proves(&stored));
    db.close().await
}

#[test]
fn sudo_methods_distinguish_password_and_authenticator() {
    assert_eq!(SudoProof::Password.method(), "password");
    assert_eq!(SudoProof::PasswordAndTotp.method(), "password_totp");
}
