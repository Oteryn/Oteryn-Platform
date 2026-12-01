use super::*;
use crate::reset_http::tests::{
    ForgotBrowser, RESET_PRIMARY, allow_reset_password, db, queued_reset_tokens, resend_account,
};
use tokio::io::AsyncWriteExt;
#[tokio::test]
async fn encrypted_delivery_renders_and_refuses_tampering_and_consumed_tokens()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = db::Database::open().await? else {
        return Ok(());
    };
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    sqlx::query("INSERT INTO accounts(email,password_hash,locale,status) VALUES ('mail@example.test','unused','pl','active')").execute(&db.pool).await?;
    oteryn_identity::reset::request(&db.pool, "mail@example.test", &key).await?;
    let json: String =
        sqlx::query_scalar("SELECT payload::text FROM outbox WHERE kind='email.password-reset'")
            .fetch_one(&db.pool)
            .await?;
    let mut payload: Payload = serde_json::from_str(&json)?;
    let token = key.open(&payload.ciphertext).ok_or("ciphertext")?;
    assert!(!json.contains(&token));
    let mailer = Mailer {
        pool: db.pool.clone(),
        key,
        smtp: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1").build(),
        from: "portal@example.test".parse()?,
        origin: "https://portal.example.test".into(),
    };
    let message = mailer.prepare(&payload).await?.ok_or("message")?;
    let formatted = String::from_utf8(message.formatted())?.replace("=\r\n", "");
    assert!(formatted.contains(&format!(
        "https://portal.example.test/pl/reset-password/{token}"
    )));
    payload.ciphertext[15] ^= 1;
    assert!(mailer.prepare(&payload).await.is_err());
    payload.ciphertext[15] ^= 1;
    sqlx::query("UPDATE account_password_resets SET expires_at=now()-interval '1 second'")
        .execute(&db.pool)
        .await?;
    assert!(mailer.prepare(&payload).await?.is_none());
    sqlx::query(
        "UPDATE account_password_resets SET expires_at=now()+interval '1 hour',used_at=now()",
    )
    .execute(&db.pool)
    .await?;
    assert!(mailer.prepare(&payload).await?.is_none());
    db.close().await
}

#[tokio::test]
async fn forgot_password_redelivers_same_link_after_smtp_exhausts_retries()
-> Result<(), Box<dyn std::error::Error>> {
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    resend_account(&db.pool).await?;
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    let browser = ForgotBrowser::open(&db.pool, key.clone()).await?;
    browser.request(RESET_PRIMARY).await?;
    let original = queued_reset_tokens(&db.pool, &key)
        .await?
        .pop()
        .ok_or("missing reset")?;
    let (job, max_attempts): (uuid::Uuid, i32) =
        sqlx::query_as("SELECT id,max_attempts FROM outbox WHERE kind='email.password-reset'")
            .fetch_one(&db.pool)
            .await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mailer = Arc::new(Mailer {
        pool: db.pool.clone(),
        key: key.clone(),
        smtp: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1")
            .port(listener.local_addr()?.port())
            .build(),
        from: "portal@example.test".parse()?,
        origin: "https://portal.example.test".into(),
    });
    let mut registry = Registry::default();
    registry.register("email.password-reset", mailer.clone())?;
    assert!(max_attempts > 1);
    for attempt in 1..=max_attempts {
        sqlx::query("UPDATE outbox SET run_after=clock_timestamp() WHERE id=$1")
            .bind(job)
            .execute(&db.pool)
            .await?;
        let smtp = async {
            let (mut socket, _) = listener.accept().await?;
            socket.write_all(b"421 Service unavailable\r\n").await
        };
        let (batch, smtp) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(registry.batch(&db.pool), smtp)
        })
        .await?;
        smtp?;
        assert_eq!(batch?, 1);
        let (state, attempts): (String, i32) =
            sqlx::query_as("SELECT state,attempts FROM outbox WHERE id=$1")
                .bind(job)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(attempts, attempt);
        assert_eq!(
            state,
            if attempt == max_attempts {
                "dead"
            } else {
                "pending"
            }
        );
        if attempt == 1 {
            browser.request(RESET_PRIMARY).await?;
            assert_eq!(
                queued_reset_tokens(&db.pool, &key).await?,
                std::slice::from_ref(&original)
            );
        }
    }
    let inside_cooldown: bool = sqlx::query_scalar(
        "SELECT created_at>clock_timestamp()-interval '60 seconds' FROM account_password_resets",
    )
    .fetch_one(&db.pool)
    .await?;
    assert!(inside_cooldown);
    browser.request(RESET_PRIMARY).await?;
    assert_redelivered(&db.pool, &browser, &mailer, &key, job, &original).await?;
    db.close().await
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn assert_redelivered(
    pool: &PgPool,
    browser: &ForgotBrowser,
    mailer: &Mailer,
    key: &DeliveryKey,
    old_job: uuid::Uuid,
    original: &str,
) -> TestResult {
    let tokens = queued_reset_tokens(pool, key).await?;
    assert_eq!(tokens, [original, original]);
    let (id, state, payload, recipient): (uuid::Uuid, String, String, String) = sqlx::query_as(
        "SELECT o.id,o.state,o.payload::text,m.recipient FROM outbox o
         JOIN admin_mail_outbox m ON m.id=o.id
         WHERE o.kind='email.password-reset' AND o.id<>$1",
    )
    .bind(old_job)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        (state.as_str(), recipient.as_str()),
        ("pending", RESET_PRIMARY)
    );
    let message = mailer
        .prepare(&serde_json::from_str(&payload)?)
        .await?
        .ok_or("retry message")?;
    let formatted = String::from_utf8(message.formatted())?.replace("=\r\n", "");
    assert!(formatted.contains(&format!("/en/reset-password/{original}")));

    // Run a new registry and connection pool, as a restarted worker would.
    let worker_pool = pool
        .options()
        .clone()
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut registry = Registry::default();
    registry.register(
        "email.password-reset",
        Arc::new(Mailer {
            pool: worker_pool.clone(),
            key: key.clone(),
            smtp: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1")
                .port(listener.local_addr()?.port())
                .build(),
            from: mailer.from.clone(),
            origin: mailer.origin.clone(),
        }),
    )?;
    let capture = Arc::new(std::sync::Mutex::new(Vec::new()));
    let smtp = async {
        let (socket, _) = listener.accept().await?;
        crate::audit_l9_tests::smtp_session(socket, true, capture.clone()).await
    };
    let (batch, smtp) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(registry.batch(&worker_pool), smtp)
    })
    .await?;
    smtp?;
    assert_eq!(batch?, 1);
    let delivered = capture
        .lock()
        .map_err(|_| "capture lock")?
        .join("")
        .replace("=\r\n", "");
    assert!(delivered.contains(&format!("/en/reset-password/{original}")));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM outbox WHERE id=$1")
            .bind(id)
            .fetch_one(pool)
            .await?,
        "done"
    );
    worker_pool.close().await;

    allow_reset_password(pool).await?;
    browser
        .complete("wrong@example.test", original, false)
        .await?;
    browser.complete(RESET_PRIMARY, original, true).await?;
    browser.complete(RESET_PRIMARY, original, false).await?;
    let digest: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE email=$1")
        .bind(RESET_PRIMARY)
        .fetch_one(pool)
        .await?;
    assert!(oteryn_identity::password::verify(
        crate::reset_http::tests::RETRY_PASSWORD,
        &digest
    ));
    Ok(())
}

