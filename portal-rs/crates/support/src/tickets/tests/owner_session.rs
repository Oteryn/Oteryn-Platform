use super::*;
use axum::{Router, http::Method};
use serde_json::Value;
use std::time::Duration;

const ORIGIN: &str = "https://portal.example.test";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Write {
    Create,
    CreateReplay,
    Draft,
    Reply,
    StatusPost,
    StatusPut,
    Read,
    Upload,
    UploadReplay,
    SanctionAck,
    SanctionAckReplay,
    SanctionAppeal,
    CombinedAck,
    CombinedAppeal,
}

impl Write {
    fn sanction(self) -> bool {
        matches!(
            self,
            Self::SanctionAck
                | Self::SanctionAckReplay
                | Self::SanctionAppeal
                | Self::CombinedAck
                | Self::CombinedAppeal
        )
    }

    fn replay(self) -> bool {
        matches!(
            self,
            Self::CreateReplay | Self::UploadReplay | Self::SanctionAckReplay
        )
    }

    fn request(
        self,
        lang: &str,
        ticket: Uuid,
        reply: Uuid,
        key: Uuid,
        browser: (&str, &str),
    ) -> axum::http::Result<Request<Body>> {
        let (cookie, csrf) = browser;
        let base = format!("/{lang}/support/tickets");
        let sanction = format!("/{lang}/account/sanctions/{ticket}");
        let (path, fields) = match self {
            Self::Create | Self::CreateReplay | Self::Draft => (
                base,
                format!("request_key={key}&category=other&subject=New+ticket&body=Question"),
            ),
            Self::Reply => (
                format!("{base}/{ticket}/reply"),
                "lock_version=1&body=My+reply".into(),
            ),
            Self::StatusPost | Self::StatusPut => (
                format!("{base}/{ticket}/status"),
                "lock_version=1&status=closed".into(),
            ),
            Self::Read => (format!("{base}/{ticket}/read"), format!("reply={reply}")),
            Self::Upload | Self::UploadReplay => {
                (format!("{base}/{ticket}/attachments"), String::new())
            }
            Self::SanctionAck | Self::SanctionAckReplay => {
                (format!("{sanction}/acknowledge"), "version=1".into())
            }
            Self::SanctionAppeal => (
                format!("{sanction}/appeal"),
                "version=1&message=Please+review".into(),
            ),
            Self::CombinedAck => (sanction, "version=1&action=acknowledge".into()),
            Self::CombinedAppeal => (
                sanction,
                "version=1&action=submit&message=Please+review".into(),
            ),
        };
        let request = Request::builder()
            .method(if self == Self::StatusPut {
                Method::PUT
            } else {
                Method::POST
            })
            .uri(path)
            .extension(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                40000,
            ))))
            .header("origin", ORIGIN)
            .header("cookie", cookie);
        if matches!(self, Self::Upload | Self::UploadReplay) {
            let mut body = format!(
                "--form\r\nContent-Disposition: form-data; name=\"_csrf\"\r\n\r\n{csrf}\r\n\
                 --form\r\nContent-Disposition: form-data; name=\"request_key\"\r\n\r\n{key}\r\n\
                 --form\r\nContent-Disposition: form-data; name=\"image\"; filename=\"screen.png\"\r\n\r\n"
            ).into_bytes();
            body.extend_from_slice(SCREENSHOT_PNG);
            body.extend_from_slice(b"\r\n--form--\r\n");
            request
                .header("content-type", "multipart/form-data; boundary=form")
                .body(Body::from(body))
        } else {
            request
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&{fields}")))
        }
    }
}

async fn snapshot(pool: &PgPool) -> Result<Value> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_array(
            (SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM tickets t),
            (SELECT jsonb_agg(to_jsonb(m) ORDER BY id) FROM ticket_messages m),
            (SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM ticket_screenshots s),
            (SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM sanctions s),
            (SELECT jsonb_agg(to_jsonb(a) ORDER BY sanction_id) FROM support_appeal_workflows a)
        )",
    )
    .fetch_one(pool)
    .await?)
}

fn session_token(cookie: &str) -> std::result::Result<&str, &'static str> {
    cookie
        .split_once('=')
        .map(|(_, token)| token)
        .ok_or("missing session token")
}

fn session_hash(cookie: &str) -> std::result::Result<Vec<u8>, &'static str> {
    Ok(Sha256::digest(session_token(cookie)?.as_bytes()).to_vec())
}

