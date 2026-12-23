#[path = "login_test_db.rs"]
mod database;
use super::*;
#[test]
fn validation_and_redaction() {
    let mut input = Credentials {
        email: " A@example.test ".into(),
        password: "short".into(),
    };
    assert!(input.valid());
    assert!(!format!("{input:?}").contains("short"));
    input.password.clear();
    assert!(!input.valid());
    input.password = "x".repeat(1025);
    assert!(!input.valid());
    input.password = "pw".into();
    input.email = "bad".into();
    assert!(!input.valid());
    assert!(!password::verify("wrong", DUMMY_HASH));
    assert!(!password::verify("wrong", "malformed"));
}
#[test]
fn authorize_return_accepts_only_the_local_authorize_route() {
    let valid = "/oauth/authorize?response_type=code&client_id=oteryn-client&state=s%20t";
    assert!(authorize_return(valid));
    let long = format!("/oauth/authorize?q={}", "a".repeat(8192));
    for bad in [
        "",
        "/",
        "/oauth/authorize",
        "/oauth/authorize?",
        "/oauth/authorizeX?a=1",
        "/oauth/token?a=1",
        "//evil.example/oauth/authorize?a=1",
        "https://evil.example/oauth/authorize?a=1",
        "/oauth/authorize?a=1#frag",
        "/oauth/authorize?a=1\\evil",
        "/oauth/authorize?a=1 b",
        "/oauth/authorize?a=1\r\nLocation:x",
        "/oauth/authorize?a=\u{e9}",
        long.as_str(),
    ] {
        assert!(!authorize_return(bad), "{bad:?}");
    }
}
/// OTERYN_NATIVE_LOGIN_CHALLENGE_V1: a sign-in started on the challenge page
/// returns to that page, under the same rules as the authorize route.
#[test]
fn authorize_return_also_accepts_the_native_login_challenge_page() {
    assert!(authorize_return(
        "/oauth/challenge?client_id=c&challenge_id=i&redirect_uri=http%3A%2F%2F127.0.0.1%3A5%2Fcb&state=s"
    ));
    let long = format!("/oauth/challenge?q={}", "a".repeat(8192));
    for bad in [
        "/oauth/challenge",
        "/oauth/challenge?",
        "/oauth/challengeX?a=1",
        "//evil.example/oauth/challenge?a=1",
        "/oauth/challenge?a=1#frag",
        "/oauth/challenge?a=1\\evil",
        "/oauth/challenge?a=1 b",
        long.as_str(),
    ] {
        assert!(!authorize_return(bad), "{bad:?}");
    }
}
#[tokio::test]
async fn postgres_login_rehash_refusals_and_bad_input() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(database) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = database.pool.clone();
    let email = format!("login-{}@example.test", uuid::Uuid::now_v7());
    let old = password::PasswordConfig {
        memory_kib: 8192,
        iterations: 1,
        parallelism: 1,
    }
    .hash("test password")?;
    let id: AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(&email).bind(&old).fetch_one(&pool).await?;
    let credentials = |email: &str, pass: &str| Credentials {
        email: email.into(),
        password: pass.into(),
    };
    let session = oteryn_db::test_support::authority_session_fixture(&pool, id).await?;
    assert_eq!(
        oteryn_db::test_support::contend_authority_writer(
            &pool,
            &session,
            authenticate(&pool, credentials(&email.to_uppercase(), "test password")),
        )
        .await??,
        Some(id)
    );
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_ne!(old, hash);
    assert!(!password::needs_rehash(&hash));
    assert!(password::verify("test password", &hash));
    assert_eq!(
        authenticate(&pool, credentials(&email, "wrong")).await?,
        None
    );
    assert_eq!(
        authenticate(&pool, credentials("absent@example.test", "wrong")).await?,
        None
    );
    assert_eq!(authenticate(&pool, credentials("bad", "")).await?, None);
    for status in ["suspended", "closed", "pending_verification"] {
        sqlx::query("UPDATE accounts SET status=$2 WHERE id=$1")
            .bind(id)
            .bind(status)
            .execute(&pool)
            .await?;
        assert_eq!(
            authenticate(&pool, credentials(&email, "test password")).await?,
            None
        );
    }
    sqlx::query("UPDATE accounts SET status='active',login_mfa_required=true WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    assert_eq!(
        authenticate(&pool, credentials(&email, "test password")).await?,
        None
    );
    sqlx::query("UPDATE accounts SET login_mfa_required=false,email_verified_at=NULL WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    assert_eq!(
        authenticate(&pool, credentials(&email, "test password")).await?,
        None
    );
    sqlx::query("DELETE FROM accounts WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    database.close().await?;
    Ok(())
}

