#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! OTERYN_NATIVE_LOGIN_CHALLENGE_V1, Platform side: counters, 403 envelope,
//! the browser check, signed one-use proofs and the flag-off baseline.
use super::challenge::*;
use super::*;
use axum::{
    Extension,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use std::{
    fmt::Debug,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
};
use tower::ServiceExt;
use tracing::{
    Event,
    field::{Field, Visit},
    instrument::WithSubscriber,
    span::{Attributes, Id, Record},
};
use tracing_subscriber::{
    Layer, Registry,
    layer::{Context, SubscriberExt},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const REDIRECT: &str = "http://127.0.0.1:43210/callback";
const RETURN: &str = "http://127.0.0.1:50123/callback";
const STATE: &str = "Zm9yLXRoZS1uYXRpdmUtbG9naW4tY2hhbGxlbmdlLXRlc3Q";
// SOURCE: RFC 7636 Appendix B, public PKCE S256 test vector.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!(
                "SKIPPED native login challenge PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset"
            );
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("challenge_test_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(6)
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    async fn account(&self) -> Result<(Uuid, String), sqlx::Error> {
        let email = format!("{}@example.test", Uuid::now_v7().simple());
        let id = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,'test-hash','active','en',now()) RETURNING id").bind(&email).fetch_one(&self.pool).await?;
        Ok((id, email))
    }
    async fn scalar(&self, sql: &'static str, id: Uuid) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(sql).bind(id).fetch_one(&self.pool).await
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
fn oauth() -> Config {
    Config {
        enabled: true,
        game_ticket_enabled: true,
        clients: vec![Client {
            client_id: "native-test".into(),
            redirect_uris: vec![REDIRECT.into()],
        }],
    }
}
fn key(byte: u8) -> String {
    URL_SAFE_NO_PAD.encode([byte; 32])
}
fn policy() -> ChallengeConfig {
    let mut config = ChallengeConfig {
        enabled: true,
        ..ChallengeConfig::default()
    };
    assert!(config.set_keys(&format!("k1={}", key(7))));
    config
}
fn source(last: u8) -> IpAddr {
    IpAddr::from([198, 51, 100, last])
}
fn authorization() -> Authorization {
    Authorization {
        response_type: "code".into(),
        client_id: "native-test".into(),
        redirect_uri: REDIRECT.into(),
        scope: "game:ticket".into(),
        state: "random-state-for-test".into(),
        code_challenge: CHALLENGE.into(),
        code_challenge_method: "S256".into(),
    }
}
async fn code(db: &Database, account: Uuid) -> Result<TokenRequest, Error> {
    Ok(TokenRequest {
        grant_type: "authorization_code".into(),
        client_id: "native-test".into(),
        redirect_uri: REDIRECT.into(),
        code_verifier: VERIFIER.into(),
        code: authorize(&db.pool, &oauth(), account, &authorization()).await?,
        ..Default::default()
    })
}
fn form(input: &TokenRequest) -> String {
    let mut f = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in [
        ("grant_type", &input.grant_type),
        ("client_id", &input.client_id),
        ("redirect_uri", &input.redirect_uri),
        ("code_verifier", &input.code_verifier),
        ("code", &input.code),
    ] {
        f.append_pair(k, v);
    }
    if let Some(id) = &input.challenge_id {
        f.append_pair("challenge_id", id);
    }
    if let Some(token) = &input.challenge_token {
        f.append_pair("challenge_token", token);
    }
    f.finish()
}
async fn post_token(
    app: &axum::Router,
    body: String,
) -> Result<(StatusCode, Vec<u8>, String), Box<dyn std::error::Error>> {
    let r = app
        .clone()
        .oneshot(
            Request::post("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body))?,
        )
        .await?;
    let status = r.status();
    let cache = r
        .headers()
        .get("cache-control")
        .map(|v| v.to_str().unwrap_or_default().to_owned())
        .unwrap_or_default();
    Ok((
        status,
        to_bytes(r.into_body(), 16384).await?.to_vec(),
        cache,
    ))
}
fn token_app(db: &Database, challenge: ChallengeConfig, from: IpAddr) -> axum::Router {
    token_routes_with(db.pool.clone(), oauth(), challenge)
        .layer(Extension(ConnectInfo(SocketAddr::new(from, 40000))))
}
/// The browser routes as the web adapter supplies them: a signed-in browser
/// carries a live `web_sessions` row and its [`BrowserProof`].
async fn browser_session(
    db: &Database,
    account: Option<Uuid>,
    challenge: ChallengeConfig,
) -> Result<(axum::Router, Vec<u8>), Box<dyn std::error::Error>> {
    let app = browser_routes_with(db.pool.clone(), oauth(), challenge).layer(Extension(Browser {
        account,
        csrf: "a".repeat(64),
        language: "en".into(),
        login_enabled: true,
    }));
    let session_hash = hash(&Uuid::now_v7().to_string());
    let Some(account) = account else {
        return Ok((app, session_hash));
    };
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,id,$3,'challenge test',clock_timestamp()+interval '1 hour',clock_timestamp()+interval '2 hours',native_security_generation FROM accounts WHERE id=$2")
        .bind(&session_hash)
        .bind(account)
        .bind("a".repeat(64))
        .execute(&db.pool)
        .await?;
    let app = app.layer(Extension(BrowserProof {
        session_hash: session_hash.clone(),
        mfa_grant_hash: None,
    }));
    Ok((app, session_hash))
}
async fn browser_app(
    db: &Database,
    account: Option<Uuid>,
    challenge: ChallengeConfig,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    Ok(browser_session(db, account, challenge).await?.0)
}
/// Any six digits other than `shown`.
fn wrong_answer(shown: &str) -> &'static str {
    if shown == "000000" {
        "111111"
    } else {
        "000000"
    }
}
fn attempt_query(id: &str, redirect: &str, state: &str) -> String {
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    q.append_pair("client_id", "native-test")
        .append_pair("challenge_id", id)
        .append_pair("redirect_uri", redirect)
        .append_pair("state", state);
    q.finish()
}
async fn get_page(
    app: &axum::Router,
    query: &str,
) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
    let r = app
        .clone()
        .oneshot(Request::get(format!("/oauth/challenge?{query}")).body(Body::empty())?)
        .await?;
    let status = r.status();
    Ok((
        status,
        String::from_utf8(to_bytes(r.into_body(), 65536).await?.to_vec())?,
    ))
}
async fn post_page(
    app: &axum::Router,
    body: String,
) -> Result<axum::response::Response, Box<dyn std::error::Error>> {
    Ok(app
        .clone()
        .oneshot(
            Request::post("/oauth/challenge")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body))?,
        )
        .await?)
}
fn shown_code(html: &str) -> String {
    let start = html
        .find("aria-describedby=\"challenge-alternative\">")
        .expect("code shown");
    html[start..]
        .split("</strong>")
        .next()
        .expect("code end")
        .split('>')
        .nth(1)
        .expect("code text")
        .chars()
        .filter(char::is_ascii_digit)
        .collect()
}
fn challenge_of(body: &[u8]) -> (String, i64) {
    let v: serde_json::Value = serde_json::from_slice(body).expect("json");
    (
        v["challenge_id"].as_str().expect("id").to_owned(),
        v["expires_in"].as_i64().expect("expires_in"),
    )
}
/// Drives page and form for a challenge and returns the loopback redirect.
async fn complete_in_browser(
    app: &axum::Router,
    id: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let query = attempt_query(id, RETURN, STATE);
    let (status, html) = get_page(app, &query).await?;
    assert_eq!(status, StatusCode::OK, "{html}");
    let r = post_page(
        app,
        format!(
            "{query}&_csrf={}&answer={}",
            "a".repeat(64),
            shown_code(&html)
        ),
    )
    .await?;
    assert_eq!(r.status(), StatusCode::FOUND);
    Ok(r.headers()["location"].to_str()?.to_owned())
}
fn proof_of(location: &str) -> String {
    let url = url::Url::parse(location).expect("location");
    let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].0, "code");
    assert_eq!(pairs[1], ("state".into(), STATE.into()));
    pairs[0].1.clone()
}
async fn challenged(
    db: &Database,
    config: &ChallengeConfig,
    account: Uuid,
    email: &str,
) -> Result<(TokenRequest, Uuid), Box<dyn std::error::Error>> {
    for _ in 0..config.identity_failures {
        record_failure(&db.pool, config, email, source(200)).await?;
    }
    let input = code(db, account).await?;
    match super::challenge::exchange(&db.pool, &oauth(), config, &input, source(1)).await? {
        Outcome::Challenge { id, .. } => Ok((input, id)),
        Outcome::Tokens(_) => panic!("expected a challenge"),
    }
}

// ---------- no database ----------

