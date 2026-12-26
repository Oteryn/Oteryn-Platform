use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{HeaderValue, StatusCode, header},
};
use oteryn_admin::ip_bans::Address;
use oteryn_internal_api::guard::{Binding, Identity, VerifiedClient};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../../../docs/contracts/fixtures/game-enforcement-wire-v2/",
            $name
        ))
    };
}
const STREAM_FIRST: &[u8] = fixture!("stream-request-first.json");
const STREAM_NEXT: &[u8] = fixture!("stream-request-next.json");
const STREAM_PAGE: &[u8] = fixture!("stream-page.json");
const STREAM_EMPTY: &[u8] = fixture!("stream-empty.json");
const READ: &[u8] = fixture!("read-request.json");
const RECONCILE: &[u8] = fixture!("reconcile-request.json");
const RECONCILE_PAGE: &[u8] = fixture!("reconcile-page.json");
const APPLIED: &[u8] = fixture!("result-applied.json");
const PENDING_EXPIRY: &[u8] = fixture!("result-pending-expiry.json");
const EXPIRED: &[u8] = fixture!("result-expired.json");
const ACK: &[u8] = fixture!("result-ack.json");
const COMMANDS: [&[u8]; 5] = [
    fixture!("command-apply-ipv4.json"),
    fixture!("command-apply-ipv6.json"),
    fixture!("command-replace.json"),
    fixture!("command-revoke.json"),
    fixture!("command-expire.json"),
];

const READER: &str = "ip-ban-reader.game.example.invalid";
const RESULTS: &str = "ip-ban-results.game.example.invalid";
const V1_READER: &str = "enforcement-reader.game.example.invalid";

fn bind(san: &str, group: &str) -> TestResult<Binding> {
    Ok(Binding {
        identity: Identity::dns_san(san)?,
        group: group.into(),
    })
}

fn app(pool: PgPool, enabled: bool) -> TestResult<Router> {
    let identities = IdentityMap::new(vec![
        bind(READER, READER_GROUP)?,
        bind(RESULTS, RESULTS_GROUP)?,
        bind(V1_READER, enforcement::READER_GROUP)?,
    ])?;
    Ok(router(pool, enabled, Arc::new(identities)))
}

fn lazy_pool() -> TestResult<PgPool> {
    Ok(PgPoolOptions::new().connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")?)
}

async fn send(
    app: &Router,
    peer: Option<&str>,
    path: &str,
    body: &[u8],
) -> TestResult<(StatusCode, Vec<u8>)> {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_vec()))?;
    if let Some(san) = peer {
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(
                Identity::dns_san(san)?,
            ));
    }
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL),
        Some(&HeaderValue::from_static("no-store, private"))
    );
    let bytes = to_bytes(response.into_body(), MAX_PAGE + 1).await?.to_vec();
    if status != StatusCode::OK {
        assert!(bytes.is_empty(), "a refusal has no body");
    }
    Ok((status, bytes))
}

const ROUTES: [(&str, &str, &[u8]); 4] = [
    (READER, STREAM_PATH, STREAM_FIRST),
    (READER, COMMAND_PATH, READ),
    (READER, RECONCILE_PATH, RECONCILE),
    (RESULTS, RESULTS_PATH, APPLIED),
];

#[tokio::test]
async fn only_the_configured_peer_of_an_enabled_route_is_heard() -> TestResult {
    let off = app(lazy_pool()?, false)?;
    let on = app(lazy_pool()?, true)?;
    for (peer, path, body) in ROUTES {
        assert_eq!(
            send(&off, Some(peer), path, body).await?.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "{path}"
        );
        let other = if peer == READER { RESULTS } else { READER };
        for wrong in [
            None,
            Some(other),
            Some(V1_READER),
            Some("other.example.invalid"),
        ] {
            assert_eq!(
                send(&on, wrong, path, body).await?.0,
                StatusCode::UNAUTHORIZED,
                "{path} {wrong:?}"
            );
        }
    }
    // Without its own identities the enabled feature still refuses everyone.
    let unconfigured = router(
        lazy_pool()?,
        true,
        Arc::new(IdentityMap::new(vec![bind(
            V1_READER,
            enforcement::READER_GROUP,
        )?])?),
    );
    for (peer, path, body) in ROUTES {
        assert_ne!(
            send(&unconfigured, Some(peer), path, body).await?.0,
            StatusCode::OK
        );
    }
    Ok(())
}

