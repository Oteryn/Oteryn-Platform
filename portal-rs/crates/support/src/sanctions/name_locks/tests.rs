use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{HeaderValue, header},
};
use oteryn_internal_api::guard::{Binding, Identity, VerifiedClient};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../../../docs/contracts/fixtures/character-name-lock-stream-v1/",
            $name
        ))
    };
}
const FIRST: &[u8] = fixture!("request-first.json");
const NEXT: &[u8] = fixture!("request-next.json");
const EMPTY: &[u8] = fixture!("page-empty.json");
const PAGE: &[u8] = fixture!("page.json");
const READER: &str = "name-lock-stream.game.example.invalid";
const OTHER: &str = "sanction-stream.game.example.invalid";

fn json(bytes: &[u8]) -> TestResult<serde_json::Value> {
    Ok(serde_json::from_slice(bytes)?)
}

fn app(pool: PgPool, enabled: bool) -> TestResult<Router> {
    let bind = |san: &str, group: &str| -> TestResult<Binding> {
        Ok(Binding {
            identity: Identity::dns_san(san)?,
            group: group.into(),
        })
    };
    let identities = IdentityMap::new(vec![
        bind(READER, GROUP)?,
        bind(OTHER, "support-sanction-export")?,
    ])?;
    Ok(router(pool, enabled, Arc::new(identities)))
}