#[tokio::test]
async fn forgot_password_redelivers_same_link_after_final_lease_expires() -> TestResult {
    recover_terminal_delivery(false, false).await
}

#[tokio::test]
async fn forgot_password_redelivers_same_link_after_preparation_error() -> TestResult {
    recover_terminal_delivery(true, false).await
}

#[tokio::test]
async fn forgot_password_recovers_pre_witness_delivery() -> TestResult {
    recover_terminal_delivery(false, true).await
}

async fn recover_terminal_delivery(preparation_error: bool, legacy: bool) -> TestResult {
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    let account = resend_account(&db.pool).await?;
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    let browser = ForgotBrowser::open(&db.pool, key.clone()).await?;
    browser.request(RESET_PRIMARY).await?;
    let original = queued_reset_tokens(&db.pool, &key)
        .await?
        .pop()
        .ok_or("original proof")?;
    let job: uuid::Uuid = sqlx::query_scalar(
        "UPDATE outbox SET max_attempts=1
        WHERE kind='email.password-reset' RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    if legacy {
        // The older payload contains no channel and its issuance witness is NULL.
        sqlx::query(
            "UPDATE outbox SET mail_reset_issued_at=NULL,payload=payload-'backup' WHERE id=$1",
        )
        .bind(job)
        .execute(&db.pool)
        .await?;
    }
    let mailer = Mailer {
        pool: db.pool.clone(),
        key: key.clone(),
        smtp: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1").build(),
        from: "portal@example.test".parse()?,
        origin: "https://portal.example.test".into(),
    };
    let mut registry = Registry::default();
    registry.register(
        "email.password-reset",
        Arc::new(Mailer {
            key: DeliveryKey::parse(&"22".repeat(32)).ok_or("wrong delivery key")?,
            pool: mailer.pool.clone(),
            smtp: mailer.smtp.clone(),
            from: mailer.from.clone(),
            origin: mailer.origin.clone(),
        }),
    )?;
    let expected = if preparation_error {
        assert_eq!(registry.batch(&db.pool).await?, 1);
        "invalid reset ciphertext"
    } else {
        let claim = oteryn_db::outbox::claim(&db.pool, 1, 60)
            .await?
            .pop()
            .ok_or("claim")?;
        browser.request(RESET_PRIMARY).await?;
        assert_eq!(
            queued_reset_tokens(&db.pool, &key).await?,
            [original.as_str()]
        );
        sqlx::query(
            "UPDATE outbox SET leased_until=clock_timestamp()-interval '1 second' WHERE id=$1",
        )
        .bind(job)
        .execute(&db.pool)
        .await?;
        assert_eq!(registry.batch(&db.pool).await?, 0);
        assert!(!oteryn_db::outbox::finish(&db.pool, &claim, None, false).await?);
        "lease expired on final attempt"
    };
    assert_eq!(
        sqlx::query_as::<_, (String, String)>("SELECT state,last_error FROM outbox WHERE id=$1")
            .bind(job)
            .fetch_one(&db.pool)
            .await?,
        ("dead".into(), expected.into()),
    );
    let initial_expiry: sqlx::types::time::OffsetDateTime =
        sqlx::query_scalar("SELECT expires_at FROM account_password_resets WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    browser.request(RESET_PRIMARY).await?;
    assert_eq!(
        queued_reset_tokens(&db.pool, &key).await?,
        [original.as_str(), original.as_str()],
        "explicit retry must queue the original proof",
    );
    assert_eq!(
        sqlx::query_as::<_, (sqlx::types::time::OffsetDateTime, bool)>(
            "SELECT expires_at,redelivered_at IS NOT NULL FROM account_password_resets WHERE account_id=$1",
        ).bind(account).fetch_one(&db.pool).await?,
        (initial_expiry, true),
    );
    if preparation_error {
        // The allowance survives restart and exhaustion of the retry.
        sqlx::query("UPDATE outbox SET state='dead' WHERE id<>$1")
            .bind(job)
            .execute(&db.pool)
            .await?;
        browser.request(RESET_PRIMARY).await?;
        assert_eq!(
            queued_reset_tokens(&db.pool, &key).await?,
            [original.as_str(), original.as_str()]
        );
        sqlx::query("UPDATE outbox SET state='pending' WHERE id<>$1")
            .bind(job)
            .execute(&db.pool)
            .await?;
    }
    assert_redelivered(&db.pool, &browser, &mailer, &key, job, &original).await?;
    db.close().await
}

#[tokio::test]
async fn terminal_unreadable_ciphertext_gets_one_alternate_proof() -> TestResult {
    for use_alternate in [false, true] {
        let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
        let account = resend_account(&db.pool).await?;
        let old_key = DeliveryKey::parse(&"11".repeat(32)).ok_or("old key")?;
        ForgotBrowser::open(&db.pool, old_key.clone())
            .await?
            .request(RESET_PRIMARY)
            .await?;
        let original = queued_reset_tokens(&db.pool, &old_key)
            .await?
            .pop()
            .ok_or("original proof")?;
        let key = DeliveryKey::parse(&"22".repeat(32)).ok_or("replacement key")?;
        let browser = ForgotBrowser::open(&db.pool, key.clone()).await?;
        let mailer = Arc::new(Mailer {
            pool: db.pool.clone(),
            key: key.clone(),
            smtp: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1").build(),
            from: "portal@example.test".parse()?,
            origin: "https://portal.example.test".into(),
        });
        sqlx::query("UPDATE outbox SET max_attempts=1 WHERE kind='email.password-reset'")
            .execute(&db.pool)
            .await?;
        let mut registry = Registry::default();
        registry.register("email.password-reset", mailer.clone())?;
        assert_eq!(registry.batch(&db.pool).await?, 1);

        // A failed enqueue must preserve the allowance and original live proof.
        sqlx::query("ALTER TABLE outbox ADD CONSTRAINT reject_retry CHECK (kind<>'email.password-reset') NOT VALID")
            .execute(&db.pool).await?;
        assert!(
            oteryn_identity::reset::request_with_replacement(&db.pool, RESET_PRIMARY, &key)
                .await
                .is_err()
        );
        assert_eq!(sqlx::query_as::<_, (bool, bool)>(
            "SELECT used_at IS NULL,redelivered_at IS NULL FROM account_password_resets WHERE account_id=$1",
        ).bind(account).fetch_one(&db.pool).await?, (true, true));
        sqlx::query("ALTER TABLE outbox DROP CONSTRAINT reject_retry")
            .execute(&db.pool)
            .await?;
        browser.request(RESET_PRIMARY).await?;
        let delivery: Payload = serde_json::from_str(&sqlx::query_scalar::<_, String>(
            "SELECT payload::text FROM outbox WHERE kind='email.password-reset' AND state='pending'",
        ).fetch_one(&db.pool).await?)?;
        let alternate = key.open(&delivery.ciphertext).ok_or("retry proof")?;
        assert_ne!(alternate, original);
        assert!(mailer.prepare(&delivery).await?.is_some());
        allow_reset_password(&db.pool).await?;
        let (winner, loser) = if use_alternate {
            (&alternate, &original)
        } else {
            (&original, &alternate)
        };
        browser.complete(RESET_PRIMARY, winner, true).await?;
        browser.complete(RESET_PRIMARY, loser, false).await?;
        browser.complete(RESET_PRIMARY, winner, false).await?;
        assert!(mailer.prepare(&delivery).await?.is_none());
        db.close().await?;
    }
    Ok(())
}