/// Known and unknown accounts wait in the same queue and hold no connection there.
#[tokio::test]
async fn postgres_login_waits_for_one_shared_hashing_permit()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::password::{
        HashGate,
        gate_tests::{held, until},
    };
    use std::sync::Arc;
    let Some(database) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = database.pool.clone();
    let id: AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('queued@example.test',$1,'active','en',now()) RETURNING id")
        .bind(password::hash("test password")?)
        .fetch_one(&pool)
        .await?;
    let gate = Arc::new(HashGate::new(1));
    let (mut busy, work) = held();
    let blocker = tokio::spawn({
        let gate = Arc::clone(&gate);
        async move { gate.run(work).await }
    });
    busy.started.recv().await.ok_or("work did not start")?;

    let login = |email: &str| {
        let (pool, gate) = (pool.clone(), Arc::clone(&gate));
        let input = Credentials {
            email: email.into(),
            password: "test password".into(),
        };
        tokio::spawn(async move { verify_authorized(&pool, &gate, input, true).await })
    };
    let known = login("queued@example.test");
    let unknown = login("absent@example.test");
    until(&gate, |stats| stats.waiting == 2).await?;
    // A released connection returns to the pool on its own task.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while pool.num_idle() != pool.size() as usize {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await?;
    assert!(!known.is_finished() && !unknown.is_finished());
    assert_eq!(gate.stats().started, 1);

    busy.release.send(())?;
    blocker.await??;
    let (proof, hash) = known.await??.ok_or("known account refused")?;
    assert_eq!(proof.account, id);
    assert!(password::verify("test password", &hash));
    assert!(unknown.await??.is_none());
    let stats = gate.stats();
    assert_eq!((stats.started, stats.in_use, stats.waiting), (3, 0, 0));
    database.close().await
}

#[tokio::test]
async fn postgres_login_upgrade_returns_the_replacement_hash()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(database) = database::Database::open().await? else {
        return Ok(());
    };
    let old = password::PasswordConfig {
        memory_kib: 8192,
        iterations: 1,
        parallelism: 1,
    }
    .hash("test password")?;
    sqlx::query("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('upgrade@example.test',$1,'active','en',now())")
        .bind(&old)
        .execute(&database.pool)
        .await?;
    let input = Credentials {
        email: "upgrade@example.test".into(),
        password: "test password".into(),
    };
    let (_, proven) = authenticate_with_hash(&database.pool, input)
        .await?
        .ok_or("upgrade refused")?;
    let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts")
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(proven, stored);
    assert_ne!(proven, old);
    database.close().await
}

/// A hash that is current is only read: the account keeps its row version, so
/// the check leaves nothing to make durable.
#[tokio::test]
async fn postgres_login_with_a_current_hash_writes_no_account_version()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(database) = database::Database::open().await? else {
        return Ok(());
    };
    let current = password::hash("test password")?;
    assert!(!password::needs_rehash(&current));
    sqlx::query("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('current@example.test',$1,'active','en',now())")
        .bind(&current)
        .execute(&database.pool)
        .await?;
    let version = || {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT xmin::text,ctid::text,password_hash FROM accounts",
        )
        .fetch_one(&database.pool)
    };
    let before = version().await?;
    let input = Credentials {
        email: "current@example.test".into(),
        password: "test password".into(),
    };
    let (_, proven) = authenticate_with_hash(&database.pool, input)
        .await?
        .ok_or("sign-in refused")?;
    assert_eq!(proven, current);
    assert_eq!(version().await?, before);
    database.close().await
}