async fn assert_browser_write(db: &Database, lang: &str, write: Write) -> TestResult {
    let owner = db.account(lang).await?;
    let other = db.account(lang).await?;
    let tickets = db.tickets(if write == Write::Draft { 1 } else { 10 })?;
    let (resource, reply) = if write.sanction() {
        // Legacy sanction rows may not have an associated workflow.
        let sanction = sqlx::query_scalar(
            "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by)
             VALUES($1,'restriction','active','Fixture sanction',now(),now()+interval '1 day',$2)
             RETURNING id",
        )
        .bind(owner)
        .bind(other)
        .fetch_one(&db.pool)
        .await?;
        (sanction, Uuid::nil())
    } else {
        let ticket = tickets
            .create(
                owner,
                Uuid::now_v7(),
                "other",
                "Existing ticket",
                "Question",
            )
            .await?;
        let reply = sqlx::query_scalar(
            "INSERT INTO ticket_messages(ticket_id,author_account_id,author_kind,body)
             VALUES($1,$2,'staff','Staff reply') RETURNING id",
        )
        .bind(ticket.id)
        .bind(other)
        .fetch_one(&db.pool)
        .await?;
        sqlx::query("UPDATE tickets SET unread_reply=true WHERE id=$1")
            .bind(ticket.id)
            .execute(&db.pool)
            .await?;
        (ticket.id, reply)
    };
    let make_app = || -> Router {
        router(tickets.clone(), ORIGIN).merge(crate::appeals::router(db.pool.clone(), ORIGIN))
    };
    let app = make_app();
    let key = Uuid::now_v7();
    let (cookie, csrf) = db.cookie(owner).await?;
    let (fresh, fresh_csrf) = db.cookie(owner).await?;
    crate::test_staff::recent_password(&db.pool, &fresh).await?;
    let expected = if write.sanction() || write == Write::StatusPut {
        StatusCode::SEE_OTHER
    } else {
        StatusCode::FOUND
    };
    let request =
        |cookie: &str, csrf: &str| write.request(lang, resource, reply, key, (cookie, csrf));

    if !write.sanction() {
        let disabled = router(
            Tickets {
                enabled: false,
                ..tickets.clone()
            },
            ORIGIN,
        );
        assert_eq!(
            disabled.oneshot(request(&cookie, &csrf)?).await?.status(),
            StatusCode::NOT_FOUND
        );
    }
    let initial = snapshot(&db.pool).await?;
    assert_eq!(
        app.clone()
            .oneshot(request(&cookie, &"b".repeat(64))?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    if !matches!(write, Write::Create | Write::CreateReplay | Write::Draft) {
        let (other_cookie, other_csrf) = db.cookie(other).await?;
        assert_eq!(
            app.clone()
                .oneshot(request(&other_cookie, &other_csrf)?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(snapshot(&db.pool).await?, initial);
    if write.replay() {
        assert_eq!(
            app.clone()
                .oneshot(request(&fresh, &fresh_csrf)?)
                .await?
                .status(),
            expected
        );
    }
    if matches!(write, Write::Create | Write::CreateReplay) {
        sqlx::query(
            "UPDATE web_sessions SET data=jsonb_set(
                 data, ARRAY['support.ticket.draft'], jsonb_build_object('request_key', $1::text)
             ) WHERE id_hash IN ($2, $3)",
        )
        .bind(key.to_string())
        .bind(session_hash(&cookie)?)
        .bind(session_hash(&fresh)?)
        .execute(&db.pool)
        .await?;
    }
    let exported_before = export_support_state(&db.pool, &fresh).await?;
    let before = snapshot(&db.pool).await?;
    let mut holder = db.pool.begin().await?;
    let lock = match write {
        Write::Create | Write::CreateReplay | Write::Draft => {
            "SELECT id FROM accounts WHERE id=$1 FOR UPDATE"
        }
        _ if write.sanction() => "SELECT id FROM sanctions WHERE id=$1 FOR UPDATE",
        _ => "SELECT id FROM tickets WHERE id=$1 FOR UPDATE",
    };
    sqlx::query(sqlx::AssertSqlSafe(lock))
        .bind(
            if matches!(write, Write::Create | Write::CreateReplay | Write::Draft) {
                owner
            } else {
                resource
            },
        )
        .execute(&mut *holder)
        .await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pending = tokio::spawn(app.oneshot(request(&cookie, &csrf)?));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&db.pool)
            .await?;
            if blocked {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await??;

    let digest = session_hash(&cookie)?;
    if write == Write::Draft {
        // Advance the account proof while the request waits. The retained
        // row must not be used to save a new draft under stale authority.
        let generation: i64 = sqlx::query_scalar(
            "UPDATE accounts SET native_security_generation=native_security_generation+1
             WHERE id=$1 RETURNING native_security_generation",
        )
        .bind(owner)
        .fetch_one(&mut *holder)
        .await?;
        sqlx::query("UPDATE web_sessions SET authorization_generation=$2 WHERE id_hash=$1")
            .bind(session_hash(&fresh)?)
            .bind(generation)
            .execute(&mut *holder)
            .await?;
    } else {
        let invalidate = match (lang, write) {
            ("pl", _) => "DELETE FROM web_sessions WHERE id_hash=$1",
            (_, Write::StatusPut) => {
                "UPDATE web_sessions SET idle_expires_at=clock_timestamp() WHERE id_hash=$1"
            }
            _ => "UPDATE web_sessions SET absolute_expires_at=clock_timestamp() WHERE id_hash=$1",
        };
        assert_eq!(
            sqlx::query(sqlx::AssertSqlSafe(invalidate))
                .bind(&digest)
                .execute(&db.pool)
                .await?
                .rows_affected(),
            1
        );
    }
    holder.commit().await?;
    let response = tokio::time::timeout(Duration::from_secs(4), pending).await???;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(snapshot(&db.pool).await?, before);
    assert_eq!(
        export_support_state(&db.pool, &fresh).await?,
        exported_before
    );

    if lang == "en" && matches!(write, Write::Create | Write::CreateReplay) {
        let retained: String = sqlx::query_scalar(
            "SELECT data #>> '{support.ticket.draft,request_key}' FROM web_sessions WHERE id_hash=$1",
        )
        .bind(&digest)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(retained, key.to_string());
    }

    // A fresh router and a different exact session can retry the same write.
    let app = make_app();
    let response = app.clone().oneshot(request(&fresh, &fresh_csrf)?).await?;
    assert_eq!(response.status(), expected);
    if matches!(write, Write::Create | Write::CreateReplay) {
        let cleared: bool = sqlx::query_scalar(
            "SELECT NOT (data ? 'support.ticket.draft') FROM web_sessions WHERE id_hash=$1",
        )
        .bind(session_hash(&fresh)?)
        .fetch_one(&db.pool)
        .await?;
        assert!(cleared);
    }
    let detail_path = response.headers()["location"].to_str()?;
    let list_path = if write.sanction() {
        format!("/{lang}/account/sanctions")
    } else {
        format!("/{lang}/support/tickets")
    };
    let list = browser_page(&app, &fresh, &list_path).await?;
    let detail = browser_page(&app, &fresh, detail_path).await?;
    if write == Write::Draft {
        assert!(detail.contains("New ticket"));
    } else {
        assert!(list.contains(detail_path));
    }
    match write {
        Write::Reply => assert!(detail.contains("My reply")),
        Write::Read => assert!(!detail.contains("name=\"reply\"")),
        Write::Upload | Write::UploadReplay => {
            let attachment_path = format!("{detail_path}/attachments/");
            assert!(detail.contains(&attachment_path));
            let id: Uuid =
                sqlx::query_scalar("SELECT id FROM ticket_screenshots WHERE request_key=$1")
                    .bind(key)
                    .fetch_one(&db.pool)
                    .await?;
            let screenshot = app
                .clone()
                .oneshot(
                    Request::get(format!("{attachment_path}{id}"))
                        .header("cookie", &fresh)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(screenshot.status(), StatusCode::OK);
            assert_eq!(screenshot.headers()["content-type"], "image/png");
        }
        Write::SanctionAppeal | Write::CombinedAppeal => assert!(detail.contains("Please review")),
        Write::SanctionAck | Write::SanctionAckReplay | Write::CombinedAck => {
            assert!(!detail.contains("value=\"acknowledge\""));
        }
        _ => {}
    }
    let after = snapshot(&db.pool).await?;
    let exported_after = export_support_state(&db.pool, &fresh).await?;
    if write == Write::Draft || write.replay() {
        assert_eq!(exported_after, exported_before);
    } else {
        assert_ne!(exported_after, exported_before);
    }
    if write == Write::Draft {
        assert_eq!(after, before);
        let draft: Option<Value> = sqlx::query_scalar(
            "SELECT data->'support.ticket.draft' FROM web_sessions WHERE id_hash=$1",
        )
        .bind(&digest)
        .fetch_one(&db.pool)
        .await?;
        assert!(draft.is_none());
        let draft: Value = sqlx::query_scalar(
            "SELECT data->'support.ticket.draft' FROM web_sessions WHERE id_hash=$1",
        )
        .bind(session_hash(&fresh)?)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(draft["request_key"], key.to_string());
    } else if write.replay() {
        assert_eq!(after, before);
    } else {
        assert_ne!(after, before);
        assert_success(&db.pool, resource, key, write).await?;
    }
    Ok(())
}

async fn browser_page(
    app: &Router,
    cookie: &str,
    path: &str,
) -> std::result::Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("cookie", cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 65536).await?.to_vec(),
    )?)
}

async fn export_support_state(
    pool: &PgPool,
    cookie: &str,
) -> std::result::Result<[Value; 5], Box<dyn std::error::Error + Send + Sync>> {
    let config = oteryn_identity::export::ExportConfig { enabled: true };
    let token = session_token(cookie)?;
    let body = oteryn_identity::export::stream_download(pool, &config, token)
        .await
        .map_err(|status| format!("account export returned {status}"))?;
    let records: Value = serde_json::from_slice(&to_bytes(body, 2 * 1024 * 1024).await?)?;
    Ok([
        "tickets",
        "ticket_messages",
        "ticket_screenshots",
        "sanctions",
        "support_appeal_workflows",
    ]
    .map(|key| records[key].clone()))
}

async fn assert_success(pool: &PgPool, resource: Uuid, key: Uuid, write: Write) -> TestResult {
    let durable = match write {
        Write::Create => {
            "SELECT EXISTS(SELECT 1 FROM tickets t JOIN ticket_messages m ON m.ticket_id=t.id
            WHERE t.request_key=$1 AND t.subject='New ticket' AND m.body='Question')"
        }
        Write::Reply => {
            "SELECT EXISTS(SELECT 1 FROM tickets t JOIN ticket_messages m ON m.ticket_id=t.id
            WHERE t.id=$1 AND t.status='waiting_staff' AND t.lock_version=2 AND m.body='My reply')"
        }
        Write::StatusPost | Write::StatusPut => {
            "SELECT EXISTS(SELECT 1 FROM tickets WHERE id=$1 AND status='closed' AND lock_version=2)"
        }
        Write::Read => "SELECT EXISTS(SELECT 1 FROM tickets WHERE id=$1 AND NOT unread_reply)",
        Write::Upload => {
            "SELECT EXISTS(SELECT 1 FROM ticket_screenshots WHERE request_key=$1 AND octet_length(content)>0)"
        }
        Write::SanctionAck | Write::CombinedAck => {
            "SELECT EXISTS(SELECT 1 FROM support_appeal_workflows
            WHERE sanction_id=$1 AND acknowledged AND version=2)"
        }
        Write::SanctionAppeal | Write::CombinedAppeal => {
            "SELECT EXISTS(SELECT 1 FROM support_appeal_workflows
            WHERE sanction_id=$1 AND status='requested' AND message='Please review' AND version=2)"
        }
        Write::Draft | Write::CreateReplay | Write::UploadReplay | Write::SanctionAckReplay => {
            unreachable!()
        }
    };
    assert!(
        sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(durable))
            .bind(if matches!(write, Write::Create | Write::Upload) {
                key
            } else {
                resource
            })
            .fetch_one(pool)
            .await?
    );
    Ok(())
}

