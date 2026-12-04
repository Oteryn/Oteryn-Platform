use super::*;
use crate::reset_http::tests::{
    ForgotBrowser, RESET_PRIMARY, assert_replacement_is_single_use, assert_reset_completions, db,
    queued_reset_tokens, resend_account,
};
use oteryn_identity::reset;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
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
    assert!(formatted.contains("MIME-Version: 1.0\r\n"));
    assert!(formatted.contains("Content-Type: text/plain; charset=utf-8\r\n"));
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
async fn forgot_password_resends_link_after_delivery_exhausts_retries()
-> Result<(), Box<dyn std::error::Error>> {
    reset_after_delivery_exhausts_retries(false).await
}

#[tokio::test]
async fn forgot_password_preserves_a_delivered_link_when_smtp_loses_the_acknowledgement()
-> Result<(), Box<dyn std::error::Error>> {
    reset_after_delivery_exhausts_retries(true).await
}

async fn reset_after_delivery_exhausts_retries(
    ambiguous_first_attempt: bool,
) -> Result<(), Box<dyn std::error::Error>> {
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
            if ambiguous_first_attempt && attempt == 1 {
                smtp_accept_data_without_reply(&mut socket).await?;
            } else {
                drop(socket);
            }
            Ok::<_, std::io::Error>(())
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
    browser.request(RESET_PRIMARY).await?;
    assert_eq!(
        queued_reset_tokens(&db.pool, &key).await?,
        std::slice::from_ref(&original)
    );
    sqlx::query("UPDATE outbox SET created_at=clock_timestamp()-interval '61 seconds' WHERE id=$1")
        .bind(job)
        .execute(&db.pool)
        .await?;
    // Move the fixture past the browser window as well as the mail cooldown.
    sqlx::query("UPDATE audit_rate_clock SET instant=instant+interval '1 minute'")
        .execute(&db.pool)
        .await?;
    browser.request(RESET_PRIMARY).await?;
    browser.request(RESET_PRIMARY).await?;
    assert_eq!(
        queued_reset_tokens(&db.pool, &key).await?,
        [original.clone(), original.clone()]
    );
    let retry_payload: String = sqlx::query_scalar("SELECT payload::text FROM outbox WHERE id<>$1 AND kind='email.password-reset' AND state='pending'")
        .bind(job).fetch_one(&db.pool).await?;
    let (batch, received) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(registry.batch(&db.pool), accept_reset_message(&listener))
    })
    .await?;
    assert_eq!(batch?, 1);
    let received = received?.replace("=\r\n", "");
    assert!(received.contains(&format!("/en/reset-password/{original}")));
    assert!(received.contains("after it was first requested"));

    let delivered: bool = sqlx::query_scalar(
        "SELECT state='done' FROM outbox WHERE id<>$1 AND kind='email.password-reset'",
    )
    .bind(job)
    .fetch_one(&db.pool)
    .await?;
    assert!(delivered);

    let password = "a long replacement password";
    let digest = oteryn_identity::breach::sha1_hex(password);
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
        .bind(&digest[..5]).execute(&db.pool).await?;
    for (email, expected) in [
        ("other@example.test", reset::Completion::Refused),
        (RESET_PRIMARY, reset::Completion::Completed),
        (RESET_PRIMARY, reset::Completion::Refused),
    ] {
        assert_eq!(
            reset::complete(
                &db.pool,
                reset::Input {
                    email: email.into(),
                    token: original.clone(),
                    password: password.into(),
                    password_confirmation: password.into(),
                }
            )
            .await?,
            expected
        );
    }
    assert!(
        mailer
            .prepare(&serde_json::from_str(&retry_payload)?)
            .await?
            .is_none()
    );
    db.close().await
}

// Accept a single message after the failure loop, including SMTP's final acknowledgement.
async fn accept_reset_message(listener: &tokio::net::TcpListener) -> std::io::Result<String> {
    let (socket, _) = listener.accept().await?;
    let (reader, mut writer) = socket.into_split();
    let mut lines = BufReader::new(reader);
    writer.write_all(b"220 local test SMTP\r\n").await?;
    let mut command = String::new();
    let mut message = String::new();
    loop {
        command.clear();
        if lines.read_line(&mut command).await? == 0 {
            return Err(std::io::Error::other("SMTP connection ended early"));
        }
        let command = command.trim_end();
        if command == "QUIT" {
            writer.write_all(b"221 Bye\r\n").await?;
            return Ok(message);
        }
        if command == "DATA" {
            writer.write_all(b"354 End with dot\r\n").await?;
            loop {
                let mut line = String::new();
                if lines.read_line(&mut line).await? == 0 {
                    return Err(std::io::Error::other("SMTP data ended early"));
                }
                if line == ".\r\n" {
                    break;
                }
                message.push_str(&line);
            }
        }
        writer.write_all(b"250 OK\r\n").await?;
    }
}

#[tokio::test]
async fn forgot_password_replaces_link_after_delivery_exhausts_retries()
-> Result<(), Box<dyn std::error::Error>> {
    reset_after_smtp_rejections(false).await
}

