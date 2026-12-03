use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
};
use sha2::{Digest, Sha256};
use std::error::Error as StdError;
use std::sync::Arc;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn StdError + Send + Sync>>;

// A single RGB pixel in a PNG container.
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0,
    0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 0, 0, 3, 1,
    1, 0, 201, 254, 146, 239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

#[tokio::test]
async fn postgres_screenshot_message_binding() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("screenshots_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = format!("SET search_path TO {schema}");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(path))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;

    let result = assert_message_binding(&pool).await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

async fn assert_message_binding(pool: &PgPool) -> TestResult {
    use oteryn_notify::{Notifications, Unsubscribe};

    oteryn_db::migrate(pool).await?;
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale)
         VALUES('owner@example.test','test-only','active','en') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let tickets = Tickets {
        pool: pool.clone(),
        notifications: Arc::new(Notifications {
            pool: pool.clone(),
            accounts: Arc::new(oteryn_notify::DenyAccounts),
            unsubscribe: Unsubscribe::new(
                vec![7; 32],
                "https://portal.example.test/unsubscribe".into(),
            )?,
        }),
        enabled: true,
        open_limit: 10,
    };
    let first = tickets
        .create(owner, Uuid::now_v7(), "technical", "One", "First message")
        .await?;
    let second = tickets
        .create(owner, Uuid::now_v7(), "technical", "Two", "Second message")
        .await?;
    let message = |ticket| {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM ticket_messages WHERE ticket_id=$1")
            .bind(ticket)
            .fetch_one(pool)
    };
    let first_message = message(first.id).await?;
    let second_message = message(second.id).await?;
    let internal: Uuid = sqlx::query_scalar(
        "INSERT INTO ticket_messages(ticket_id,author_account_id,author_kind,internal,body)
         VALUES($1,$2,'staff',true,'Internal message') RETURNING id",
    )
    .bind(first.id)
    .bind(owner)
    .fetch_one(pool)
    .await?;
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    let csrf = "a".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions
            (id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
         SELECT $1,id,$3,'test',now()+interval '1 hour',now()+interval '1 day',native_security_generation
         FROM accounts WHERE id=$2",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(owner)
    .bind(&csrf)
    .execute(pool)
    .await?;
    let cookie = format!("{}={token}", session::COOKIE_NAME);
    let app = super::super::tickets::router(tickets, "https://portal.example.test");
    let request_key = Uuid::now_v7();
    let submit = |message: Uuid, bytes: &[u8]| {
        let mut body = format!(
            concat!(
                "--form\r\nContent-Disposition: form-data; name=\"_csrf\"\r\n\r\n{}\r\n",
                "--form\r\nContent-Disposition: form-data; name=\"request_key\"\r\n\r\n{}\r\n",
                "--form\r\nContent-Disposition: form-data; name=\"message_id\"\r\n\r\n{}\r\n",
                "--form\r\nContent-Disposition: form-data; name=\"image\"; filename=\"screen.png\"\r\n\r\n",
            ),
            csrf, request_key, message
        )
        .into_bytes();
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n--form--\r\n");
        Request::post(format!("/en/support/tickets/{}/attachments", first.id))
            .extension(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                40000,
            ))))
            .header("cookie", &cookie)
            .header("origin", "https://portal.example.test")
            .header("content-type", "multipart/form-data; boundary=form")
            .body(Body::from(body))
    };
    let attachment_count =
        || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM ticket_screenshots").fetch_one(pool);

    for (target, bytes, expected) in [
        (second_message, PNG, StatusCode::NOT_FOUND),
        (
            first_message,
            b"malformed".as_slice(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            first_message,
            &vec![0; 8 * 1024 * 1024 + 1],
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (internal, PNG, StatusCode::NOT_FOUND),
    ] {
        let actual = app.clone().oneshot(submit(target, bytes)?).await?.status();
        if actual != expected {
            return Err(
                format!("message-scoped upload returned {actual}, expected {expected}").into(),
            );
        }
        assert_eq!(attachment_count().await?, 0);
    }

    let changed = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT updated_at > created_at FROM ticket_messages WHERE id=$1",
        )
        .bind(first_message)
        .fetch_one(pool)
    };
    sqlx::query(
        "ALTER TABLE ticket_screenshots ADD CONSTRAINT fixture_reject_upload CHECK (false)",
    )
    .execute(pool)
    .await?;
    assert_eq!(
        app.clone()
            .oneshot(submit(first_message, PNG)?)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(!changed().await?);
    assert_eq!(attachment_count().await?, 0);
    sqlx::query("ALTER TABLE ticket_screenshots DROP CONSTRAINT fixture_reject_upload")
        .execute(pool)
        .await?;

    assert_eq!(
        app.clone()
            .oneshot(submit(first_message, PNG)?)
            .await?
            .status(),
        StatusCode::FOUND
    );
    assert!(changed().await?);
    let id: Uuid = sqlx::query_scalar(
        "SELECT id FROM ticket_screenshots WHERE ticket_id=$1 AND message_id=$2",
    )
    .bind(first.id)
    .bind(first_message)
    .fetch_one(pool)
    .await?;
    let fetch = |ticket: Uuid, attachment: Uuid, message: Option<Uuid>| {
        let query = message.map_or_else(String::new, |message| format!("?message_id={message}"));
        Request::get(format!(
            "/en/support/tickets/{ticket}/attachments/{attachment}{query}"
        ))
        .header("cookie", &cookie)
        .body(Body::empty())
    };
    let response = app
        .clone()
        .oneshot(fetch(first.id, id, Some(first_message))?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let normalized = media::process("screen.png", PNG).map_err(|error| error.to_string())?;
    assert_eq!(
        to_bytes(response.into_body(), 1024).await?.as_ref(),
        normalized.content
    );
    for (ticket, message) in [
        (second.id, second_message),
        (first.id, second_message),
        (first.id, internal),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(fetch(ticket, id, Some(message))?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    let internal_attachment: Uuid = sqlx::query_scalar(
        "INSERT INTO ticket_screenshots(ticket_id,message_id,uploader_id,request_key,mime_type,content)
         VALUES($1,$2,$3,$4,'image/png',$5) RETURNING id",
    )
    .bind(first.id)
    .bind(internal)
    .bind(owner)
    .bind(Uuid::now_v7())
    .bind(&normalized.content)
    .fetch_one(pool)
    .await?;
    assert_eq!(ids(pool, owner, false, first.id).await?, vec![id]);
    for message in [None, Some(internal)] {
        assert_eq!(
            app.clone()
                .oneshot(fetch(first.id, internal_attachment, message)?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    sqlx::query(
        "UPDATE tickets SET status='closed',closed_at=now()-interval '181 days' WHERE id=$1",
    )
    .bind(first.id)
    .execute(pool)
    .await?;
    use oteryn_db::outbox::Cleanup;
    super::super::tickets::Retention { pool: pool.clone() }
        .clean()
        .await?;
    assert_eq!(attachment_count().await?, 0);
    Ok(())
}