#[test]
fn configuration_defaults_follow_the_owner_decision_and_fail_closed() {
    let c = ChallengeConfig::default();
    assert!(!c.enabled);
    assert_eq!(
        (
            c.identity_failures,
            c.identity_window_seconds,
            c.source_attempts,
            c.source_window_seconds,
            c.retention_seconds
        ),
        (5, 600, 20, 60, 86_400)
    );
    // Enabled without a signing key is not usable.
    let mut c = ChallengeConfig {
        enabled: true,
        ..ChallengeConfig::default()
    };
    assert!(!c.usable());
    for bad in [
        "",
        "k1",
        "k1=short",
        &format!("k1={}=", key(1)),
        &format!("bad kid={}", key(1)),
        &format!("k1={},k1={}", key(1), key(2)),
    ] {
        assert!(!c.set_keys(bad), "{bad}");
        assert!(!c.usable());
    }
    assert!(c.set_keys(&format!("k2={},k1={}", key(2), key(1))));
    assert!(c.usable());
    c.challenge_ttl_seconds = 301;
    assert!(!c.usable());
    c.challenge_ttl_seconds = 120;
    c.retention_seconds = 59;
    assert!(!c.usable());
    // Keys never reach Debug output.
    let debug = format!("{c:?}");
    assert!(!debug.contains(&key(2)) && !debug.contains("k2"));
    let unknown: Result<ChallengeConfig, _> = serde_json::from_str(r#"{"enabled":true,"x":1}"#);
    assert!(unknown.is_err());
}

#[test]
fn retry_fields_are_redacted_and_absent_by_default() {
    let input = TokenRequest {
        challenge_token: Some("secret-proof".into()),
        ..Default::default()
    };
    assert!(!format!("{input:?}").contains("secret-proof"));
    assert!(!TokenRequest::default().has_challenge_fields());
}

#[tokio::test]
async fn flag_off_challenge_page_is_not_routed_and_touches_no_database() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    let browser = Browser {
        account: None,
        csrf: String::new(),
        language: "en".into(),
        login_enabled: true,
    };
    let off = browser_routes_with(pool.clone(), oauth(), ChallengeConfig::default())
        .layer(Extension(browser.clone()));
    for request in [
        Request::get("/oauth/challenge").body(Body::empty())?,
        Request::post("/oauth/challenge").body(Body::empty())?,
    ] {
        let r = off.clone().oneshot(request).await?;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert!(to_bytes(r.into_body(), 4096).await?.is_empty());
    }
    // Routed but refusing when the policy is on without a signing key.
    let keyless = ChallengeConfig {
        enabled: true,
        ..ChallengeConfig::default()
    };
    let r = browser_routes_with(pool, oauth(), keyless)
        .layer(Extension(browser))
        .oneshot(Request::get("/oauth/challenge").body(Body::empty())?)
        .await?;
    assert_ne!(r.status(), StatusCode::NOT_FOUND);
    assert_ne!(r.status(), StatusCode::OK);
    Ok(())
}

// ---------- PostgreSQL ----------

#[tokio::test]
async fn token_only_binds_a_challenge_for_a_usable_callback() -> TestResult {
    let db = Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let (account, _) = db.account().await?;
    let mut policy = policy();
    policy.source_attempts = 2;
    for (redirect, callback, status) in [
        ("https://example.test/callback", None, StatusCode::OK),
        (
            "https://example.test/callback",
            None,
            StatusCode::BAD_REQUEST,
        ),
        ("http://[::1]:41000/callback", None, StatusCode::BAD_REQUEST),
        (REDIRECT, None, StatusCode::FORBIDDEN),
        ("http://127.0.0.1/callback", None, StatusCode::FORBIDDEN),
        (
            "https://example.test/callback",
            Some(REDIRECT),
            StatusCode::FORBIDDEN,
        ),
    ] {
        let mut oauth = oauth();
        oauth.clients[0].redirect_uris = [Some(redirect), callback]
            .into_iter()
            .flatten()
            .map(str::to_owned)
            .collect();
        let mut authorization = authorization();
        authorization.redirect_uri = redirect.to_owned();
        let input = TokenRequest {
            grant_type: "authorization_code".into(),
            client_id: "native-test".into(),
            redirect_uri: redirect.into(),
            code_verifier: VERIFIER.into(),
            code: authorize(&db.pool, &oauth, account, &authorization).await?,
            ..Default::default()
        };
        let app = token_routes_with(db.pool.clone(), oauth, policy.clone())
            .layer(Extension(ConnectInfo(SocketAddr::new(source(4), 40000))));
        let response = post_token(&app, form(&input)).await?;
        assert_eq!(response.0, status, "{redirect}, {callback:?}");
        if status == StatusCode::BAD_REQUEST {
            assert_eq!(response.1, include_bytes!("../../../../../docs/contracts/fixtures/native-oauth-ticket-v1/token-invalid-grant.json").trim_ascii_end());
        }
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM native_login_challenges WHERE code_hash=$1)",
        )
        .bind(hash(&input.code))
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(exists, status == StatusCode::FORBIDDEN);
    }
    db.close().await
}

#[tokio::test]
async fn postgres_identity_threshold_n_minus_one_and_n() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    // Four failures (the email as typed differently) do not challenge.
    for _ in 0..4 {
        record_failure(
            &db.pool,
            &config,
            &format!("  {}  ", email.to_uppercase()),
            source(9),
        )
        .await?;
    }
    let input = code(&db, account).await?;
    let outcome =
        super::challenge::exchange(&db.pool, &oauth(), &config, &input, source(1)).await?;
    assert!(matches!(outcome, Outcome::Tokens(_)));
    // The fifth does, before the code is consumed and without a credential.
    record_failure(&db.pool, &config, &email, source(10)).await?;
    let input = code(&db, account).await?;
    let families_before = db
        .scalar(
            "SELECT count(*) FROM oauth_token_families WHERE account_id=$1",
            account,
        )
        .await?;
    let expires_before: String = sqlx::query_scalar(
        "SELECT expires_at::text FROM oauth_authorization_codes WHERE code_hash=$1",
    )
    .bind(hash(&input.code))
    .fetch_one(&db.pool)
    .await?;
    let Outcome::Challenge { id, expires_in } =
        super::challenge::exchange(&db.pool, &oauth(), &config, &input, source(1)).await?
    else {
        panic!("expected a challenge");
    };
    assert_eq!(id.get_version_num(), 7);
    assert!((1..=120).contains(&expires_in));
    let (used, expires_after): (bool, String) = sqlx::query_as(
        "SELECT used_at IS NOT NULL, expires_at::text FROM oauth_authorization_codes WHERE code_hash=$1",
    )
    .bind(hash(&input.code))
    .fetch_one(&db.pool)
    .await?;
    assert!(!used);
    assert_eq!(
        expires_before, expires_after,
        "code expiry is never extended"
    );
    assert_eq!(
        db.scalar(
            "SELECT count(*) FROM oauth_token_families WHERE account_id=$1",
            account
        )
        .await?,
        families_before
    );
    // Counters store digests only.
    let raw: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM native_login_challenge_counters WHERE position(convert_to($1,'UTF8') in key_hash)>0",
    )
    .bind(&email)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(raw, 0);
    // The legacy API never redeems a challenged code.
    assert_eq!(
        super::exchange(&db.pool, &oauth(), &input).await.err(),
        Some(Error::InvalidGrant)
    );
    // Nor does a second plain request: there is no challenge loop.
    assert_eq!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &input, source(1))
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    db.close().await
}

#[tokio::test]
async fn postgres_source_rate_and_shared_counters() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = ChallengeConfig {
        source_attempts: 3,
        ..policy()
    };
    let (account, _) = db.account().await?;
    // A failed sign-in from the source counts as an attempt too.
    record_failure(&db.pool, &config, "nobody@example.test", source(5)).await?;
    let input = code(&db, account).await?;
    assert!(matches!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &input, source(5)).await?,
        Outcome::Tokens(_)
    ));
    // A second pool stands in for another replica: same counters.
    let replica = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_with(
            (*db.pool.connect_options())
                .clone()
                .options([("search_path", db.schema.as_str())]),
        )
        .await?;
    let input = code(&db, account).await?;
    assert!(matches!(
        super::challenge::exchange(&replica, &oauth(), &config, &input, source(5)).await?,
        Outcome::Challenge { .. }
    ));
    // Another source is unaffected.
    let input = code(&db, account).await?;
    assert!(matches!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &input, source(6)).await?,
        Outcome::Tokens(_)
    ));
    let reason: String =
        sqlx::query_scalar("SELECT reason FROM native_login_challenges WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(reason, "source");
    replica.close().await;
    db.close().await
}

#[tokio::test]
async fn postgres_failures_for_unknown_and_known_emails_are_identical() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (_, email) = db.account().await?;
    record_failure(&db.pool, &config, &email, source(1)).await?;
    record_failure(&db.pool, &config, "missing@example.test", source(2)).await?;
    let rows: Vec<(String, i32)> = sqlx::query_as(
        "SELECT kind, hits FROM native_login_challenge_counters ORDER BY kind, hits",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        rows,
        vec![
            ("identity_failure".into(), 1),
            ("identity_failure".into(), 1),
            ("source_attempt".into(), 1),
            ("source_attempt".into(), 1)
        ]
    );
    // Retention: an old bucket is swept on the next write.
    sqlx::query("INSERT INTO native_login_challenge_counters(kind,key_hash,bucket_start,hits) VALUES('source_attempt',$1,now()-interval '25 hours',3)")
        .bind(hash("old")).execute(&db.pool).await?;
    record_failure(&db.pool, &config, &email, source(1)).await?;
    let old: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM native_login_challenge_counters WHERE bucket_start<now()-interval '24 hours'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(old, 0);
    db.close().await
}

#[derive(Clone, Default)]
struct TraceCapture(Arc<Mutex<Vec<String>>>);