async fn assert_write(write: Write) -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let result = async {
        for lang in ["pl", "en"] {
            assert_browser_write(&db, lang, write).await?;
        }
        Ok(())
    }
    .await;
    db.finish().await?;
    result
}

macro_rules! postgres_owner_write {
    ($test:ident, $write:expr) => {
        #[tokio::test]
        async fn $test() -> TestResult {
            assert_write($write).await
        }
    };
}

postgres_owner_write!(postgres_owner_session_ticket_create, Write::Create);
postgres_owner_write!(
    postgres_owner_session_ticket_create_replay,
    Write::CreateReplay
);
postgres_owner_write!(postgres_owner_session_ticket_draft, Write::Draft);
postgres_owner_write!(postgres_owner_session_ticket_reply, Write::Reply);
postgres_owner_write!(postgres_owner_session_ticket_status_post, Write::StatusPost);
postgres_owner_write!(postgres_owner_session_ticket_status_put, Write::StatusPut);
postgres_owner_write!(postgres_owner_session_ticket_read, Write::Read);
postgres_owner_write!(postgres_owner_session_ticket_upload, Write::Upload);
postgres_owner_write!(
    postgres_owner_session_ticket_upload_replay,
    Write::UploadReplay
);
postgres_owner_write!(postgres_owner_session_sanction_ack, Write::SanctionAck);
postgres_owner_write!(
    postgres_owner_session_sanction_appeal,
    Write::SanctionAppeal
);
postgres_owner_write!(
    postgres_owner_session_sanction_combined_ack,
    Write::CombinedAck
);
postgres_owner_write!(
    postgres_owner_session_sanction_combined_appeal,
    Write::CombinedAppeal
);

postgres_owner_write!(
    postgres_owner_session_sanction_ack_replay,
    Write::SanctionAckReplay
);

#[test]
fn owner_navigation_respects_ticket_flag() {
    let enabled = std::env::var("OTERYN_SUPPORT_TICKETS").as_deref() == Ok("true");
    let mut registry = oteryn_ui::Registry::default();
    crate::navigation::register(&mut registry);
    for lang in ["pl", "en"] {
        let chrome = registry.chrome(
            lang,
            &format!("/{lang}/"),
            oteryn_ui::Account::SignedIn {
                csrf: "fixture".into(),
                passkeys_eligible: false,
            },
        );
        assert_eq!(chrome.link("tickets").is_some(), enabled);
        assert!(chrome.link("sanctions").is_some());
    }
}