#[tokio::test]
async fn published_invalid_messages_are_refused() -> TestResult {
    let app = app(lazy_pool()?, true)?;
    let invalid: [(&str, &str, &[u8]); 12] = [
        (
            READER,
            STREAM_PATH,
            fixture!("invalid/stream-request-v1-schema.json"),
        ),
        (
            READER,
            STREAM_PATH,
            fixture!("invalid/stream-request-v1-cursor.json"),
        ),
        (
            READER,
            STREAM_PATH,
            fixture!("invalid/stream-request-limit-zero.json"),
        ),
        (
            READER,
            STREAM_PATH,
            fixture!("invalid/stream-request-extra-member.json"),
        ),
        (
            READER,
            COMMAND_PATH,
            fixture!("invalid/read-request-not-uuid7.json"),
        ),
        (
            READER,
            RECONCILE_PATH,
            fixture!("invalid/reconcile-request-limit-501.json"),
        ),
        (
            RESULTS,
            RESULTS_PATH,
            fixture!("invalid/result-online-applied.json"),
        ),
        (
            RESULTS,
            RESULTS_PATH,
            fixture!("invalid/result-v1-capability.json"),
        ),
        (
            RESULTS,
            RESULTS_PATH,
            fixture!("invalid/result-target-code.json"),
        ),
        (
            RESULTS,
            RESULTS_PATH,
            fixture!("invalid/result-applied-without-end.json"),
        ),
        (
            RESULTS,
            RESULTS_PATH,
            fixture!("invalid/result-with-space.json"),
        ),
        (
            RESULTS,
            RESULTS_PATH,
            fixture!("invalid/result-member-order.json"),
        ),
    ];
    for (peer, path, body) in invalid {
        assert_eq!(
            send(&app, Some(peer), path, body).await?.0,
            StatusCode::BAD_REQUEST,
            "{path} {}",
            String::from_utf8_lossy(body)
        );
    }
    Ok(())
}

#[test]
fn published_commands_have_canonical_addresses_only_when_valid() -> TestResult {
    let address = |bytes: &[u8]| -> TestResult<bool> {
        let command: serde_json::Value = serde_json::from_slice(bytes)?;
        Ok(command["source_address"]
            .as_str()
            .is_some_and(|raw| Address::canonical(raw).is_some()))
    };
    for bytes in COMMANDS {
        assert!(address(bytes)?);
    }
    let invalid: [&[u8]; 5] = [
        fixture!("invalid/command-range.json"),
        fixture!("invalid/command-ipv4-mapped.json"),
        fixture!("invalid/command-ipv6-not-canonical.json"),
        fixture!("invalid/command-ipv6-zone.json"),
        fixture!("invalid/command-v1-target.json"),
    ];
    for bytes in invalid {
        assert!(!address(bytes)?);
    }
    Ok(())
}

#[test]
fn cursors_are_canonical() {
    assert_eq!(
        Cursor::parse("v2:1:5"),
        Some(Cursor {
            epoch: 1,
            position: 5
        })
    );
    assert!(Cursor::parse("v2:9223372036854775807:9223372036854775807").is_some());
    for raw in [
        "",
        "v1:5",
        "v2:5",
        "v2:0:5",
        "v2:1:0",
        "v2:1:-1",
        "v2:01:5",
        "v2:1:+5",
        "v2:1:5:6",
        "v2: 1:5",
        "v2:1:9223372036854775808",
    ] {
        assert_eq!(Cursor::parse(raw), None, "{raw}");
    }
}