struct TraceFields<'a> {
    values: &'a mut Vec<String>,
    target: &'a str,
}

impl Visit for TraceFields<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        // Timings can coincidentally contain a six-digit challenge answer.
        if self.target != "sqlx::query" || !matches!(field.name(), "elapsed" | "elapsed_secs") {
            self.values.push(format!("{value:?}"));
        }
    }

    fn record_str(&mut self, _field: &Field, value: &str) {
        self.values.push(value.to_owned());
    }
}

impl Layer<Registry> for TraceCapture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, Registry>) {
        event.record(&mut TraceFields {
            values: &mut self.0.lock().expect("trace buffer"),
            target: event.metadata().target(),
        });
    }

    fn on_new_span(&self, span: &Attributes<'_>, _: &Id, _: Context<'_, Registry>) {
        span.record(&mut TraceFields {
            values: &mut self.0.lock().expect("trace buffer"),
            target: span.metadata().target(),
        });
    }

    fn on_record(&self, id: &Id, fields: &Record<'_>, ctx: Context<'_, Registry>) {
        fields.record(&mut TraceFields {
            values: &mut self.0.lock().expect("trace buffer"),
            target: ctx.metadata(id).expect("registered span").target(),
        });
    }
}

#[tokio::test]
async fn postgres_http_challenge_success_and_replay() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let capture = TraceCapture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    // Scope the subscriber to each poll of this flow.
    let result = exercise_http_challenge(&db, &capture)
        .with_subscriber(subscriber)
        .await;
    db.close().await?;
    result
}

async fn exercise_http_challenge(db: &Database, capture: &TraceCapture) -> TestResult {
    let config = policy();
    let (account, email) = db.account().await?;
    for _ in 0..5 {
        record_failure(&db.pool, &config, &email, source(9)).await?;
    }
    let mut input = code(db, account).await?;
    tracing::trace!("challenge trace event probe");
    let span = tracing::trace_span!(
        "challenge_trace_probe",
        initial = "challenge trace span probe",
        updated = tracing::field::Empty,
    );
    span.record("updated", "challenge trace record probe");
    let tokens = token_app(db, config.clone(), source(1));
    let (status, body, cache) = post_token(&tokens, form(&input)).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(cache, "no-store");
    let (id, expires_in) = challenge_of(&body);
    assert_eq!(
        String::from_utf8(body)?,
        format!(
            r#"{{"error":"oteryn_challenge_required","challenge_id":"{id}","expires_in":{expires_in}}}"#
        )
    );
    assert!((1..=120).contains(&expires_in));
    // The browser check: a wrong answer shows a new code, the right one returns.
    let browser = browser_app(db, Some(account), config.clone()).await?;
    let query = attempt_query(&id, RETURN, STATE);
    let (status, html) = get_page(&browser, &query).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Oteryn sign-in check"));
    assert!(html.contains("The same code in words"));
    // Only same-origin stylesheets; no third-party resource or script.
    assert!(!html.contains("src=") && !html.contains("href=\"http") && !html.contains("<script"));
    let first = shown_code(&html);
    assert_eq!(first.len(), 6);
    let wrong = wrong_answer(&first);
    let r = post_page(
        &browser,
        format!("{query}&_csrf={}&answer={wrong}", "a".repeat(64)),
    )
    .await?;
    assert_eq!(r.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(r.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("role=\"alert\""));
    let second = shown_code(&html);
    let mut answers = vec![first.as_str(), wrong, second.as_str()];
    let rotated;
    // The replaced code no longer works... unless it happens to repeat.
    if second != first {
        let r = post_page(
            &browser,
            format!("{query}&_csrf={}&answer={first}", "a".repeat(64)),
        )
        .await?;
        assert_eq!(r.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(r.into_body(), 65536).await?.to_vec())?;
        rotated = shown_code(&html);
        answers.push(&rotated);
    }
    let (_, html) = get_page(&browser, &query).await?;
    let answer = shown_code(&html);
    answers.push(&answer);
    let r = post_page(
        &browser,
        format!("{query}&_csrf={}&answer={answer}", "a".repeat(64)),
    )
    .await?;
    assert_eq!(r.status(), StatusCode::FOUND);
    let location = r.headers()["location"].to_str()?.to_owned();
    assert!(location.starts_with(&format!("{RETURN}?code=v1.k1.")));
    let proof = proof_of(&location);
    assert!(proof.len() <= 2048);
    assert!(
        proof
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    );
    // A completed challenge cannot be shown or completed again.
    let (status, _) = get_page(&browser, &query).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // The retry issues exactly one credential.
    input.challenge_id = Some(id.clone());
    input.challenge_token = Some(proof.clone());
    let (status, body, cache) = post_token(&tokens, form(&input)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cache, "no-store");
    let v: serde_json::Value = serde_json::from_slice(&body)?;
    let access = v["access_token"].as_str().expect("access token issued");
    let refresh = v["refresh_token"].as_str().expect("refresh token issued");
    assert_eq!(verify_access(&db.pool, &oauth(), access).await?, account);
    let (status, body, _) = post_token(&tokens, form(&input)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body.as_slice()
            == br#"{"error":"invalid_grant","error_description":"The provided authorization grant is invalid."}"#,
        "unexpected replay error body"
    );
    assert_eq!(
        db.scalar(
            "SELECT count(*) FROM oauth_token_families WHERE account_id=$1",
            account
        )
        .await?,
        1
    );
    let fields = capture.0.lock().expect("trace buffer");
    for marker in [
        "challenge trace event probe",
        "challenge trace span probe",
        "challenge trace record probe",
    ] {
        assert!(
            fields.iter().any(|field| field == marker),
            "missing {marker}"
        );
    }
    for (label, value) in [
        ("authorization code", input.code.as_str()),
        ("PKCE verifier", input.code_verifier.as_str()),
        ("signed proof", proof.as_str()),
        ("access token", access),
        ("refresh token", refresh),
    ]
    .into_iter()
    .chain(
        answers
            .into_iter()
            .map(|answer| ("challenge answer", answer)),
    ) {
        assert!(!value.is_empty(), "missing {label} fixture");
        assert!(
            !fields.iter().any(|field| field.contains(value)),
            "tracing exposed {label}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn postgres_invalid_proofs_get_one_generic_refusal() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (input, id) = challenged(&db, &config, account, &email).await?;
    let browser = browser_app(&db, Some(account), config.clone()).await?;
    let proof = proof_of(&complete_in_browser(&browser, &id.to_string()).await?);
    let retry = |token: &str, challenge: &str| TokenRequest {
        challenge_id: Some(challenge.into()),
        challenge_token: Some(token.into()),
        ..input.clone_request()
    };
    let parts: Vec<&str> = proof.split('.').collect();
    // Signature of another key, with the same claims.
    let mut other = ChallengeConfig {
        enabled: true,
        ..ChallengeConfig::default()
    };
    assert!(other.set_keys(&format!("k1={}", key(8))));
    let mut flipped = parts[3].to_owned();
    let last = if flipped.ends_with('A') { "B" } else { "A" };
    flipped.replace_range(flipped.len() - 1.., last);
    let tampered_payload = {
        let mut claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[2])?)?;
        claims["exp"] = serde_json::json!(claims["exp"].as_i64().unwrap_or_default() + 600);
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?)
    };
    let other_id = Uuid::now_v7().to_string();
    for (case, (token, challenge)) in [
        (
            format!("{}.{}.{}.{flipped}", parts[0], parts[1], parts[2]),
            id.to_string(),
        ),
        (
            format!("{}.{}.{tampered_payload}.{}", parts[0], parts[1], parts[3]),
            id.to_string(),
        ),
        (
            format!("{}.k9.{}.{}", parts[0], parts[2], parts[3]),
            id.to_string(),
        ),
        (
            format!("{}.{}.{}", parts[0], parts[1], parts[2]),
            id.to_string(),
        ),
        (
            format!("v2.{}.{}.{}", parts[1], parts[2], parts[3]),
            id.to_string(),
        ),
        (proof.clone(), other_id.clone()),
        ("public-test-token".into(), id.to_string()),
        (proof.clone(), id.to_string().to_uppercase()),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            super::challenge::exchange(
                &db.pool,
                &oauth(),
                &config,
                &retry(&token, &challenge),
                source(1)
            )
            .await
            .err(),
            Some(Error::InvalidGrant),
            "invalid proof case {case}"
        );
    }
    // The genuine proof under a verifier that does not hold its key.
    assert_eq!(
        super::challenge::exchange(
            &db.pool,
            &oauth(),
            &other,
            &retry(&proof, &id.to_string()),
            source(1)
        )
        .await
        .err(),
        Some(Error::InvalidGrant)
    );
    // A different policy version is refused.
    let newer = ChallengeConfig {
        policy_version: 2,
        ..config.clone()
    };
    assert_eq!(
        super::challenge::exchange(
            &db.pool,
            &oauth(),
            &newer,
            &retry(&proof, &id.to_string()),
            source(1)
        )
        .await
        .err(),
        Some(Error::InvalidGrant)
    );
    // Half a retry is malformed.
    let half = TokenRequest {
        challenge_id: Some(id.to_string()),
        ..input.clone_request()
    };
    assert_eq!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &half, source(1))
            .await
            .err(),
        Some(Error::InvalidRequest)
    );
    // A wrong PKCE verifier on the retry fails before the proof is spent.
    let mut wrong = retry(&proof, &id.to_string());
    wrong.code_verifier = "x".repeat(43);
    assert_eq!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &wrong, source(1))
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    // None of these spent the proof: the real retry still works once.
    assert!(matches!(
        super::challenge::exchange(
            &db.pool,
            &oauth(),
            &config,
            &retry(&proof, &id.to_string()),
            source(1)
        )
        .await?,
        Outcome::Tokens(_)
    ));
    db.close().await
}