fn lazy_pool() -> TestResult<PgPool> {
    Ok(PgPoolOptions::new().connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")?)
}

async fn send(app: &Router, peer: Option<&str>, body: &[u8]) -> TestResult<(StatusCode, Vec<u8>)> {
    let mut request = Request::builder()
        .method("POST")
        .uri(PATH)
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

fn request(after: Option<&str>, limit: i64) -> TestResult<Vec<u8>> {
    Ok(serde_json::to_vec(&serde_json::json!({
        "schema": "oteryn.character_name_lock_stream_request.v1",
        "after": after,
        "limit": limit,
    }))?)
}

#[test]
fn published_requests_are_read() -> TestResult {
    let decode = |bytes: &[u8]| -> TestResult<Page> {
        let value = canonical::decode(bytes, 512, 4).map_err(|_| "canonical")?;
        Ok(Page::decode(&value)?)
    };
    assert_eq!(
        decode(FIRST)?,
        Page {
            after: None,
            limit: 200
        }
    );
    assert_eq!(
        decode(NEXT)?,
        Page {
            after: Some("n:42".into()),
            limit: 200
        }
    );
    Ok(())
}

#[test]
fn pages_have_the_published_shape() -> TestResult {
    assert_eq!(encode_page(&[])?, EMPTY.trim_ascii_end());
    let revision = |character: u128, stream: u128, number, state: &str, expires_at_ms| Revision {
        publication_id: Uuid::from_u128(stream),
        character_id: Uuid::from_u128(0x01900000_0000_7000_8000_000000000000 + character),
        stream_id: Uuid::from_u128(0x01900000_0000_7000_8000_000000000000 + stream),
        decision_revision: number,
        state: state.into(),
        reason_code: 9,
        expires_at_ms,
    };
    let mut page = json(&encode_page(&[
        revision(2, 0xa1, 1, "ACTIVE", None),
        revision(3, 0xa2, 4, "LIFTED", Some(1_893_456_000_000)),
    ])?)?;
    assert_eq!(
        page["next_cursor"],
        "n:00000000-0000-0000-0000-0000000000a2"
    );
    page["next_cursor"] = "n:42".into();
    assert_eq!(page, json(PAGE)?);
    let full: Vec<_> = (0..500)
        .map(|n| revision(u128::MAX >> 90, n, i64::MAX, "LIFTED", Some(i64::MAX)))
        .collect();
    assert!(encode_page(&full)?.len() < MAX_PAGE);
    Ok(())
}

#[tokio::test]
async fn only_the_configured_peer_of_the_enabled_route_is_heard() -> TestResult {
    let off = app(lazy_pool()?, false)?;
    assert_eq!(
        send(&off, Some(READER), FIRST).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let on = app(lazy_pool()?, true)?;
    for peer in [None, Some(OTHER), Some("unknown.example.invalid")] {
        assert_eq!(
            send(&on, peer, FIRST).await?.0,
            StatusCode::UNAUTHORIZED,
            "{peer:?}"
        );
    }
    let unconfigured = router(lazy_pool()?, true, Arc::new(IdentityMap::default()));
    assert_ne!(
        send(&unconfigured, Some(READER), FIRST).await?.0,
        StatusCode::OK
    );
    Ok(())
}

#[tokio::test]
async fn malformed_requests_are_refused() -> TestResult {
    let app = app(lazy_pool()?, true)?;
    let long = "x".repeat(257);
    let mut bodies = vec![
        request(None, 0)?,
        request(None, 501)?,
        request(Some(""), 1)?,
        request(Some("n: 42"), 1)?,
        request(Some("n:\u{17c}"), 1)?,
        request(Some(&long), 1)?,
        b"{}".to_vec(),
        b"[]".to_vec(),
    ];
    for (member, value) in [
        ("schema", "oteryn.sanction_stream_request.v1".into()),
        ("extra", serde_json::Value::Null),
        ("limit", "200".into()),
        ("after", 42.into()),
    ] {
        let mut body = json(FIRST)?;
        body[member] = value;
        bodies.push(serde_json::to_vec(&body)?);
    }
    for body in bodies {
        assert_eq!(
            send(&app, Some(READER), &body).await?.0,
            StatusCode::BAD_REQUEST,
            "{}",
            String::from_utf8_lossy(&body)
        );
    }
    Ok(())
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
        let schema = format!("name_lock_stream_{}", Uuid::now_v7().simple());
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

    async fn staff(&self) -> TestResult<Uuid> {
        Ok(sqlx::query_scalar(
            "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
             VALUES ('name-lock-stream@example.test',now(),'fixture','active','en') RETURNING id",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// One new permanent lock, at the next position.
    async fn lock(&self, staff: Uuid) -> TestResult<Uuid> {
        let stream = Uuid::now_v7();
        sqlx::query(
            "WITH state AS (
               INSERT INTO character_namelocks(character_id,stream_id,decision_revision,state,reason_code)
               VALUES(uuidv7(),$1,1,'active','OFFENSIVE_NAME') RETURNING character_id)
             SELECT character_id FROM state",
        )
        .bind(stream)
        .fetch_one(&self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO character_name_lock_revisions
               (position,stream_id,character_id,decision_revision,state,reason_code,locked_name,note,decided_by)
             SELECT coalesce((SELECT max(position) FROM character_name_lock_revisions),0)+1,
                    stream_id,character_id,1,'ACTIVE',1,'Private Name','private note',$2
               FROM character_namelocks WHERE stream_id=$1",
        )
        .bind(stream)
        .bind(staff)
        .execute(&self.pool)
        .await?;
        Ok(stream)
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        Ok(())
    }
}

/// The streams of a page and its cursor.
fn streams(bytes: &[u8]) -> TestResult<(Vec<String>, Option<String>)> {
    let page = json(bytes)?;
    let items = page["items"].as_array().ok_or("items")?;
    Ok((
        items
            .iter()
            .filter_map(|item| item["sanction_stream_id"].as_str().map(str::to_owned))
            .collect(),
        page["next_cursor"].as_str().map(str::to_owned),
    ))
}

#[tokio::test]
async fn the_game_reads_every_revision_in_order_and_again() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let app = app(db.pool.clone(), true)?;
    let (status, bytes) = send(&app, Some(READER), FIRST).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&bytes)?, json(EMPTY)?);

    let staff = db.staff().await?;
    let mut expected = Vec::new();
    for _ in 0..3 {
        expected.push(db.lock(staff).await?.to_string());
    }
    let mut read = Vec::new();
    let mut after = None;
    loop {
        let (status, bytes) = send(&app, Some(READER), &request(after.as_deref(), 2)?).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !String::from_utf8_lossy(&bytes)
                .to_lowercase()
                .contains("private")
        );
        let (items, next) = streams(&bytes)?;
        if items.is_empty() {
            assert_eq!(next, None);
            break;
        }
        assert!(items.len() <= 2);
        read.extend(items);
        after = next;
    }
    assert_eq!(read, expected);
    // The same cursor continues with what came later; a repeat changes nothing.
    let later = db.lock(staff).await?.to_string();
    for _ in 0..2 {
        let (_, bytes) = send(&app, Some(READER), &request(after.as_deref(), 500)?).await?;
        assert_eq!(streams(&bytes)?.0, [later.clone()]);
    }
    let (_, bytes) = send(&app, Some(READER), FIRST).await?;
    assert_eq!(streams(&bytes)?.0.len(), 4);
    db.close().await
}

#[tokio::test]
async fn a_cursor_this_journal_never_gave_is_gone() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let app = app(db.pool.clone(), true)?;
    db.lock(db.staff().await?).await?;
    let (_, bytes) = send(&app, Some(READER), FIRST).await?;
    let known = streams(&bytes)?.1.ok_or("cursor")?;
    let lost = format!("n:{}", Uuid::now_v7());
    for cursor in ["n:42", "v1:1", lost.as_str(), &known.to_uppercase()] {
        assert_eq!(
            send(&app, Some(READER), &request(Some(cursor), 200)?)
                .await?
                .0,
            StatusCode::GONE,
            "{cursor}"
        );
    }
    assert_eq!(
        send(&app, Some(READER), &request(Some(&known), 200)?)
            .await?
            .0,
        StatusCode::OK
    );
    db.close().await
}