struct Database {
    _guard: oteryn_db::test_support::GlobalLockGuard,
    root: PgPool,
    pool: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> TestResult<Option<Self>> {
        let (Ok(url), Some(guard)) = (
            std::env::var("PORTAL_TEST_DATABASE_URL"),
            oteryn_db::test_support::global_lock_guard().await?,
        ) else {
            eprintln!("SKIPPED: PORTAL_TEST_DATABASE_URL is not set");
            return Ok(None);
        };
        let root = PgPool::connect(&url).await?;
        let schema = format!("ip_ban_wire_{}", Uuid::now_v7().simple());
        oteryn_db::test_support::create_fixture_schema(&root, &schema).await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            _guard: guard,
            root,
            pool,
            schema,
        }))
    }

    /// The journal behind `stream-page.json`.
    async fn publish(&self) -> TestResult {
        let staff: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
             VALUES ('ip-ban-wire@example.test',now(),'fixture','active','en') RETURNING id",
        )
        .fetch_one(&self.pool)
        .await?;
        for (position, bytes) in (1_i64..).zip(COMMANDS) {
            let command: serde_json::Value = serde_json::from_slice(bytes)?;
            let member = |name: &str| command[name].as_str().unwrap_or_default().to_owned();
            sqlx::query(
                "INSERT INTO ip_bans
                   (sanction_stream_id,source_address,state,decision_revision,policy_revision,
                    effective_at_ms,expires_at_ms,reason_code,note,decided_by,decided_at_ms,audit_ref)
                 VALUES($1::uuid,$2,'REVOKED',1,1,1,2,1,'fixture',$3,1,$4::uuid)
                 ON CONFLICT DO NOTHING",
            )
            .bind(member("sanction_stream_id"))
            .bind(member("source_address"))
            .bind(staff)
            .bind(member("audit_ref"))
            .execute(&self.pool)
            .await?;
            sqlx::query(
                "INSERT INTO ip_ban_commands
                   (position,operation_id,sanction_stream_id,decision_revision,intent,command,command_digest)
                 VALUES($1,$2::uuid,$3::uuid,$4,$5,$6,$7)",
            )
            .bind(position)
            .bind(member("operation_id"))
            .bind(member("sanction_stream_id"))
            .bind(command["decision_revision"].as_i64())
            .bind(member("intent"))
            .bind(bytes)
            .bind(digest(bytes))
            .execute(&self.pool)
            .await?;
        }
        sqlx::query("UPDATE ip_ban_counter SET position=5")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn results(&self) -> TestResult<i64> {
        Ok(sqlx::query_scalar("SELECT count(*) FROM ip_ban_results")
            .fetch_one(&self.pool)
            .await?)
    }

    /// The game announces that it was restored from generation 1 into generation 2.
    async fn restored(&self) -> TestResult {
        let event = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation)
             VALUES($1,'{\"restored_generation\":\"1\"}',lpad('2',20,'0'))",
        )
        .bind(event)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO support_enforcement_restore_events(restore_event_id,restored_generation,new_generation)
             VALUES($1,1,2)",
        )
        .bind(event)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        Ok(())
    }
}

/// Split a page before the one value that depends on the clock.
fn timed(page: &[u8]) -> TestResult<(String, i64)> {
    let page = std::str::from_utf8(page)?;
    let (before, after) = page
        .split_once("\"complete_through_ms\":")
        .ok_or("checkpoint")?;
    Ok((
        before.to_owned(),
        after.strip_suffix("}}").ok_or("page end")?.parse()?,
    ))
}

/// A published message with some text replaced.
fn edited(body: &[u8], from: &str, to: &str) -> TestResult<Vec<u8>> {
    let body = std::str::from_utf8(body)?;
    assert!(body.contains(from), "{from}");
    Ok(body.replace(from, to).into_bytes())
}