#[tokio::test]
async fn postgres_expiry_of_challenge_or_code_refuses_the_retry() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let browser = browser_app(&db, Some(account), config.clone()).await?;
    for expire in [
        "UPDATE native_login_challenges SET expires_at=clock_timestamp()-interval '1 second' WHERE id=$1",
        "UPDATE oauth_authorization_codes SET expires_at=clock_timestamp()-interval '1 second' WHERE code_hash=(SELECT code_hash FROM native_login_challenges WHERE id=$1)",
    ] {
        let (input, id) = challenged(&db, &config, account, &email).await?;
        let proof = proof_of(&complete_in_browser(&browser, &id.to_string()).await?);
        sqlx::query(expire).bind(id).execute(&db.pool).await?;
        let retry = TokenRequest {
            challenge_id: Some(id.to_string()),
            challenge_token: Some(proof),
            ..input.clone_request()
        };
        assert_eq!(
            super::challenge::exchange(&db.pool, &oauth(), &config, &retry, source(1))
                .await
                .err(),
            Some(Error::InvalidGrant)
        );
    }
    // A challenge never outlives its code.
    let (_, _) = (account, &email);
    let input = code(&db, account).await?;
    sqlx::query("UPDATE oauth_authorization_codes SET expires_at=clock_timestamp()+interval '30 seconds' WHERE code_hash=$1")
        .bind(hash(&input.code)).execute(&db.pool).await?;
    let Outcome::Challenge { expires_in, .. } =
        super::challenge::exchange(&db.pool, &oauth(), &config, &input, source(1)).await?
    else {
        panic!("expected a challenge");
    };
    assert!((1..=30).contains(&expires_in));
    // An expired challenge page is refused like an unknown one.
    let (_, id) = challenged(&db, &config, account, &email).await?;
    sqlx::query("UPDATE native_login_challenges SET expires_at=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(id).execute(&db.pool).await?;
    let (status, expired) =
        get_page(&browser, &attempt_query(&id.to_string(), RETURN, STATE)).await?;
    let (_, unknown) = get_page(
        &browser,
        &attempt_query(&Uuid::now_v7().to_string(), RETURN, STATE),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(expired, unknown);
    db.close().await
}

#[tokio::test]
async fn postgres_concurrent_retries_issue_one_credential() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (input, id) = challenged(&db, &config, account, &email).await?;
    let browser = browser_app(&db, Some(account), config.clone()).await?;
    let proof = proof_of(&complete_in_browser(&browser, &id.to_string()).await?);
    let retry = TokenRequest {
        challenge_id: Some(id.to_string()),
        challenge_token: Some(proof),
        ..input.clone_request()
    };
    let oauth = oauth();
    let results = futures_join(
        super::challenge::exchange(&db.pool, &oauth, &config, &retry, source(1)),
        super::challenge::exchange(&db.pool, &oauth, &config, &retry, source(2)),
    )
    .await;
    let issued = results
        .iter()
        .filter(|r| matches!(r, Ok(Outcome::Tokens(_))))
        .count();
    assert_eq!(issued, 1);
    assert!(
        results
            .iter()
            .any(|r| matches!(r, Err(Error::InvalidGrant)))
    );
    assert_eq!(
        db.scalar(
            "SELECT count(*) FROM oauth_token_families WHERE account_id=$1",
            account
        )
        .await?,
        1
    );
    // A rolled-back retry (code revoked under it) leaves the proof unspent.
    let (input, id) = challenged(&db, &config, account, &email).await?;
    let proof = proof_of(&complete_in_browser(&browser, &id.to_string()).await?);
    sqlx::query("UPDATE oauth_authorization_codes SET revoked_at=now() WHERE code_hash=$1")
        .bind(hash(&input.code))
        .execute(&db.pool)
        .await?;
    let retry = TokenRequest {
        challenge_id: Some(id.to_string()),
        challenge_token: Some(proof),
        ..input.clone_request()
    };
    assert_eq!(
        super::challenge::exchange(&db.pool, &oauth, &config, &retry, source(1))
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    let consumed: bool = sqlx::query_scalar(
        "SELECT consumed_at IS NOT NULL FROM native_login_challenges WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert!(!consumed);
    db.close().await
}
async fn futures_join<A, B, T>(a: A, b: B) -> [T; 2]
where
    A: std::future::Future<Output = T>,
    B: std::future::Future<Output = T>,
{
    let (a, b) = tokio::join!(a, b);
    [a, b]
}

#[tokio::test]
async fn postgres_challenge_page_validates_binding_identity_and_csrf() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (other, _) = db.account().await?;
    let (_, id) = challenged(&db, &config, account, &email).await?;
    let id = id.to_string();
    let mine = browser_app(&db, Some(account), config.clone()).await?;
    let (_, unknown) = get_page(
        &mine,
        &attempt_query(&Uuid::now_v7().to_string(), RETURN, STATE),
    )
    .await?;
    // Another account's browser gets the same refusal as an unknown id.
    let (status, foreign) = get_page(
        &browser_app(&db, Some(other), config.clone()).await?,
        &attempt_query(&id, RETURN, STATE),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(foreign, unknown);
    // Signed out: the sign-in page, nothing bound.
    let r = browser_app(&db, None, config.clone())
        .await?
        .oneshot(
            Request::get(format!(
                "/oauth/challenge?{}",
                attempt_query(&id, RETURN, STATE)
            ))
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let pending = r
        .extensions()
        .get::<PendingLogin>()
        .ok_or("pending login")?;
    assert_eq!(
        r.headers()["location"],
        format!("/en/login?native_login={}", pending.id)
    );
    assert_eq!(
        pending.target,
        format!("/oauth/challenge?{}", attempt_query(&id, RETURN, STATE))
    );
    let without_login =
        browser_routes_with(db.pool.clone(), oauth(), config.clone()).layer(Extension(Browser {
            account: None,
            csrf: String::new(),
            language: "en".into(),
            login_enabled: false,
        }));
    let r = without_login
        .oneshot(
            Request::get(format!(
                "/oauth/challenge?{}",
                attempt_query(&id, RETURN, STATE)
            ))
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!r.headers().contains_key("location"));
    assert!(r.extensions().get::<PendingLogin>().is_none());
    // Only an IPv4 loopback URI registered for the client is a return target.
    for redirect in [
        "http://[::1]:50123/callback",
        "https://example.test/callback",
        "http://127.0.0.1:50123/other",
        "http://127.0.0.1:50123/callback?x=1",
        "http://localhost:50123/callback",
        // The client listens on an explicit port; none, or zero, is no target.
        "http://127.0.0.1/callback",
        "http://127.0.0.1:0/callback",
    ] {
        let (status, body) = get_page(&mine, &attempt_query(&id, redirect, STATE)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{redirect}");
        assert_eq!(body, unknown);
    }
    for state in ["short", &"x".repeat(1025), "has space in it ......"] {
        let (status, _) = get_page(&mine, &attempt_query(&id, RETURN, state)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    // A view binds nothing: until an answer is posted, another port or
    // state may still open the page.
    let query = attempt_query(&id, RETURN, STATE);
    let (status, html) = get_page(&mine, &query).await?;
    assert_eq!(status, StatusCode::OK);
    let answer = shown_code(&html);
    let unbound = "SELECT count(*) FROM native_login_challenges WHERE id=$1 AND return_uri IS NULL AND answer_attempts=0";
    let challenge = Uuid::parse_str(&id)?;
    // CSRF, duplicate and unknown fields are refused without binding or
    // spending attempts.
    for body in [
        format!("{query}&answer={answer}"),
        format!("{query}&_csrf=wrong&answer={answer}"),
        format!(
            "{query}&_csrf={0}&_csrf={0}&answer={answer}",
            "a".repeat(64)
        ),
        format!("{query}&_csrf={}&answer={answer}&extra=1", "a".repeat(64)),
    ] {
        let r = post_page(&mine, body).await?;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(db.scalar(unbound, challenge).await?, 1);
    // Attempts are capped: the fifth wrong answer ends the challenge. Each
    // wrong answer differs from the code shown just before it. The first one
    // binds return URI and state; another port or state is refused after it.
    let mut shown = answer;
    for n in 1..=5 {
        let wrong = wrong_answer(&shown);
        let r = post_page(
            &mine,
            format!("{query}&_csrf={}&answer={wrong}", "a".repeat(64)),
        )
        .await?;
        let expected = if n < 5 {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        };
        assert_eq!(r.status(), expected, "attempt {n}");
        if n < 5 {
            shown = shown_code(&String::from_utf8(
                to_bytes(r.into_body(), 65536).await?.to_vec(),
            )?);
        }
        if n == 1 {
            for (redirect, state) in [
                ("http://127.0.0.1:50124/callback", STATE),
                (RETURN, "another-state-of-enough-length"),
            ] {
                let other = attempt_query(&id, redirect, state);
                let (status, _) = get_page(&mine, &other).await?;
                assert_eq!(status, StatusCode::BAD_REQUEST);
                let r = post_page(
                    &mine,
                    format!("{other}&_csrf={}&answer={shown}", "a".repeat(64)),
                )
                .await?;
                assert_eq!(r.status(), StatusCode::BAD_REQUEST);
            }
        }
    }
    let (status, _) = get_page(&mine, &query).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, pending) = challenged(&db, &config, account, &email).await?;
    let query = attempt_query(&pending.to_string(), RETURN, STATE);
    assert_eq!(get_page(&mine, &query).await?.0, StatusCode::OK);
    sqlx::query(
        "UPDATE accounts SET native_security_generation=native_security_generation+1 WHERE id=$1",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    let renewed = browser_app(&db, Some(account), config).await?;
    assert_eq!(get_page(&renewed, &query).await?.0, StatusCode::BAD_REQUEST);
    db.close().await
}

#[tokio::test]
async fn postgres_flag_off_keeps_the_token_route_unchanged() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let (account, email) = db.account().await?;
    // Counters past every threshold change nothing while the flag is off.
    for _ in 0..10 {
        record_failure(&db.pool, &policy(), &email, source(1)).await?;
    }
    let off = token_app(&db, ChallengeConfig::default(), source(1));
    let input = code(&db, account).await?;
    let (status, body, cache) = post_token(&off, form(&input)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cache, "no-store");
    let v: serde_json::Value = serde_json::from_slice(&body)?;
    let keys: Vec<&String> = v
        .as_object()
        .map(|o| o.keys().collect())
        .unwrap_or_default();
    assert_eq!(
        keys,
        [
            "access_token",
            "expires_in",
            "refresh_token",
            "scope",
            "token_type"
        ]
    );
    // The retry fields are refused byte for byte like any unknown field was.
    let input = code(&db, account).await?;
    let base = form(&input);
    let (_, unknown, _) = post_token(&off, format!("{base}&unexpected=1")).await?;
    assert_eq!(
        &unknown[..],
        br#"{"error":"invalid_request","error_description":"The request is missing a required parameter or is malformed."}"#
    );
    for extra in [
        "challenge_id=01890a5d-ac96-774b-bcce-b302099a8057",
        "challenge_token=v1.a.b.c",
        "challenge_id=",
        "challenge_id=a&challenge_id=b",
    ] {
        let (status, body, _) = post_token(&off, format!("{base}&{extra}")).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{extra}");
        assert_eq!(body, unknown, "{extra}");
    }
    let refresh = "grant_type=refresh_token&client_id=native-test&refresh_token=x&challenge_id=a";
    let (_, body, _) = post_token(&off, refresh.into()).await?;
    assert_eq!(body, unknown);
    // That code was not consumed by the refusals and still redeems normally.
    let (status, _, _) = post_token(&off, base).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        db.scalar(
            "SELECT count(*) FROM native_login_challenges WHERE account_id=$1",
            account
        )
        .await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn postgres_enabled_without_keys_or_source_fails_closed() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let (account, _) = db.account().await?;
    let keyless = ChallengeConfig {
        enabled: true,
        ..ChallengeConfig::default()
    };
    let input = code(&db, account).await?;
    let (status, _, _) = post_token(&token_app(&db, keyless, source(1)), form(&input)).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    // No socket peer, no source: refused rather than counted as nobody.
    let app = token_routes_with(db.pool.clone(), oauth(), policy());
    let (status, _, _) = post_token(&app, form(&input)).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let used: bool = sqlx::query_scalar(
        "SELECT used_at IS NOT NULL FROM oauth_authorization_codes WHERE code_hash=$1",
    )
    .bind(hash(&input.code))
    .fetch_one(&db.pool)
    .await?;
    assert!(!used);
    db.close().await
}

// ---------- review round 1 ----------

/// Retention never removes the binding of a code that can still be redeemed:
/// a short accepted policy must not turn a challenged code into a plain one.
#[tokio::test]
async fn postgres_cleanup_keeps_the_binding_while_the_code_lives() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = ChallengeConfig {
        identity_window_seconds: 1,
        source_window_seconds: 1,
        retention_seconds: 1,
        ..policy()
    };
    assert!(config.usable());
    let (account, email) = db.account().await?;
    // Issued under the default windows, so no hit ages out before it is
    // counted; the short policy only drives the sweep.
    let (input, id) = challenged(&db, &policy(), account, &email).await?;
    // The challenge is long expired, the code is not, the counters cooled.
    sqlx::query("UPDATE native_login_challenges SET expires_at=clock_timestamp()-interval '1 minute' WHERE id=$1")
        .bind(id).execute(&db.pool).await?;
    sqlx::query("DELETE FROM native_login_challenge_counters")
        .execute(&db.pool)
        .await?;
    // Another sign-in failure runs the request-path sweep.
    record_failure(&db.pool, &config, "someone@example.test", source(77)).await?;
    sqlx::query("DELETE FROM native_login_challenge_counters")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        db.scalar(
            "SELECT count(*) FROM native_login_challenges WHERE id=$1",
            id
        )
        .await?,
        1
    );
    assert_eq!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &input, source(1))
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(
        super::exchange(&db.pool, &oauth(), &input).await.err(),
        Some(Error::InvalidGrant)
    );
    db.close().await
}

/// A failure still inside the 10-minute window is counted even when its
/// bucket started before the window did.
#[tokio::test]
async fn postgres_identity_window_counts_every_overlapping_bucket() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    for _ in 0..5 {
        record_failure(&db.pool, &config, &email, source(9)).await?;
    }
    // The failures, in one bucket set from the database clock whatever bucket
    // they were written in.
    let age = |seconds: f64| {
        sqlx::query("WITH gone AS (DELETE FROM native_login_challenge_counters WHERE kind='identity_failure' RETURNING key_hash, hits) INSERT INTO native_login_challenge_counters(kind,key_hash,bucket_start,hits) SELECT 'identity_failure', key_hash, statement_timestamp()-make_interval(secs=>$1), sum(hits)::integer FROM gone GROUP BY key_hash")
            .bind(seconds)
            .execute(&db.pool)
    };
    // The bucket starts more than 600 s ago but less than 600 s + one bucket
    // (10 s) ago: some of its failures are younger than the window.
    age(601.0).await?;
    let input = code(&db, account).await?;
    assert!(matches!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &input, source(1)).await?,
        Outcome::Challenge { .. }
    ));
    // A bucket that ended before the window began is not counted.
    age(615.0).await?;
    let input = code(&db, account).await?;
    assert!(matches!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &input, source(1)).await?,
        Outcome::Tokens(_)
    ));
    db.close().await
}