#[tokio::test]
async fn forgot_password_keeps_link_after_ambiguous_smtp_delivery_and_later_rejections()
-> Result<(), Box<dyn std::error::Error>> {
    reset_after_smtp_rejections(true).await
}

async fn reset_after_smtp_rejections(
    ambiguous_first_attempt: bool,
) -> Result<(), Box<dyn std::error::Error>> {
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
            if ambiguous_first_attempt && attempt == 1 {
                smtp_accept_data_without_reply(&mut socket).await?;
            } else {
                socket.write_all(b"421 Service unavailable\r\n").await?;
            }
            Ok::<_, std::io::Error>(())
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
    if ambiguous_first_attempt {
        assert_eq!(
            queued_reset_tokens(&db.pool, &key).await?,
            std::slice::from_ref(&original)
        );
        let payload: String = sqlx::query_scalar("SELECT payload::text FROM outbox WHERE id=$1")
            .bind(job)
            .fetch_one(&db.pool)
            .await?;
        assert!(
            mailer
                .prepare(&serde_json::from_str(&payload)?)
                .await?
                .is_some()
        );
        use oteryn_identity::reset::Completion;
        assert_reset_completions(
            &db.pool,
            &[
                (RESET_PRIMARY, "malformed", Completion::Refused),
                (RESET_PRIMARY, &original, Completion::Completed),
                (RESET_PRIMARY, &original, Completion::Refused),
            ],
        )
        .await?;
        return db.close().await;
    }
    assert_replacement_is_single_use(&db.pool, &key, &original, RESET_PRIMARY).await?;
    let old_payload: String = sqlx::query_scalar("SELECT payload::text FROM outbox WHERE id=$1")
        .bind(job)
        .fetch_one(&db.pool)
        .await?;
    assert!(
        mailer
            .prepare(&serde_json::from_str(&old_payload)?)
            .await?
            .is_none()
    );
    db.close().await
}

async fn smtp_accept_data_without_reply(socket: &mut tokio::net::TcpStream) -> std::io::Result<()> {
    let mut socket = BufReader::new(socket);
    socket.write_all(b"220 smtp.example.test ready\r\n").await?;
    let mut line = String::new();
    for (command, response) in [
        ("EHLO ", &b"250 smtp.example.test\r\n"[..]),
        ("MAIL FROM:", &b"250 ok\r\n"[..]),
        ("RCPT TO:", &b"250 ok\r\n"[..]),
        ("DATA", &b"354 end with dot\r\n"[..]),
    ] {
        line.clear();
        socket.read_line(&mut line).await?;
        assert!(line.starts_with(command));
        socket.write_all(response).await?;
    }
    loop {
        line.clear();
        let count = socket.read_line(&mut line).await?;
        assert!(count > 0);
        if line == ".\r\n" {
            break;
        }
    }
    // The server has the complete message, and closes before its final 250.
    Ok(())
}

#[tokio::test]
async fn forgot_password_redelivers_live_proof_once_after_uncertain_delivery()
-> Result<(), Box<dyn std::error::Error>> {
    for (legacy, error) in [
        (true, "reset delivery unavailable"),
        (false, "lease expired"),
    ] {
        let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
        resend_account(&db.pool).await?;
        let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
        let browser = ForgotBrowser::open(&db.pool, key.clone()).await?;
        browser.request(RESET_PRIMARY).await?;
        let original = queued_reset_tokens(&db.pool, &key)
            .await?
            .pop()
            .ok_or("missing reset")?;
        let claims = oteryn_db::outbox::claim(&db.pool, 1, 60).await?;
        let [job] = claims.as_slice() else {
            return Err("expected one live claim".into());
        };
        if legacy {
            sqlx::query("UPDATE outbox SET mail_reset_issued_at=NULL WHERE id=$1")
                .bind(job.id)
                .execute(&db.pool)
                .await?;
            assert!(oteryn_db::outbox::finish(&db.pool, job, Some(error), true).await?);
        } else {
            sqlx::query("UPDATE outbox SET attempts=max_attempts,leased_until=clock_timestamp() WHERE id=$1")
                .bind(job.id).execute(&db.pool).await?;
            assert!(oteryn_db::outbox::claim(&db.pool, 1, 60).await?.is_empty());
        }
        browser.request(RESET_PRIMARY).await?;
        assert_eq!(
            queued_reset_tokens(&db.pool, &key).await?,
            [original.clone(), original.clone()]
        );
        let retry = oteryn_db::outbox::claim(&db.pool, 1, 60).await?;
        let [retry] = retry.as_slice() else {
            return Err("expected one retry claim".into());
        };
        assert_ne!(retry.id, job.id);
        assert!(!oteryn_db::outbox::finish(&db.pool, job, None, false).await?);
        assert!(oteryn_db::outbox::finish(&db.pool, retry, Some(error), true).await?);
        browser.request(RESET_PRIMARY).await?;
        assert_eq!(
            queued_reset_tokens(&db.pool, &key).await?,
            [original.clone(), original.clone()]
        );
        db.close().await?;
    }
    Ok(())
}