#[tokio::test]
async fn the_journal_is_served_as_published() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let app = app(db.pool.clone(), true)?;
    let ask = async |path: &str, body: &[u8]| send(&app, Some(READER), path, body).await;
    let (status, page) = ask(STREAM_PATH, STREAM_FIRST).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(page.starts_with(br#"{"schema":"oteryn.enforcement_command_stream_page.v2","items":[],"next_cursor":null,"checkpoint":{"stream_epoch":1,"through_position":0,"#));
    assert_eq!(ask(COMMAND_PATH, READ).await?.0, StatusCode::NOT_FOUND);

    db.publish().await?;
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint")
            .fetch_one(&db.pool)
            .await?;
    let (status, page) = ask(STREAM_PATH, STREAM_FIRST).await?;
    assert_eq!(status, StatusCode::OK);
    let (before, complete) = timed(&page)?;
    assert_eq!(before, timed(STREAM_PAGE)?.0);
    assert!(complete >= now - 1);
    let (_, page) = ask(STREAM_PATH, STREAM_NEXT).await?;
    assert_eq!(timed(&page)?.0, timed(STREAM_EMPTY)?.0);
    assert_eq!(ask(COMMAND_PATH, READ).await?.1, COMMANDS[0]);

    // Pages follow one another without a gap or a repeat.
    let (_, page) = ask(STREAM_PATH, &edited(STREAM_FIRST, "200", "2")?).await?;
    let page: serde_json::Value = serde_json::from_slice(&page)?;
    assert_eq!(page["next_cursor"], "v2:1:2");
    assert_eq!(page["checkpoint"]["through_position"], 5);
    let rest = edited(STREAM_NEXT, "v2:1:5", "v2:1:2")?;
    let page: serde_json::Value = serde_json::from_slice(&ask(STREAM_PATH, &rest).await?.1)?;
    assert_eq!(page["items"].as_array().map(Vec::len), Some(3));

    for path in [STREAM_PATH, RECONCILE_PATH] {
        let base = if path == STREAM_PATH {
            STREAM_NEXT.to_vec()
        } else {
            edited(RECONCILE, "null", "\"v2:1:5\"")?
        };
        for cursor in ["v2:2:1", "v2:1:6"] {
            let body = edited(&base, "v2:1:5", cursor)?;
            assert_eq!(
                ask(path, &body).await?.0,
                StatusCode::BAD_REQUEST,
                "{cursor}"
            );
        }
    }
    assert_eq!(
        ask(
            STREAM_PATH,
            fixture!("invalid/stream-request-stale-epoch.json")
        )
        .await?
        .0,
        StatusCode::BAD_REQUEST
    );
    db.close().await
}

#[tokio::test]
async fn results_are_stored_once_and_reconciled() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    db.publish().await?;
    let app = app(db.pool.clone(), true)?;
    let report = async |body: &[u8]| send(&app, Some(RESULTS), RESULTS_PATH, body).await;
    for _ in 0..2 {
        assert_eq!(report(APPLIED).await?, (StatusCode::OK, ACK.to_vec()));
        assert_eq!(db.results().await?, 1);
    }
    let first_two = edited(RECONCILE, "200", "2")?;
    assert_eq!(
        send(&app, Some(READER), RECONCILE_PATH, &first_two).await?,
        (StatusCode::OK, RECONCILE_PAGE.to_vec())
    );
    let digest_of_command = digest(COMMANDS[0]);
    for (body, status) in [
        // Another answer under the same revision, and one after the final answer.
        (
            edited(APPLIED, "1700000000500", "1700000000501")?,
            StatusCode::CONFLICT,
        ),
        (
            edited(APPLIED, "\"receipt_revision\":1", "\"receipt_revision\":2")?,
            StatusCode::CONFLICT,
        ),
        (
            edited(APPLIED, &digest_of_command, &"0".repeat(64))?,
            StatusCode::CONFLICT,
        ),
        // Facts that do not answer this command.
        (
            edited(
                APPLIED,
                "\"accepted_decision_revision\":1",
                "\"accepted_decision_revision\":2",
            )?,
            StatusCode::BAD_REQUEST,
        ),
        (
            edited(APPLIED, "000000000701", "000000000702")?,
            StatusCode::BAD_REQUEST,
        ),
        (
            fixture!("invalid/result-pending-for-apply.json").to_vec(),
            StatusCode::BAD_REQUEST,
        ),
        (
            edited(APPLIED, "000000000601", "000000000699")?,
            StatusCode::NOT_FOUND,
        ),
    ] {
        assert_eq!(report(&body).await?.0, status);
    }
    assert_eq!(db.results().await?, 1);
    for body in [
        PENDING_EXPIRY,
        EXPIRED,
        fixture!("result-rejected.json"),
        fixture!("result-replaced.json"),
        fixture!("result-revoked.json"),
    ] {
        assert_eq!(report(body).await?.0, StatusCode::OK);
    }
    assert_eq!(db.results().await?, 6);
    db.close().await
}

#[tokio::test]
async fn a_restore_reopens_results_until_they_are_repeated() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    db.publish().await?;
    let app = app(db.pool.clone(), true)?;
    let report = async |body: &[u8]| send(&app, Some(RESULTS), RESULTS_PATH, body).await;
    assert_eq!(report(APPLIED).await?.0, StatusCode::OK);
    db.restored().await?;
    let one = edited(RECONCILE, "200", "1")?;
    let first = async || -> TestResult<serde_json::Value> {
        let (_, page) = send(&app, Some(READER), RECONCILE_PATH, &one).await?;
        let page: serde_json::Value = serde_json::from_slice(&page)?;
        Ok(page["items"][0].clone())
    };
    let item = first().await?;
    assert_eq!(item["state"], "PENDING");
    assert!(item["result_digest"].is_null() && item["recovery_generation"].is_null());
    // The lost generation is over, even for an exact copy.
    assert_eq!(report(APPLIED).await?.0, StatusCode::CONFLICT);
    let again = edited(
        APPLIED,
        "\"recovery_generation\":1",
        "\"recovery_generation\":2",
    )?;
    for _ in 0..2 {
        assert_eq!(report(&again).await?.0, StatusCode::OK);
    }
    let item = first().await?;
    assert_eq!(item["state"], "APPLIED");
    assert_eq!(item["recovery_generation"], 2);
    assert_eq!(db.results().await?, 2);
    db.close().await
}

#[tokio::test]
async fn two_final_results_at_once_leave_one() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    db.publish().await?;
    let app = app(db.pool.clone(), true)?;
    let other = edited(APPLIED, "1700000000500", "1700000000900")?;
    let (a, b) = tokio::join!(
        send(&app, Some(RESULTS), RESULTS_PATH, APPLIED),
        send(&app, Some(RESULTS), RESULTS_PATH, &other),
    );
    let mut statuses = [a?.0, b?.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    assert_eq!(db.results().await?, 1);
    db.close().await
}