/// The browser takes the account lock before the challenge row, in the order
/// the token route takes them, so the two never wait on each other in a cycle.
#[tokio::test]
async fn postgres_browser_waits_for_the_account_lock_before_the_challenge() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (_, id) = challenged(&db, &config, account, &email).await?;
    let browser = browser_app(&db, Some(account), config.clone()).await?;
    let mut holder = db.pool.begin().await?;
    sqlx::query("SELECT 1 FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *holder)
        .await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let query = attempt_query(&id.to_string(), RETURN, STATE);
    let page = tokio::spawn(async move {
        get_page(&browser, &query)
            .await
            .map(|(status, _)| status)
            .map_err(|e| e.to_string())
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(pid)
        .fetch_one(&db.pool)
        .await?;
        if blocked > 0 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "browser never waited");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // While the browser waits for the account, the challenge row is free.
    let free = sqlx::query("SELECT 1 FROM native_login_challenges WHERE id=$1 FOR UPDATE NOWAIT")
        .bind(id)
        .execute(&db.pool)
        .await;
    assert!(free.is_ok(), "challenge row locked before the account");
    holder.commit().await?;
    assert_eq!(page.await??, StatusCode::OK);
    db.close().await
}

/// The signed `exp` is the exact instant redemption stops.
#[tokio::test]
async fn postgres_challenge_expiry_is_a_whole_second() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (_, id) = challenged(&db, &config, account, &email).await?;
    let whole: bool = sqlx::query_scalar(
        "SELECT expires_at=date_trunc('second',expires_at) FROM native_login_challenges WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert!(whole);
    db.close().await
}

/// The browser refuses a challenge the token route would refuse anyway.
#[tokio::test]
async fn postgres_browser_refuses_revoked_code_and_old_policy() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let browser = browser_app(&db, Some(account), config.clone()).await?;
    let newer = browser_app(
        &db,
        Some(account),
        ChallengeConfig {
            policy_version: 2,
            ..config.clone()
        },
    )
    .await?;
    for revoke in [true, false] {
        let (input, id) = challenged(&db, &config, account, &email).await?;
        // Shown and bound (a wrong answer binds and shows a new code) while
        // the code and policy were current.
        let query = attempt_query(&id.to_string(), RETURN, STATE);
        let (status, html) = get_page(&browser, &query).await?;
        assert_eq!(status, StatusCode::OK);
        let r = post_page(
            &browser,
            format!(
                "{query}&_csrf={}&answer={}",
                "a".repeat(64),
                wrong_answer(&shown_code(&html))
            ),
        )
        .await?;
        assert_eq!(r.status(), StatusCode::OK);
        let answer = shown_code(&String::from_utf8(
            to_bytes(r.into_body(), 65536).await?.to_vec(),
        )?);
        let app = if revoke {
            sqlx::query("UPDATE oauth_authorization_codes SET revoked_at=now() WHERE code_hash=$1")
                .bind(hash(&input.code))
                .execute(&db.pool)
                .await?;
            &browser
        } else {
            &newer
        };
        let (status, _) = get_page(app, &query).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let r = post_page(
            app,
            format!("{query}&_csrf={}&answer={answer}", "a".repeat(64)),
        )
        .await?;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "revoked {revoke}");
        let completed: bool = sqlx::query_scalar(
            "SELECT completed_at IS NOT NULL FROM native_login_challenges WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        assert!(!completed);
    }
    db.close().await
}

/// Opening the bound page again shows the same code; only a wrong answer
/// replaces it.
#[tokio::test]
async fn postgres_second_view_keeps_the_shown_code() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (_, id) = challenged(&db, &config, account, &email).await?;
    let browser = browser_app(&db, Some(account), config.clone()).await?;
    let query = attempt_query(&id.to_string(), RETURN, STATE);
    let (_, first) = get_page(&browser, &query).await?;
    let (status, second) = get_page(&browser, &query).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(shown_code(&first), shown_code(&second));
    let r = post_page(
        &browser,
        format!(
            "{query}&_csrf={}&answer={}",
            "a".repeat(64),
            shown_code(&first)
        ),
    )
    .await?;
    assert_eq!(r.status(), StatusCode::FOUND);
    db.close().await
}

/// A browser session revoked after the page was shown cannot complete it.
#[tokio::test]
async fn postgres_completion_revalidates_the_browser_session() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (_, id) = challenged(&db, &config, account, &email).await?;
    let (browser, session_hash) = browser_session(&db, Some(account), config.clone()).await?;
    let query = attempt_query(&id.to_string(), RETURN, STATE);
    let (_, html) = get_page(&browser, &query).await?;
    sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
        .bind(&session_hash)
        .execute(&db.pool)
        .await?;
    let r = post_page(
        &browser,
        format!(
            "{query}&_csrf={}&answer={}",
            "a".repeat(64),
            shown_code(&html)
        ),
    )
    .await?;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let completed: bool = sqlx::query_scalar(
        "SELECT completed_at IS NOT NULL FROM native_login_challenges WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert!(!completed);
    db.close().await
}

/// Refused and malformed token requests count for their source as well.
#[tokio::test]
async fn postgres_refused_token_requests_still_count_for_the_source() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = ChallengeConfig {
        source_attempts: 3,
        ..policy()
    };
    let (account, _) = db.account().await?;
    let tokens = token_app(&db, config.clone(), source(7));
    let (status, _, _) = post_token(&tokens, "grant_type=authorization_code&x=1".into()).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let foreign = TokenRequest {
        client_id: "unknown-client".into(),
        ..code(&db, account).await?
    };
    assert_eq!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &foreign, source(7))
            .await
            .err(),
        Some(Error::InvalidClient)
    );
    let input = code(&db, account).await?;
    assert!(matches!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &input, source(7)).await?,
        Outcome::Challenge { .. }
    ));
    db.close().await
}

/// Only an absent policy is off; one that is not UTF-8 refuses like
/// malformed JSON.
#[test]
fn non_unicode_policy_is_enabled_and_refusing() {
    use std::env::VarError;
    let keys = || Ok(format!("k1={}", key(1)));
    assert!(!ChallengeConfig::from_values(Err(VarError::NotPresent), keys()).enabled);
    let garbled = ChallengeConfig::from_values(Err(VarError::NotUnicode("x".into())), keys());
    assert!(garbled.enabled && !garbled.usable());
    let malformed = ChallengeConfig::from_values(Ok("{".into()), keys());
    assert!(malformed.enabled && !malformed.usable());
    assert!(ChallengeConfig::from_values(Ok(r#"{"enabled":true}"#.into()), keys()).usable());
    let keyless =
        ChallengeConfig::from_values(Ok(r#"{"enabled":true}"#.into()), Err(VarError::NotPresent));
    assert!(keyless.enabled && !keyless.usable());
}

/// A successful sign-in counts for its source only.
#[tokio::test]
async fn postgres_successful_sign_in_counts_for_the_source_only() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (_, email) = db.account().await?;
    super::challenge::record(&db.pool, &config, &email, source(5), false).await?;
    let counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT kind, sum(hits)::bigint FROM native_login_challenge_counters GROUP BY kind ORDER BY kind",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(counts, vec![("source_attempt".to_owned(), 1)]);
    db.close().await
}

/// The worker job removes only what retention allows, whatever the traffic.
#[tokio::test]
async fn postgres_retention_job_prunes_without_traffic() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (input, id) = challenged(&db, &config, account, &email).await?;
    // Past retention, but its code still lives: kept.
    sqlx::query("UPDATE native_login_challenges SET expires_at=clock_timestamp()-interval '2 days' WHERE id=$1")
        .bind(id).execute(&db.pool).await?;
    sqlx::query("UPDATE native_login_challenge_counters SET bucket_start=bucket_start-interval '3 days' WHERE kind='identity_failure'")
        .execute(&db.pool).await?;
    let job = Retention {
        pool: db.pool.clone(),
    };
    job.prune().await?;
    assert_eq!(
        db.scalar(
            "SELECT count(*) FROM native_login_challenges WHERE id=$1",
            id
        )
        .await?,
        1
    );
    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT kind FROM native_login_challenge_counters ORDER BY kind",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(kinds, ["source_attempt"]);
    // Once the code has expired too, the binding goes.
    sqlx::query("UPDATE oauth_authorization_codes SET expires_at=clock_timestamp()-interval '1 second' WHERE code_hash=$1")
        .bind(hash(&input.code)).execute(&db.pool).await?;
    job.prune().await?;
    assert_eq!(
        db.scalar(
            "SELECT count(*) FROM native_login_challenges WHERE id=$1",
            id
        )
        .await?,
        0
    );
    db.close().await
}

/// Validly signed proofs that differ from the genuine one in a single claim
/// are each refused; a rotated ring still verifies the old key.
#[tokio::test]
async fn postgres_signed_proofs_with_one_wrong_claim_are_refused() -> TestResult {
    use ed25519_dalek::{Signer, SigningKey};
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (input, id) = challenged(&db, &config, account, &email).await?;
    let browser = browser_app(&db, Some(account), config.clone()).await?;
    let proof = proof_of(&complete_in_browser(&browser, &id.to_string()).await?);
    let parts: Vec<&str> = proof.split('.').collect();
    let claims: serde_json::Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[2])?)?;
    let mut names: Vec<&String> = claims
        .as_object()
        .map(|o| o.keys().collect())
        .unwrap_or_default();
    names.sort();
    assert_eq!(names, ["aud", "bind", "cid", "exp", "nonce", "pv"]);
    let signer = SigningKey::from_bytes(&[7; 32]);
    let sign = |claims: &serde_json::Value| -> Result<String, Box<dyn std::error::Error>> {
        let signed = format!(
            "v1.k1.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims)?)
        );
        let signature = signer.sign(signed.as_bytes());
        Ok(format!(
            "{signed}.{}",
            URL_SAFE_NO_PAD.encode(signature.to_bytes())
        ))
    };
    let retry = |token: String| TokenRequest {
        challenge_id: Some(id.to_string()),
        challenge_token: Some(token),
        ..input.clone_request()
    };
    let exp = claims["exp"].as_i64().unwrap_or_default();
    for (claim, value) in [
        ("aud", serde_json::json!("urn:oteryn:platform:other")),
        ("cid", serde_json::json!(Uuid::now_v7().to_string())),
        ("bind", serde_json::json!(URL_SAFE_NO_PAD.encode([1; 32]))),
        ("exp", serde_json::json!(exp + 1)),
        ("exp", serde_json::json!(exp - 1)),
        ("pv", serde_json::json!(2)),
        ("nonce", serde_json::json!(URL_SAFE_NO_PAD.encode([2; 32]))),
        ("nonce", serde_json::json!("")),
        ("client_id", serde_json::json!("native-test")),
    ] {
        let mut changed = claims.clone();
        changed[claim] = value;
        assert_eq!(
            super::challenge::exchange(
                &db.pool,
                &oauth(),
                &config,
                &retry(sign(&changed)?),
                source(1)
            )
            .await
            .err(),
            Some(Error::InvalidGrant),
            "{claim}"
        );
    }
    // Rotation: a new first key signs, the old one still verifies. The
    // harness's own unchanged claims redeem, so each refusal above was the
    // one changed claim.
    let mut rotated = policy();
    assert!(rotated.set_keys(&format!("k2={},k1={}", key(8), key(7))));
    assert!(matches!(
        super::challenge::exchange(
            &db.pool,
            &oauth(),
            &rotated,
            &retry(sign(&claims)?),
            source(1)
        )
        .await?,
        Outcome::Tokens(_)
    ));
    db.close().await
}

/// A retry that fails after spending proof and code rolls both back.
#[tokio::test]
async fn postgres_failed_issuance_rolls_back_proof_and_code() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (input, id) = challenged(&db, &config, account, &email).await?;
    let browser = browser_app(&db, Some(account), config.clone()).await?;
    let proof = proof_of(&complete_in_browser(&browser, &id.to_string()).await?);
    let retry = TokenRequest {
        challenge_id: Some(id.to_string()),
        challenge_token: Some(proof),
        ..input.clone_request()
    };
    let function = format!("refuse_family_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.account_id='{account}' THEN RAISE EXCEPTION 'issuance failed'; END IF; RETURN NEW; END $$")))
        .execute(&db.pool).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TRIGGER {function} BEFORE INSERT ON oauth_token_families FOR EACH ROW EXECUTE FUNCTION {function}()")))
        .execute(&db.pool).await?;
    assert!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &retry, source(1))
            .await
            .is_err()
    );
    let (consumed, used): (bool, bool) = sqlx::query_as(
        "SELECT n.consumed_at IS NOT NULL, c.used_at IS NOT NULL FROM native_login_challenges n JOIN oauth_authorization_codes c ON c.code_hash=n.code_hash WHERE n.id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert!(!consumed && !used);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER {function} ON oauth_token_families"
    )))
    .execute(&db.pool)
    .await?;
    assert!(matches!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &retry, source(1)).await?,
        Outcome::Tokens(_)
    ));
    db.close().await
}

// ---------- review round 2 ----------

/// A parseable request with a missing, empty or unknown grant type counts
/// for its source before it is refused; a refresh request keeps its path.
#[tokio::test]
async fn postgres_unknown_grant_types_count_for_the_source() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, _) = db.account().await?;
    let tokens = token_app(&db, config.clone(), source(11));
    let input = code(&db, account).await?;
    let (status, _, _) = post_token(
        &tokens,
        "grant_type=refresh_token&client_id=native-test&refresh_token=unknown".into(),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let refused = [
        form(&input).replace("grant_type=authorization_code&", ""),
        form(&TokenRequest {
            grant_type: String::new(),
            ..input.clone_request()
        }),
        form(&TokenRequest {
            grant_type: "password".into(),
            ..input.clone_request()
        }),
    ];
    for n in 0..config.source_attempts - 1 {
        let body = &refused[n as usize % refused.len()];
        let (status, response, _) = post_token(&tokens, body.clone()).await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{}",
            String::from_utf8_lossy(&response)
        );
    }
    let counted: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(hits),0)::bigint FROM native_login_challenge_counters WHERE kind='source_attempt'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(counted, i64::from(config.source_attempts - 1));
    let (status, body, _) = post_token(&tokens, form(&input)).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&body)
    );
    db.close().await
}

/// The worker keeps the configured windows and retention when only the
/// signing key is missing.
#[tokio::test]
async fn postgres_retention_job_keeps_configured_windows_without_a_key() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let keyless = ChallengeConfig::from_values(
        Ok(r#"{"enabled":true,"identity_window_seconds":86400,"retention_seconds":604800}"#.into()),
        Err(std::env::VarError::NotPresent),
    );
    assert!(keyless.enabled && !keyless.usable());
    // One bucket began just before the 24-hour window and still overlaps it;
    // the other is past the seven-day retention.
    sqlx::query("INSERT INTO native_login_challenge_counters(kind,key_hash,bucket_start,hits) VALUES('identity_failure',$1,statement_timestamp()-interval '86405 seconds',5),('identity_failure',$1,statement_timestamp()-interval '8 days',5)")
        .bind(hash("window"))
        .execute(&db.pool)
        .await?;
    Retention {
        pool: db.pool.clone(),
    }
    .prune_with(keyless)
    .await?;
    let kept: Vec<bool> = sqlx::query_scalar(
        "SELECT bucket_start>statement_timestamp()-interval '2 days' FROM native_login_challenge_counters ORDER BY bucket_start",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(kept, [true]);
    db.close().await
}

/// Every replica writes the same buckets whatever its window: one with an
/// out-of-range window, or a window changed since the hits were written.
#[tokio::test]
async fn postgres_counter_buckets_do_not_depend_on_the_window() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let broken = ChallengeConfig {
        identity_window_seconds: u32::MAX,
        source_window_seconds: u32::MAX,
        ..policy()
    };
    assert!(broken.enabled && !broken.usable());
    let (account, email) = db.account().await?;
    for _ in 0..config.identity_failures {
        record_failure(&db.pool, &broken, &email, source(12)).await?;
    }
    let input = code(&db, account).await?;
    assert!(matches!(
        super::challenge::exchange(&db.pool, &oauth(), &config, &input, source(1)).await?,
        Outcome::Challenge { .. }
    ));
    let (other, other_email) = db.account().await?;
    for _ in 0..config.identity_failures {
        record_failure(&db.pool, &config, &other_email, source(13)).await?;
    }
    let shorter = ChallengeConfig {
        identity_window_seconds: 60,
        ..policy()
    };
    let input = code(&db, other).await?;
    assert!(matches!(
        super::challenge::exchange(&db.pool, &oauth(), &shorter, &input, source(2)).await?,
        Outcome::Challenge { .. }
    ));
    db.close().await
}

/// A browser session that ends while the answer is being checked cannot
/// complete the challenge: the completing write itself needs a live session.
#[tokio::test]
async fn postgres_completion_needs_a_live_session_when_written() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (_, id) = challenged(&db, &config, account, &email).await?;
    let (browser, session_hash) = browser_session(&db, Some(account), config.clone()).await?;
    let query = attempt_query(&id.to_string(), RETURN, STATE);
    let (status, html) = get_page(&browser, &query).await?;
    assert_eq!(status, StatusCode::OK);
    // Every write to the challenge row outlasts the session's remaining life.
    let function = format!("slow_challenge_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(3); RETURN NULL; END $$")))
        .execute(&db.pool).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TRIGGER {function} BEFORE UPDATE ON native_login_challenges FOR EACH STATEMENT EXECUTE FUNCTION {function}()")))
        .execute(&db.pool).await?;
    sqlx::query("UPDATE web_sessions SET absolute_expires_at=clock_timestamp()+interval '2 seconds' WHERE id_hash=$1")
        .bind(&session_hash)
        .execute(&db.pool)
        .await?;
    let r = post_page(
        &browser,
        format!(
            "{query}&_csrf={}&answer={}",
            "a".repeat(64),
            shown_code(&html)
        ),
    )
    .await?;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let completed: bool = sqlx::query_scalar(
        "SELECT completed_at IS NOT NULL FROM native_login_challenges WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert!(!completed);
    db.close().await
}

/// Opening the page writes nothing; the first CSRF-checked answer binds the
/// browser attempt.
#[tokio::test]
async fn postgres_viewing_the_challenge_writes_nothing() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let config = policy();
    let (account, email) = db.account().await?;
    let (_, id) = challenged(&db, &config, account, &email).await?;
    let browser = browser_app(&db, Some(account), config.clone()).await?;
    let snapshot = "SELECT row_to_json(n)::text FROM native_login_challenges n WHERE id=$1";
    let events = "SELECT count(*) FROM oauth_security_events";
    let before: String = sqlx::query_scalar(snapshot)
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    let events_before: i64 = sqlx::query_scalar(events).fetch_one(&db.pool).await?;
    let query = attempt_query(&id.to_string(), RETURN, STATE);
    let other = attempt_query(&id.to_string(), "http://127.0.0.1:50124/callback", STATE);
    let (status, html) = get_page(&browser, &query).await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = get_page(&browser, &other).await?;
    assert_eq!(status, StatusCode::OK);
    let after: String = sqlx::query_scalar(snapshot)
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    let events_after: i64 = sqlx::query_scalar(events).fetch_one(&db.pool).await?;
    assert_eq!(before, after);
    assert_eq!(events_before, events_after);
    let r = post_page(
        &browser,
        format!(
            "{query}&_csrf={}&answer={}",
            "a".repeat(64),
            shown_code(&html)
        ),
    )
    .await?;
    assert_eq!(r.status(), StatusCode::FOUND);
    let bound: Option<String> =
        sqlx::query_scalar("SELECT return_uri FROM native_login_challenges WHERE id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(bound.as_deref(), Some(RETURN));
    db.close().await
}

impl TokenRequest {
    fn clone_request(&self) -> Self {
        Self {
            grant_type: self.grant_type.clone(),
            client_id: self.client_id.clone(),
            redirect_uri: self.redirect_uri.clone(),
            code: self.code.clone(),
            code_verifier: self.code_verifier.clone(),
            refresh_token: self.refresh_token.clone(),
            scope: self.scope.clone(),
            challenge_id: self.challenge_id.clone(),
            challenge_token: self.challenge_token.clone(),
        }
    }
}

/// An enabled replica whose policy is unusable still charges every token
/// request to its source before it refuses; a disabled policy is never usable.
#[tokio::test]
async fn postgres_unusable_policy_still_charges_the_source() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let disabled = ChallengeConfig {
        enabled: false,
        ..policy()
    };
    assert!(!disabled.usable());
    let keyless = ChallengeConfig {
        enabled: true,
        ..ChallengeConfig::default()
    };
    assert!(keyless.enabled && !keyless.usable());
    let (account, _) = db.account().await?;
    let tokens = token_app(&db, keyless, source(9));
    let (status, _, _) = post_token(&tokens, "grant_type=authorization_code&x=1".into()).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = post_token(&tokens, form(&code(&db, account).await?)).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT kind, sum(hits)::bigint FROM native_login_challenge_counters GROUP BY kind ORDER BY kind",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(counts, vec![("source_attempt".to_owned(), 2)]);
    db.close().await
}

#[tokio::test]
async fn postgres_browser_challenge_rechecks_session_after_last_write_wait() -> TestResult {
    let db = Database::open().await?.ok_or("test PostgreSQL required")?;
    let config = policy();
    let (account, email) = db.account().await?;
    let (_, id) = challenged(&db, &config, account, &email).await?;
    let fields = attempt_query(&id.to_string(), RETURN, STATE);
    for expire in [true, false] {
        let (browser, session_hash) = browser_session(&db, Some(account), config.clone()).await?;
        let (status, html) = get_page(&browser, &fields).await?;
        assert_eq!(status, StatusCode::OK);
        let body = format!(
            "{fields}&_csrf={}&answer={}",
            "a".repeat(64),
            wrong_answer(&shown_code(&html))
        );
        let mut blocker = db.pool.begin().await?;
        sqlx::query("SELECT id FROM native_login_challenges WHERE id=$1 FOR UPDATE")
            .bind(id)
            .execute(&mut *blocker)
            .await?;
        if expire {
            sqlx::query("UPDATE web_sessions SET absolute_expires_at=clock_timestamp()+interval '1 second' WHERE id_hash=$1")
                .bind(&session_hash).execute(&db.pool).await?;
        }
        let (response, wait) = tokio::join!(post_page(&browser, body), async {
            let result = super::oauth_tests::expire_browser_while_blocked(
                &db.pool,
                &mut blocker,
                &session_hash,
                expire,
            )
            .await;
            blocker.rollback().await?;
            result
        });
        wait?;
        let (attempts, bound): (i32, bool) = sqlx::query_as(
            "SELECT answer_attempts, return_uri IS NOT NULL FROM native_login_challenges WHERE id=$1",
        )
        .bind(id).fetch_one(&db.pool).await?;
        assert_eq!((attempts, bound), (i32::from(!expire), !expire));
        assert_eq!(
            response?.status(),
            if expire {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::OK
            },
        );
    }
    sqlx::raw_sql(
        "CREATE FUNCTION block_completion() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock(1889); RETURN NEW; END $$;
         CREATE TRIGGER block_completion BEFORE INSERT ON oauth_security_events
         FOR EACH ROW WHEN (NEW.event='native_challenge_completed')
         EXECUTE FUNCTION block_completion()",
    )
    .execute(&db.pool)
    .await?;
    for expire in [true, false] {
        let (browser, session_hash) = browser_session(&db, Some(account), config.clone()).await?;
        let (status, html) = get_page(&browser, &fields).await?;
        assert_eq!(status, StatusCode::OK);
        let body = format!(
            "{fields}&_csrf={}&answer={}",
            "a".repeat(64),
            shown_code(&html)
        );
        let mut blocker = db.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(1889)")
            .execute(&mut *blocker)
            .await?;
        if expire {
            sqlx::query("UPDATE web_sessions SET absolute_expires_at=clock_timestamp()+interval '1 second' WHERE id_hash=$1")
                .bind(&session_hash).execute(&db.pool).await?;
        }
        let (response, wait) = tokio::join!(post_page(&browser, body), async {
            let result = super::oauth_tests::expire_browser_while_blocked(
                &db.pool,
                &mut blocker,
                &session_hash,
                expire,
            )
            .await;
            blocker.rollback().await?;
            result
        });
        wait?;
        let completed: bool = sqlx::query_scalar(
            "SELECT completed_at IS NOT NULL FROM native_login_challenges WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(completed, !expire);
        assert_eq!(
            response?.status(),
            if expire {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::FOUND
            },
        );
    }
    db.close().await
}

#[tokio::test]
async fn postgres_token_challenges_only_clients_with_usable_callbacks() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let (account, _) = db.account().await?;
    for (index, redirect) in [
        "https://client.example.test/callback",
        "http://[::1]:41000/callback",
    ]
    .into_iter()
    .enumerate()
    {
        let mut oauth = oauth();
        oauth.clients[0].redirect_uris = vec![redirect.into()];
        let mut authorization = authorization();
        authorization.redirect_uri = redirect.into();
        let make_request = |code| TokenRequest {
            code,
            redirect_uri: redirect.into(),
            grant_type: "authorization_code".into(),
            client_id: "native-test".into(),
            code_verifier: VERIFIER.into(),
            ..Default::default()
        };
        let approve = || authorize(&db.pool, &oauth, account, &authorization);
        let mut policy = policy();
        policy.source_attempts = 2;
        let peer = Extension(ConnectInfo(SocketAddr::new(
            source(100 + u8::try_from(index)?),
            40000,
        )));
        let enabled = token_routes_with(db.pool.clone(), oauth.clone(), policy.clone()).layer(peer);
        let control = make_request(approve().await?);
        assert_eq!(
            post_token(&enabled, form(&control)).await?.0,
            StatusCode::OK
        );

        let pending = make_request(approve().await?);
        // Main refuses a challenge it could not complete without binding one.
        let (status, body, _) = post_token(&enabled, form(&pending)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(body["error"], "invalid_grant");
        let untouched: bool = sqlx::query_scalar("SELECT used_at IS NULL AND NOT EXISTS(SELECT FROM native_login_challenges n WHERE n.code_hash=c.code_hash) FROM oauth_authorization_codes c WHERE code_hash=$1")
            .bind(hash(&pending.code)).fetch_one(&db.pool).await?;
        assert!(untouched);

        let disabled =
            token_routes_with(db.pool.clone(), oauth.clone(), ChallengeConfig::default());
        assert_eq!(
            post_token(&disabled, form(&make_request(approve().await?)))
                .await?
                .0,
            StatusCode::OK
        );

        // Keep the original redirect. A separate registered IPv4 callback
        // makes the same grant usable on another router over the same DB.
        let without_callback = oauth.clone();
        oauth.clients[0].redirect_uris.push(REDIRECT.into());
        let enabled = token_routes_with(db.pool.clone(), oauth.clone(), policy.clone()).layer(peer);
        let (status, body, _) = post_token(&enabled, form(&pending)).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (id, _) = challenge_of(&body);
        let (_, session_hash) = browser_session(&db, Some(account), policy.clone()).await?;
        let browser = browser_routes_with(db.pool.clone(), oauth.clone(), policy.clone())
            .layer(Extension(Browser {
                account: Some(account),
                language: "en".into(),
                csrf: "a".repeat(64),
                login_enabled: true,
            }))
            .layer(Extension(BrowserProof {
                session_hash,
                mfa_grant_hash: None,
            }));
        let (status, _) = get_page(
            &browser,
            &attempt_query(&id, "http://127.0.0.1:50123/unregistered", STATE),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let proof = proof_of(&complete_in_browser(&browser, &id).await?);
        let retry = TokenRequest {
            challenge_id: Some(id),
            challenge_token: Some(proof),
            ..pending
        };
        let removed = token_routes_with(db.pool.clone(), without_callback, policy).layer(peer);
        assert_eq!(
            post_token(&removed, form(&retry)).await?.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(post_token(&enabled, form(&retry)).await?.0, StatusCode::OK);
        assert_eq!(
            post_token(&enabled, form(&retry)).await?.0,
            StatusCode::BAD_REQUEST
        );
    }
    db.close().await
}

#[tokio::test]
async fn postgres_retry_rolls_back_if_code_expires_before_consumption() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let config = policy();
    let (account, email) = db.account().await?;
    let (input, id) = challenged(&db, &config, account, &email).await?;
    let browser = browser_app(&db, Some(account), config.clone()).await?;
    let proof = proof_of(&complete_in_browser(&browser, &id.to_string()).await?);
    let retry = TokenRequest {
        challenge_id: Some(id.to_string()),
        challenge_token: Some(proof),
        ..input
    };
    sqlx::query("CREATE FUNCTION close_code_window() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN UPDATE oauth_authorization_codes SET expires_at=clock_timestamp() WHERE account_id=NEW.account_id AND used_at IS NULL; RETURN NEW; END $$")
        .execute(&db.pool).await?;
    sqlx::query("CREATE TRIGGER close_code_window BEFORE INSERT ON oauth_security_events FOR EACH ROW WHEN (NEW.event='native_challenge_redeemed') EXECUTE FUNCTION close_code_window()")
        .execute(&db.pool).await?;
    let token = token_app(&db, config, source(9));
    assert_eq!(
        post_token(&token, form(&retry)).await?.0,
        StatusCode::BAD_REQUEST
    );
    let unconsumed: bool = sqlx::query_scalar("SELECT n.consumed_at IS NULL AND c.used_at IS NULL AND NOT EXISTS(SELECT 1 FROM oauth_token_families f WHERE f.account_id=c.account_id) FROM native_login_challenges n JOIN oauth_authorization_codes c USING(code_hash) WHERE n.id=$1")
        .bind(id).fetch_one(&db.pool).await?;
    assert!(unconsumed);
    sqlx::query("DROP TRIGGER close_code_window ON oauth_security_events")
        .execute(&db.pool)
        .await?;
    assert_eq!(post_token(&token, form(&retry)).await?.0, StatusCode::OK);
    db.close().await
}
