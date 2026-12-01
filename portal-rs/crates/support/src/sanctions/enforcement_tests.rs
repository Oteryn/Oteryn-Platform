use super::*;
use axum::body::to_bytes;
use oteryn_internal_api::guard::{Binding, Identity};
use sqlx::postgres::PgPoolOptions;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../../docs/contracts/fixtures/game-enforcement-wire-v1/",
            $name
        ))
    };
}
const STREAM_REQUEST: &[u8] = fixture!("stream-request.json");
const STREAM_PAGE: &[u8] = fixture!("stream-page.json");
const STREAM_EMPTY: &[u8] = fixture!("stream-empty.json");
const COMMAND_APPLY: &[u8] = fixture!("command-apply.json");
const COMMAND_REVOKE: &[u8] = fixture!("command-revoke.json");
const READ_REQUEST: &[u8] = fixture!("read-request.json");
const RESULT_APPLIED: &[u8] = fixture!("result-applied.json");
const RESULT_REVOKED: &[u8] = fixture!("result-revoked.json");
const RESULT_ACK: &[u8] = fixture!("result-ack.json");
const RECONCILE_REQUEST: &[u8] = fixture!("reconcile-request.json");
const RECONCILE_PAGE: &[u8] = fixture!("reconcile-page.json");

const READER: &str = "enforcement-reader.game.example.invalid";
const RESULTS: &str = "enforcement-results.game.example.invalid";
const OTHER: &str = "other.game.example.invalid";

/// Fixture ids `019a0000-0000-7000-8000-000000000NNN`.
fn id(n: u128) -> Uuid {
    Uuid::from_u128(0x019a0000_0000_7000_8000_000000000000 + n)
}
fn apply() -> Command {
    Command {
        operation_id: id(0x101),
        sanction_stream_id: id(0x201),
        intent: Intent::Apply,
        profile: Profile::Mute,
        decision_revision: 1,
        prior_decision_revision: None,
        policy_revision: 1,
        account_id: id(0x002),
        character_id: id(0x301),
        effective_at_ms: Some(1_700_000_000_000),
        expires_at_ms: Some(1_700_003_600_000),
        reason_code: Some(7),
        decided_at_ms: 1_700_000_000_000,
        audit_ref: id(0x401),
        correlation_id: id(0x501),
    }
}
fn revoke() -> Command {
    Command {
        operation_id: id(0x102),
        intent: Intent::Revoke,
        decision_revision: 2,
        prior_decision_revision: Some(1),
        effective_at_ms: None,
        expires_at_ms: None,
        reason_code: Some(12),
        decided_at_ms: 1_700_000_900_000,
        audit_ref: id(0x402),
        correlation_id: id(0x502),
        ..apply()
    }
}
fn mute() -> Profiles {
    Profiles {
        mute: true,
        jail: false,
    }
}
fn identities() -> TestResult<Arc<IdentityMap>> {
    Ok(Arc::new(IdentityMap::new(vec![
        Binding {
            identity: Identity::san(READER)?,
            group: READER_GROUP.into(),
        },
        Binding {
            identity: Identity::san(RESULTS)?,
            group: RESULTS_GROUP.into(),
        },
        Binding {
            identity: Identity::san(OTHER)?,
            group: "OTHER_MTLS_CLIENT_IDENTITY".into(),
        },
    ])?))
}
fn on(limit: u32) -> Settings {
    Settings {
        reader_enabled: true,
        results_enabled: true,
        profiles: mute(),
        requests_per_minute: limit,
    }
}
fn lazy_pool() -> TestResult<PgPool> {
    Ok(PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?)
}
fn request(path: &str, body: impl Into<Body>, identity: Option<&str>) -> TestResult<Request> {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.into())?;
    if let Some(san) = identity {
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
                san,
            )?));
    }
    Ok(request)
}
fn peer_of(path: &str) -> &'static str {
    if path == RESULTS_PATH {
        RESULTS
    } else {
        READER
    }
}
async fn send(
    app: &Router,
    request: TestResult<Request>,
) -> TestResult<(StatusCode, Vec<u8>, Response)> {
    let response = app.clone().oneshot(request?).await?;
    let status = response.status();
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL),
        Some(&HeaderValue::from_static("no-store, private"))
    );
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, MAX_PAGE + 1).await?.to_vec();
    if status != StatusCode::OK {
        assert!(bytes.is_empty(), "non-200 body must be empty");
    }
    Ok((status, bytes, Response::from_parts(parts, Body::empty())))
}
async fn status(app: &Router, request: TestResult<Request>) -> TestResult<StatusCode> {
    Ok(send(app, request).await?.0)
}
const ALL: [(&str, &[u8]); 4] = [
    (STREAM_PATH, STREAM_REQUEST),
    (COMMAND_PATH, READ_REQUEST),
    (RESULTS_PATH, RESULT_APPLIED),
    (RECONCILE_PATH, RECONCILE_REQUEST),
];

#[test]
fn command_bytes_and_digests_match_fixtures() -> TestResult {
    assert_eq!(apply().encode()?, COMMAND_APPLY);
    assert_eq!(revoke().encode()?, COMMAND_REVOKE);
    assert_eq!(
        digest(COMMAND_APPLY),
        "54184dd57a532cf775eb9096898f9ca22c2f258e33f5693afc3af40a3511035f"
    );
    assert_eq!(
        digest(COMMAND_REVOKE),
        "4be8fbb95a5db8bba9f01b4dd2db83823d6d645d57b4110b030ead9bd037e9cd"
    );
    assert_eq!(
        digest(RESULT_APPLIED),
        "5f97970a439dafa68c599fd3f7b8bb1384e8330e507781fd58395499ad959f5f"
    );
    // Each result's command_digest is the SHA-256 of its command fixture.
    for (result, command) in [
        (RESULT_APPLIED, COMMAND_APPLY),
        (RESULT_REVOKED, COMMAND_REVOKE),
    ] {
        let value = canonical::decode_canonical(result, MAX_RESULT, 4, &RESULT_SHAPE)?;
        let receipt = Receipt::decode(&value)?;
        assert_eq!(receipt.command_digest, digest(command));
        assert_eq!(canonical::encode(&value)?, result);
    }
    // Every fixture is compact canonical JSON with no terminal newline.
    for bytes in [
        STREAM_REQUEST,
        STREAM_PAGE,
        STREAM_EMPTY,
        READ_REQUEST,
        RESULT_ACK,
        RECONCILE_REQUEST,
        RECONCILE_PAGE,
    ] {
        let value = canonical::decode(bytes, MAX_PAGE, 4)?;
        assert_eq!(canonical::encode(&value)?, bytes);
    }
    assert_eq!(
        encode_page("oteryn.enforcement_command_stream_page.v1", vec![])?,
        STREAM_EMPTY
    );
    assert_eq!(
        encode_page(
            "oteryn.enforcement_command_stream_page.v1",
            vec![(1, COMMAND_APPLY.to_vec()), (2, COMMAND_REVOKE.to_vec())]
        )?,
        STREAM_PAGE
    );
    Ok(())
}

#[test]
fn command_rules_refuse_invalid_combinations() {
    let cases: Vec<Command> = vec![
        Command {
            prior_decision_revision: Some(1),
            ..apply()
        },
        Command {
            expires_at_ms: None,
            ..apply()
        },
        Command {
            expires_at_ms: Some(1_700_000_000_000),
            ..apply()
        },
        Command {
            reason_code: None,
            ..apply()
        },
        Command {
            reason_code: Some(0),
            ..apply()
        },
        Command {
            decision_revision: 1,
            ..revoke()
        },
        Command {
            effective_at_ms: Some(1),
            ..revoke()
        },
        Command {
            intent: Intent::Replace,
            ..revoke()
        },
        Command {
            intent: Intent::Expire,
            ..apply()
        },
        Command {
            account_id: Uuid::nil(),
            ..apply()
        },
        Command {
            character_id: Uuid::new_v4(),
            ..apply()
        },
        Command {
            policy_revision: 0,
            ..apply()
        },
        Command {
            decided_at_ms: 0,
            ..apply()
        },
    ];
    for case in cases {
        assert!(matches!(case.encode(), Err(Error::Invalid)), "{case:?}");
    }
    let expire = Command {
        intent: Intent::Expire,
        prior_decision_revision: None,
        effective_at_ms: None,
        expires_at_ms: None,
        reason_code: None,
        ..apply()
    };
    assert!(expire.encode().is_ok());
}

#[test]
fn settings_default_off_and_refuse_unknown_values() {
    assert_eq!(Settings::from_lookup(|_| None), Settings::default());
    let lookup = |pairs: &'static [(&'static str, &'static str)]| {
        Settings::from_lookup(move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        })
    };
    let enabled = lookup(&[
        ("PORTAL_GAME_ENFORCEMENT_ENABLED", "true"),
        ("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE","JAIL"]"#),
    ]);
    assert!(enabled.reader_enabled && enabled.results_enabled);
    assert!(enabled.profiles.enabled(Profile::Mute) && enabled.profiles.enabled(Profile::Jail));
    assert_eq!(enabled.requests_per_minute, 1200);
    assert!(!lookup(&[("PORTAL_GAME_ENFORCEMENT_ENABLED", "TRUE")]).reader_enabled);
    for (key, value) in [
        ("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE","BAN"]"#),
        ("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE","MUTE"]"#),
        ("PORTAL_GAME_ENFORCEMENT_PROFILES", r#""MUTE""#),
        ("PORTAL_GAME_ENFORCEMENT_REQUESTS_PER_MINUTE", "0"),
        ("PORTAL_GAME_ENFORCEMENT_REQUESTS_PER_MINUTE", "6001"),
        ("PORTAL_GAME_ENFORCEMENT_REQUESTS_PER_MINUTE", "060"),
    ] {
        let settings = Settings::from_lookup(|k| match k {
            "PORTAL_GAME_ENFORCEMENT_ENABLED" => Some("true".into()),
            k if k == key => Some(value.into()),
            _ => None,
        });
        assert!(
            !settings.reader_enabled && !settings.results_enabled,
            "{key}={value}"
        );
        assert_eq!(settings.profiles, Profiles::default());
    }
}

#[tokio::test]
async fn qualified_staff_browser_requires_policy_before_mounting() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    for value in [None, Some("0"), Some("-1"), Some("wrong"), Some("9")] {
        let lookup = |key: &str| match key {
            "OTERYN_ADMIN_PANEL" | "PORTAL_GAME_ENFORCEMENT_ENABLED" => Some("true".to_owned()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".to_owned()),
            "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("x".repeat(32)),
            "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => Some("https://portal.test/unsubscribe".to_owned()),
            "PORTAL_GAME_ENFORCEMENT_POLICY_REVISION" => value.map(str::to_owned),
            _ => None,
        };
        let router = |profiles| {
            crate::tickets::staff::compose_support_router(
                pool.clone(),
                "https://portal.test",
                &lookup,
                Some(profiles),
            )
        };
        assert!(router(Profiles::default()).is_ok());
        let result = router(mute());
        if value == Some("9") {
            assert!(result.is_ok());
        } else {
            assert!(matches!(result, Err(error) if error.is::<MissingPolicyRevision>()));
        }
    }
    assert!(
        validate_browser_policy(mute(), &|key| (key == "OTERYN_ADMIN_CONSOLE")
            .then(|| "true".into()))
        .is_ok()
    );
    Ok(())
}

#[tokio::test]
async fn staff_issuer_requires_positive_policy_revision() -> TestResult {
    let pool = lazy_pool()?;
    let issuer = |configured: Option<&str>| {
        StaffIssuer::configured_from(pool.clone(), mute(), &|key| match key {
            "PORTAL_GAME_ENFORCEMENT_POLICY_REVISION" => configured.map(str::to_owned),
            _ => None,
        })
    };
    assert_eq!(
        issuer(Some("9")).map(|issuer| issuer.policy_revision),
        Some(9)
    );
    for invalid in [
        None,
        Some(""),
        Some("zero"),
        Some("0"),
        Some("-1"),
        Some("9223372036854775808"),
    ] {
        assert!(issuer(invalid).is_none(), "{invalid:?}");
    }
    Ok(())
}

/// Guard order 1: flag off or group not configured is 503 before identity or body.
#[tokio::test]
async fn refusal_flag_off_or_unconfigured_is_503_first() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let off = router(lazy_pool()?, Settings::default(), identities()?);
    let unconfigured = router(lazy_pool()?, on(1200), Arc::new(IdentityMap::default()));
    for app in [&off, &unconfigured] {
        for (path, _) in ALL {
            for identity in [None, Some(peer_of(path)), Some(OTHER)] {
                assert_eq!(
                    status(app, request(path, "not json", identity)).await?,
                    StatusCode::SERVICE_UNAVAILABLE
                );
            }
        }
    }
    // Each group has its own switch.
    let reader_only = router(
        lazy_pool()?,
        Settings {
            results_enabled: false,
            ..on(1200)
        },
        identities()?,
    );
    assert_eq!(
        status(
            &reader_only,
            request(RESULTS_PATH, RESULT_APPLIED, Some(RESULTS))
        )
        .await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        status(&reader_only, request(STREAM_PATH, "{}", Some(READER))).await?,
        StatusCode::BAD_REQUEST
    );
    Ok(())
}

/// Guard order 2: wrong, missing or header-only identity, and the other group's identity.
#[tokio::test]
async fn refusal_wrong_identity_or_scope_is_401() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let app = router(lazy_pool()?, on(1200), identities()?);
    for (path, body) in ALL {
        let foreign = if path == RESULTS_PATH {
            READER
        } else {
            RESULTS
        };
        for identity in [None, Some(OTHER), Some(foreign)] {
            assert_eq!(
                status(&app, request(path, body, identity)).await?,
                StatusCode::UNAUTHORIZED,
                "{path} {identity:?}"
            );
        }
        let mut spoofed = request(path, body, None)?;
        for name in ["x-client-san", "ssl-client-s-dn", "x-forwarded-client-cert"] {
            spoofed
                .headers_mut()
                .insert(name, HeaderValue::from_static(READER));
        }
        assert_eq!(status(&app, Ok(spoofed)).await?, StatusCode::UNAUTHORIZED);
    }
    Ok(())
}

/// Guard order 3: the per-group budget counts malformed bodies and precedes transport.
#[tokio::test]
async fn refusal_budget_precedes_transport_and_counts_malformed() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let app = router(lazy_pool()?, on(1), identities()?);
    assert_eq!(
        status(&app, request(STREAM_PATH, "{", Some(READER))).await?,
        StatusCode::BAD_REQUEST
    );
    let mut bad_transport = request(COMMAND_PATH, "{", Some(READER))?;
    bad_transport
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    let (code, _, response) = send(&app, Ok(bad_transport)).await?;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        response.headers().get(header::RETRY_AFTER),
        Some(&HeaderValue::from_static("60"))
    );
    // The results group has its own budget; unauthenticated peers spend none.
    assert_eq!(
        status(&app, request(RESULTS_PATH, "x", Some(OTHER))).await?,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(&app, request(RESULTS_PATH, "x", Some(RESULTS))).await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status(&app, request(RESULTS_PATH, "x", Some(RESULTS))).await?,
        StatusCode::TOO_MANY_REQUESTS
    );
    Ok(())
}

/// Guard order 4 and §1.4: transport, size limits and malformed bodies are 400.
#[tokio::test]
async fn refusal_transport_size_and_malformed_body_is_400() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let app = router(lazy_pool()?, on(6000), identities()?);
    for (path, body) in ALL {
        let peer = Some(peer_of(path));
        let mut cases = Vec::new();
        let mut typed = request(path, body, peer)?;
        typed.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        cases.push(typed);
        let mut twice = request(path, body, peer)?;
        twice.headers_mut().append(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        cases.push(twice);
        let mut chunked = request(path, body, peer)?;
        chunked.headers_mut().insert(
            header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        cases.push(chunked);
        let mut gzip = request(path, body, peer)?;
        gzip.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        cases.push(gzip);
        cases.push(request(&format!("{path}?a=1"), body, peer)?);
        let bound = if path == RESULTS_PATH {
            MAX_RESULT
        } else {
            256
        };
        let mut declared = request(path, vec![b' '; bound + 1], peer)?;
        declared
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(bound + 1));
        cases.push(declared);
        cases.push(request(path, vec![b' '; bound + 1], peer)?);
        for case in cases {
            assert_eq!(
                status(&app, Ok(case)).await?,
                StatusCode::BAD_REQUEST,
                "{path}"
            );
        }
    }
    let page_cases = |schema: &str| {
        vec![
            String::new(),
            "[]".into(),
            r#"{"schema":"other","after":null,"limit":1}"#.into(),
            format!(r#"{{"schema":"{schema}","after":null}}"#),
            format!(r#"{{"schema":"{schema}","after":null,"limit":0}}"#),
            format!(r#"{{"schema":"{schema}","after":null,"limit":501}}"#),
            format!(r#"{{"schema":"{schema}","after":null,"limit":1.0}}"#),
            format!(r#"{{"schema":"{schema}","after":null,"limit":1e2}}"#),
            format!(r#"{{"schema":"{schema}","after":null,"limit":"1"}}"#),
            format!(r#"{{"schema":"{schema}","after":null,"limit":1,"limit":2}}"#),
            format!(r#"{{"schema":"{schema}","after":null,"limit":1,"extra":1}}"#),
            format!(r#"{{"schema":"{schema}","after":"v1:0","limit":1}}"#),
            format!(r#"{{"schema":"{schema}","after":"v1:01","limit":1}}"#),
            format!(r#"{{"schema":"{schema}","after":"v2:1","limit":1}}"#),
            format!(r#"{{"schema":"{schema}","after":"v1:9223372036854775808","limit":1}}"#),
            format!(r#"{{"schema":"{schema}","after":1,"limit":1}}"#),
            format!(r#"{{"schema":"{schema}","after":null,"limit":1,"x":{{"y":{{"z":[]}}}}}}"#),
        ]
    };
    for (path, schema) in [
        (STREAM_PATH, "oteryn.enforcement_command_stream_request.v1"),
        (RECONCILE_PATH, "oteryn.enforcement_reconcile_request.v1"),
    ] {
        for body in page_cases(schema) {
            assert_eq!(
                status(&app, request(path, body.clone(), Some(READER))).await?,
                StatusCode::BAD_REQUEST,
                "{body}"
            );
        }
    }
    for body in [
        r#"{"schema":"oteryn.enforcement_command_read_request.v1"}"#,
        r#"{"schema":"oteryn.enforcement_command_read_request.v1","operation_id":"019A0000-0000-7000-8000-000000000101"}"#,
        r#"{"schema":"oteryn.enforcement_command_read_request.v1","operation_id":"019a0000-0000-4000-8000-000000000101"}"#,
        r#"{"schema":"oteryn.enforcement_command_read_request.v1","operation_id":"019a0000000070008000000000000101"}"#,
        r#"{"schema":"oteryn.enforcement_stream_request.v1","operation_id":"019a0000-0000-7000-8000-000000000101"}"#,
    ] {
        assert_eq!(
            status(&app, request(COMMAND_PATH, body, Some(READER))).await?,
            StatusCode::BAD_REQUEST,
            "{body}"
        );
    }
    // A3 is canonical: whitespace, member order, escapes and every body rule.
    let applied = std::str::from_utf8(RESULT_APPLIED)?;
    let mut results = vec![
        format!("{applied}\n"),
        applied.replacen(',', ", ", 1),
        applied.replacen("\"state\":\"APPLIED\"", "\"state\":\"\\u0041PPLIED\"", 1),
        applied.replacen(
            r#""receipt_revision":1,"state":"APPLIED""#,
            r#""state":"APPLIED","receipt_revision":1"#,
            1,
        ),
        applied.replacen(
            r#""decided_at_ms":1700000000500"#,
            r#""decided_at_ms":1700000000500,"x":1"#,
            1,
        ),
    ];
    for (from, to) in [
        (
            r#""schema":"oteryn.enforcement_result.v1""#,
            r#""schema":"oteryn.enforcement_result.v2""#,
        ),
        (
            "019a0000-0000-7000-8000-000000000101",
            "019a0000-0000-4000-8000-000000000101",
        ),
        (
            "54184dd57a532cf775eb9096898f9ca22c2f258e33f5693afc3af40a3511035f",
            "54184DD57A532CF775EB9096898F9CA22C2F258E33F5693AFC3AF40A3511035F",
        ),
        (r#""receipt_revision":1"#, r#""receipt_revision":0"#),
        (r#""receipt_revision":1"#, r#""receipt_revision":65536"#),
        (r#""result_code":"OK""#, r#""result_code":"STALE_REVISION""#),
        (r#""state":"APPLIED""#, r#""state":"UNKNOWN_TO_GAME""#),
        (
            r#""state":"APPLIED","result_code":"OK""#,
            r#""state":"REJECTED","result_code":"OK""#,
        ),
        (
            r#""state":"APPLIED","result_code":"OK""#,
            r#""state":"ACCEPTED_PENDING","result_code":"OK""#,
        ),
        (
            r#""accepted_decision_revision":1"#,
            r#""accepted_decision_revision":-1"#,
        ),
        (r#""stream_state":"ACTIVE""#, r#""stream_state":"REVOKED""#),
        (
            r#""effective_until_ms":1700003600000"#,
            r#""effective_until_ms":null"#,
        ),
        (
            r#""runtime_effect":"ONLINE_APPLIED""#,
            r#""runtime_effect":"LATER""#,
        ),
        (
            r#""capability_revision":"enforcement.1""#,
            r#""capability_revision":"Enforcement.1""#,
        ),
        (
            r#""capability_revision":"enforcement.1""#,
            r#""capability_revision":"""#,
        ),
        (r#""recovery_generation":1"#, r#""recovery_generation":0"#),
        (r#""decided_at_ms":1700000000500"#, r#""decided_at_ms":0"#),
    ] {
        assert!(applied.contains(from), "{from}");
        results.push(applied.replacen(from, to, 1));
    }
    for body in results {
        assert_ne!(body.as_bytes(), RESULT_APPLIED);
        assert_eq!(
            status(&app, request(RESULTS_PATH, body.clone(), Some(RESULTS))).await?,
            StatusCode::BAD_REQUEST,
            "{body:?}"
        );
    }
    Ok(())
}

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn new() -> TestResult<Option<Self>> {
        let db = Self::legacy().await?;
        if let Some(db) = &db {
            db.install_generation_fence().await?;
        }
        Ok(db)
    }
    async fn legacy() -> TestResult<Option<Self>> {
        let Some(db) = Self::isolated().await? else {
            return Ok(None);
        };
        sqlx::raw_sql(concat!(
            include_str!("../../../../migrations/20261105160001_t22_character_commands.sql"),
            include_str!("../../../../migrations/20261105160020_t23_restore_reconciliation.sql"),
        ))
        .execute(&db.pool)
        .await?;
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261115100001_support_enforcement_commands.sql"
        ))
        .execute(&db.pool)
        .await?;
        Ok(Some(db))
    }
    async fn isolated() -> TestResult<Option<Self>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIP enforcement wire PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        let schema = format!("enforcement_wire_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(5)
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
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    async fn seed_legacy_commands(&self) -> TestResult {
        // These two fixtures predate the active-results view. Preserve the
        // old journal layout with the same encoded command bytes and cursor.
        let mut tx = self.pool.begin().await?;
        for (position, command) in [(1_i64, apply()), (2, revoke())] {
            let bytes = command.encode()?;
            sqlx::query(
                "INSERT INTO support_enforcement_commands
                 (position,operation_id,sanction_stream_id,decision_revision,intent,profile,
                  account_id,character_id,command,command_digest)
                 VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
            )
            .bind(position)
            .bind(command.operation_id)
            .bind(command.sanction_stream_id)
            .bind(command.decision_revision)
            .bind(command.intent.as_str())
            .bind(command.profile.as_str())
            .bind(command.account_id)
            .bind(command.character_id)
            .bind(&bytes)
            .bind(digest(&bytes))
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("UPDATE support_enforcement_counter SET position=2 WHERE singleton")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn install_generation_fence(&self) -> TestResult {
        for migration in [
            include_str!(
                "../../../../migrations/20261128130659_integration_stage_enforcement_generations.sql"
            ),
            include_str!(
                "../../../../migrations/20261128130700_gap_ctl_18_enforcement_recovery.sql"
            ),
            include_str!(
                "../../../../migrations/20261128130701_integration_reconcile_enforcement_generations.sql"
            ),
            include_str!(
                "../../../../migrations/20261128134200_gap_contract_7_enforcement_result_generations.sql"
            ),
            include_str!(
                "../../../../migrations/20261128134801_integration_enforcement_result_history.sql"
            ),
        ] {
            sqlx::raw_sql(migration).execute(&self.pool).await?;
        }
        Ok(())
    }
    async fn record(&self, command: &Command) -> Result<Option<Recorded>, Error> {
        let mut tx = self.pool.begin().await?;
        let recorded = record(&mut tx, &mute(), command).await?;
        tx.commit().await?;
        Ok(recorded)
    }
    async fn count(&self, table: &str) -> TestResult<i64> {
        Ok(
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&self.pool)
                .await?,
        )
    }
    async fn cleanup(self) -> TestResult {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        self.admin.close().await;
        Ok(())
    }
}
fn result_with(from: &str, to: &str) -> String {
    let applied = String::from_utf8_lossy(RESULT_APPLIED);
    assert!(applied.contains(from), "{from}");
    applied.replacen(from, to, 1)
}

// The existing APPLY fixture is already due. Stage its Platform decision and
// leave the timer for the real Game receipt route to arm.
async fn stage_typed_apply(db: &Database, command: &Command) -> TestResult {
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale) VALUES
            ($1,'target@example.invalid','fixture','active','en'),
            ($2,'actor@example.invalid','fixture','active','en') ON CONFLICT (id) DO NOTHING",
    )
    .bind(command.account_id)
    .bind(id(1))
    .execute(&db.pool)
    .await?;
    let mut tx = db.pool.begin().await?;
    assert_eq!(
        persist_platform_sanction(&mut tx, command, id(1), None)
            .await
            .map_err(|error| format!("{error:?}"))?,
        1
    );
    persist_typed_decision(&mut tx, command).await?;
    assert!(record(&mut tx, &mute(), command).await?.is_some());
    tx.commit().await?;
    Ok(())
}

async fn confirmation(
    app: &Router,
    command: &[u8],
    state: &str,
    generation: u64,
) -> TestResult<StatusCode> {
    let bytes = receipt_bytes(command, state, generation, |_| {})?;
    status(app, request(RESULTS_PATH, bytes, Some(RESULTS))).await
}

pub(crate) fn receipt_bytes(
    command: &[u8],
    state: &str,
    generation: u64,
    adjust: impl FnOnce(&mut serde_json::Value),
) -> TestResult<Vec<u8>> {
    let decision: serde_json::Value = serde_json::from_slice(command)?;
    let mut receipt: serde_json::Value = serde_json::from_slice(RESULT_APPLIED)?;
    receipt["operation_id"] = decision["operation_id"].clone();
    receipt["sanction_stream_id"] = decision["sanction_stream_id"].clone();
    receipt["command_digest"] = serde_json::json!(digest(command));
    receipt["state"] = serde_json::json!(state);
    receipt["recovery_generation"] = serde_json::json!(generation);
    receipt["accepted_decision_revision"] = decision["decision_revision"].clone();
    receipt["effective_until_ms"] = decision["expires_at_ms"].clone();
    adjust(&mut receipt);
    let Shape::Object(fields) = RESULT_SHAPE else {
        return Err("expected receipt object".into());
    };
    let ordered = fields
        .iter()
        .map(|(key, _)| {
            Ok((
                (*key).to_owned(),
                serde_json::from_value(receipt[*key].take())?,
            ))
        })
        .collect::<Result<Vec<_>, serde_json::Error>>()?;
    Ok(canonical::encode(&Value::Object(ordered)).map_err(|_| "receipt encoding")?)
}

pub(crate) async fn stage_refused_replace(
    pool: &PgPool,
    actor: Uuid,
    position: i64,
    prior: &[u8],
) -> TestResult<Vec<u8>> {
    use oteryn_admin::console::enforcement::Reason;

    let command: serde_json::Value = serde_json::from_slice(prior)?;
    let target = Target {
        account: serde_json::from_value(command["account_id"].clone())?,
        character: serde_json::from_value(command["character_id"].clone())?,
        name: "Fixture".into(),
    };
    let replacement = Uuid::now_v7();
    let journal = BrowserJournal {
        profiles: mute(),
        policy_revision: Some(9),
        authority: None,
    };
    let mut tx = pool.begin().await?;
    journal
        .submit(
            &mut tx,
            &target,
            Decision {
                actor,
                profile: BrowserProfile::Mute,
                action: Action::Replace,
                operation: replacement,
                version: position,
                minutes: Some(15),
                reason: Reason::RuleViolation,
            },
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
    tx.commit().await?;
    let bytes = read_command(pool, replacement)
        .await?
        .ok_or("missing replacement")?;
    let refusal = receipt_bytes(&bytes, "REJECTED", 1, |receipt| {
        receipt["accepted_decision_revision"] = command["decision_revision"].clone();
        receipt["effective_until_ms"] = command["expires_at_ms"].clone();
        receipt["result_code"] = "CAPABILITY_CONFLICT".into();
        receipt["runtime_effect"] = "NONE".into();
    })?;
    ingest_test_receipt(pool, &refusal).await?;
    Ok(bytes)
}

#[tokio::test]
async fn typed_expiry_keeps_the_confirmed_policy_revision_on_postgres() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::isolated().await?.ok_or("PostgreSQL required")?;
    oteryn_db::migrate(&db.pool).await?;
    let game = router(db.pool.clone(), on(60), identities()?);
    for policy_revision in [1, 9] {
        let command = Command {
            operation_id: Uuid::now_v7(),
            sanction_stream_id: Uuid::now_v7(),
            character_id: Uuid::now_v7(),
            policy_revision,
            ..apply()
        };
        stage_typed_apply(&db, &command).await?;
        let expiry_commands = || {
            sqlx::query_scalar::<_, Vec<u8>>(
                "SELECT command FROM support_enforcement_commands
                 WHERE sanction_stream_id=$1 AND intent='EXPIRE'",
            )
            .bind(command.sanction_stream_id)
            .fetch_all(&db.pool)
        };
        Expiry::new(db.pool.clone(), mute()).clean().await?;
        assert!(expiry_commands().await?.is_empty());
        let apply_bytes = command.encode()?;
        assert_eq!(
            confirmation(&game, &apply_bytes, "APPLIED", 1).await?,
            StatusCode::OK
        );
        let generation = if policy_revision == 9 {
            let event = Uuid::now_v7();
            let mut tx = db.pool.begin().await?;
            insert_restore_notice(&mut tx, event, 1, 2).await?;
            assert_eq!(reopen_in_tx(&mut tx, event, 1, 2).await?, 2);
            tx.commit().await?;
            Expiry::new(db.pool.clone(), mute()).clean().await?;
            assert!(expiry_commands().await?.is_empty());
            assert_eq!(
                confirmation(&game, &apply_bytes, "APPLIED", 1).await?,
                StatusCode::CONFLICT
            );
            assert_eq!(
                confirmation(&game, &apply_bytes, "APPLIED", 2).await?,
                StatusCode::OK
            );
            2
        } else {
            1
        };
        Expiry::new(db.pool.clone(), Profiles::default())
            .clean()
            .await?;
        assert!(expiry_commands().await?.is_empty());

        Expiry::new(db.pool.clone(), mute()).clean().await?;
        assert_eq!(
            confirmation(&game, &apply_bytes, "APPLIED", generation).await?,
            StatusCode::OK
        );
        Expiry::new(db.pool.clone(), mute()).clean().await?;
        let rows = expiry_commands().await?;
        assert_eq!(rows.len(), 1);
        let expired: serde_json::Value = serde_json::from_slice(&rows[0])?;
        assert_eq!(expired["decision_revision"], command.decision_revision);
        assert_eq!(expired["policy_revision"], policy_revision);
        let (_, bytes, _) = send(&game, request(STREAM_PATH, STREAM_REQUEST, Some(READER))).await?;
        let page: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert!(
            page["items"]
                .as_array()
                .ok_or("missing stream items")?
                .contains(&expired)
        );
        let id = expired["operation_id"].as_str().ok_or("operation id")?;
        let query = format!(
            r#"{{"schema":"oteryn.enforcement_command_read_request.v1","operation_id":"{id}"}}"#
        );
        assert_eq!(
            send(&game, request(COMMAND_PATH, query, Some(READER)))
                .await?
                .1,
            rows[0]
        );
    }
    db.cleanup().await
}

#[tokio::test]
async fn wrong_policy_expiry_recovers_current_receipts_on_postgres() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::isolated().await?.ok_or("PostgreSQL required")?;
    oteryn_db::migrate(&db.pool).await?;
    let game = router(db.pool.clone(), on(6000), identities()?);
    for (typed, failed_policy, result_code, recovers) in [
        (false, 1, "CAPABILITY_CONFLICT", true),
        (true, 9, "CAPABILITY_CONFLICT", false),
        (true, 1, "STALE_REVISION", false),
        (true, 1, "CAPABILITY_CONFLICT", true),
    ] {
        let decision = Command {
            operation_id: Uuid::now_v7(),
            sanction_stream_id: Uuid::now_v7(),
            character_id: Uuid::now_v7(),
            policy_revision: 9,
            ..apply()
        };
        if typed {
            stage_typed_apply(&db, &decision).await?;
        } else {
            assert!(db.record(&decision).await?.is_some());
        }
        let apply_bytes = decision.encode()?;
        assert_eq!(
            confirmation(&game, &apply_bytes, "APPLIED", 1).await?,
            StatusCode::OK
        );
        let wrong = Command {
            operation_id: Uuid::now_v7(),
            intent: Intent::Expire,
            policy_revision: failed_policy,
            effective_at_ms: None,
            expires_at_ms: None,
            reason_code: None,
            ..decision.clone()
        };
        let mut tx = db.pool.begin().await?;
        // Simulate the deployed writer which consumed its timer on publication.
        sqlx::query("UPDATE support_character_enforcement_decisions SET reconcile_at_ms=NULL WHERE operation_id=$1")
            .bind(decision.operation_id).execute(&mut *tx).await?;
        assert!(record(&mut tx, &mute(), &wrong).await?.is_some());
        tx.commit().await?;
        let original = wrong.encode()?;
        let receipt = |generation| {
            receipt_bytes(&original, "REJECTED", generation, |receipt| {
                receipt["result_code"] = result_code.into();
                receipt["effective_until_ms"] = decision.expires_at_ms.into();
                receipt["runtime_effect"] = "NONE".into();
            })
        };
        let initial_refusal = receipt(1)?;
        assert_eq!(
            status(
                &game,
                request(RESULTS_PATH, initial_refusal.clone(), Some(RESULTS))
            )
            .await?,
            StatusCode::OK
        );

        let generation = if typed && recovers {
            let mut tx = db.pool.begin().await?;
            let event = Uuid::now_v7();
            insert_restore_notice(&mut tx, event, 1, 2).await?;
            assert!(reopen_in_tx(&mut tx, event, 1, 2).await? >= 2);
            tx.commit().await?;
            assert_eq!(
                status(
                    &game,
                    request(RESULTS_PATH, initial_refusal.clone(), Some(RESULTS))
                )
                .await?,
                StatusCode::CONFLICT
            );
            assert_eq!(
                status(&game, request(RESULTS_PATH, receipt(2)?, Some(RESULTS))).await?,
                StatusCode::OK
            );
            2
        } else {
            1
        };
        let copies = || {
            sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT command FROM support_enforcement_commands WHERE sanction_stream_id=$1 AND intent='EXPIRE'
             ORDER BY position",
        ).bind(decision.sanction_stream_id).fetch_all(&db.pool)
        };

        let off = WrongPolicyExpiry::new(db.pool.clone(), Profiles::default());
        off.clean().await?;
        assert_eq!(copies().await?, vec![original.clone()]);
        let recovery = || WrongPolicyExpiry::new(db.pool.clone(), mute());
        recovery().clean().await?;
        if generation == 2 {
            assert_eq!(copies().await?, vec![original.clone()]);
            assert_eq!(
                confirmation(&game, &apply_bytes, "APPLIED", 2).await?,
                StatusCode::OK
            );
        }
        let first = recovery();
        let second = recovery();
        let (a, b) = tokio::join!(first.clean(), second.clean());
        a?;
        b?;
        recovery().clean().await?;
        let commands = copies().await?;
        assert_eq!(commands.len(), if recovers { 2 } else { 1 });
        assert_eq!(commands[0], original);
        let saved: Vec<u8> = sqlx::query_scalar(
            "SELECT result FROM support_enforcement_results WHERE operation_id=$1",
        )
        .bind(wrong.operation_id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(saved, initial_refusal);
        if recovers {
            let corrected: serde_json::Value = serde_json::from_slice(&commands[1])?;
            assert_eq!(corrected["policy_revision"], 9);
            assert_eq!(corrected["decision_revision"], decision.decision_revision);
            let expired = receipt_bytes(&commands[1], "EXPIRED", generation, |receipt| {
                receipt["stream_state"] = "EXPIRED".into();
                receipt["runtime_effect"] = "NONE".into();
            })?;
            assert_eq!(
                status(&game, request(RESULTS_PATH, expired, Some(RESULTS))).await?,
                StatusCode::OK
            );
            assert_eq!(
                status(
                    &game,
                    request(RESULTS_PATH, receipt(generation)?, Some(RESULTS))
                )
                .await?,
                StatusCode::OK
            );
            recovery().clean().await?;
            assert_eq!(copies().await?, commands);
        }
    }
    db.cleanup().await
}

#[tokio::test]
async fn console_decisions_use_configured_policy_revision_on_postgres() -> TestResult {
    use oteryn_admin::console::enforcement::Reason;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::isolated().await?.ok_or("PostgreSQL required")?;
    oteryn_db::migrate(&db.pool).await?;
    let prior = apply();
    stage_typed_apply(&db, &prior).await?;
    let game = router(db.pool.clone(), on(60), identities()?);
    assert_eq!(
        confirmation(&game, &prior.encode()?, "APPLIED", 1).await?,
        StatusCode::OK
    );
    let target = Target {
        account: prior.account_id,
        character: prior.character_id,
        name: "Fixture".into(),
    };
    let journal = |profiles, policy_revision| BrowserJournal {
        profiles,
        policy_revision,
        authority: None,
    };
    let replacement = || Decision {
        actor: id(1),
        profile: BrowserProfile::Mute,
        action: Action::Replace,
        operation: id(0x801),
        version: 1,
        minutes: Some(15),
        reason: Reason::RuleViolation,
    };
    for unavailable in [journal(mute(), None), journal(Profiles::default(), Some(9))] {
        let mut tx = db.pool.begin().await?;
        assert!(
            unavailable
                .restrictions(&mut tx, &target)
                .await
                .map_err(|error| format!("{error:?}"))?[0]
                .actions
                .is_empty()
        );
        assert!(matches!(
            unavailable.submit(&mut tx, &target, replacement()).await,
            Err(BrowserError::Unavailable)
        ));
        tx.commit().await?;
    }
    assert!(
        read_command(&db.pool, replacement().operation)
            .await?
            .is_none()
    );

    let active = journal(mute(), Some(9));
    let mut tx = db.pool.begin().await?;
    active
        .submit(&mut tx, &target, replacement())
        .await
        .map_err(|error| format!("{error:?}"))?;
    tx.commit().await?;
    let replace_bytes = read_command(&db.pool, replacement().operation)
        .await?
        .ok_or("missing replacement")?;
    let replaced: serde_json::Value = serde_json::from_slice(&replace_bytes)?;
    assert_eq!(replaced["policy_revision"], 9);
    assert_eq!(replaced["prior_decision_revision"], 1);
    assert_eq!(
        confirmation(&game, &replace_bytes, "REPLACED", 1).await?,
        StatusCode::OK
    );

    let restarted = journal(mute(), Some(10));
    let revoke = Decision {
        action: Action::Revoke,
        operation: id(0x802),
        version: 2,
        minutes: None,
        ..replacement()
    };
    let mut tx = db.pool.begin().await?;
    restarted
        .submit(&mut tx, &target, replacement())
        .await
        .map_err(|error| format!("{error:?}"))?;
    assert!(matches!(
        restarted
            .submit(
                &mut tx,
                &target,
                Decision {
                    minutes: Some(16),
                    ..replacement()
                }
            )
            .await,
        Err(BrowserError::Conflict)
    ));
    active
        .submit(&mut tx, &target, revoke)
        .await
        .map_err(|error| format!("{error:?}"))?;
    tx.commit().await?;
    assert_eq!(
        read_command(&db.pool, replacement().operation).await?,
        Some(replace_bytes)
    );
    let bytes = read_command(&db.pool, id(0x802))
        .await?
        .ok_or("missing revoke")?;
    let revoked: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(revoked["policy_revision"], 9);
    assert_eq!(revoked["prior_decision_revision"], 2);
    db.cleanup().await
}

#[tokio::test]
async fn routes_serve_fixture_bytes_on_postgres() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let app = router(db.pool.clone(), on(6000), identities()?);
    let call = |path: &'static str, body: &'static [u8]| request(path, body, Some(peer_of(path)));

    let (code, bytes, _) = send(&app, call(STREAM_PATH, STREAM_REQUEST)).await?;
    assert_eq!((code, bytes.as_slice()), (StatusCode::OK, STREAM_EMPTY));
    assert_eq!(
        status(&app, call(COMMAND_PATH, READ_REQUEST)).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        status(&app, call(RESULTS_PATH, RESULT_APPLIED)).await?,
        StatusCode::NOT_FOUND
    );

    let first = db.record(&apply()).await?.ok_or("not recorded")?;
    assert_eq!(first.position, 1);
    assert_eq!(first.command_digest, digest(COMMAND_APPLY));
    assert_eq!(
        db.record(&revoke()).await?.ok_or("not recorded")?.position,
        2
    );

    let (code, bytes, response) = send(&app, call(STREAM_PATH, STREAM_REQUEST)).await?;
    assert_eq!((code, bytes.as_slice()), (StatusCode::OK, STREAM_PAGE));
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static("application/json"))
    );
    let (code, bytes, _) = send(&app, call(COMMAND_PATH, READ_REQUEST)).await?;
    assert_eq!((code, bytes.as_slice()), (StatusCode::OK, COMMAND_APPLY));
    // Paging: the cursor is the last returned position; caught up is empty.
    let (_, bytes, _) = send(
        &app,
        request(
            STREAM_PATH,
            r#"{"limit":1,"after":"v1:1","schema":"oteryn.enforcement_command_stream_request.v1"}"#,
            Some(READER),
        ),
    )
    .await?;
    let mut expected =
        br#"{"schema":"oteryn.enforcement_command_stream_page.v1","items":["#.to_vec();
    expected.extend_from_slice(COMMAND_REVOKE);
    expected.extend_from_slice(br#"],"next_cursor":"v1:2"}"#);
    assert_eq!(bytes, expected);
    let (_, bytes, _) = send(
        &app,
        request(
            STREAM_PATH,
            r#"{"schema":"oteryn.enforcement_command_stream_request.v1","after":"v1:2","limit":5}"#,
            Some(READER),
        ),
    )
    .await?;
    assert_eq!(bytes, STREAM_EMPTY);
    // A cursor beyond committed history is 400 on A1 and A4.
    for (path, schema) in [
        (STREAM_PATH, "oteryn.enforcement_command_stream_request.v1"),
        (RECONCILE_PATH, "oteryn.enforcement_reconcile_request.v1"),
    ] {
        let body = format!(r#"{{"schema":"{schema}","after":"v1:3","limit":1}}"#);
        assert_eq!(
            status(&app, request(path, body, Some(READER))).await?,
            StatusCode::BAD_REQUEST
        );
    }

    let (code, bytes, _) = send(&app, call(RESULTS_PATH, RESULT_APPLIED)).await?;
    assert_eq!((code, bytes.as_slice()), (StatusCode::OK, RESULT_ACK));
    let (code, bytes, _) = send(&app, call(RECONCILE_PATH, RECONCILE_REQUEST)).await?;
    assert_eq!((code, bytes.as_slice()), (StatusCode::OK, RECONCILE_PAGE));

    // An identical republication is accepted and writes nothing.
    let (code, bytes, _) = send(&app, call(RESULTS_PATH, RESULT_APPLIED)).await?;
    assert_eq!((code, bytes.as_slice()), (StatusCode::OK, RESULT_ACK));
    assert_eq!(db.count("support_enforcement_results").await?, 1);
    let (code, bytes, _) = send(&app, call(RESULTS_PATH, RESULT_REVOKED)).await?;
    assert_eq!((code, bytes.as_slice()), (StatusCode::OK, RESULT_ACK));
    assert_eq!(db.count("support_enforcement_results").await?, 2);
    db.cleanup().await
}

/// Revision and fencing conflicts on A3: 409, 404 and 400 rules that need the command.
#[tokio::test]
async fn results_refuse_revision_and_fencing_conflicts_on_postgres() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let app = router(db.pool.clone(), on(6000), identities()?);
    let post = |body: String| request(RESULTS_PATH, body, Some(RESULTS));
    db.record(&apply()).await?;
    db.record(&revoke()).await?;
    let pending = result_with(
        r#""receipt_revision":1,"state":"APPLIED","result_code":"OK""#,
        r#""receipt_revision":1,"state":"ACCEPTED_PENDING","result_code":"PENDING_RUNTIME""#,
    );
    assert_eq!(status(&app, post(pending.clone())).await?, StatusCode::OK);
    // Changed bytes under a stored (operation_id, receipt_revision).
    assert_eq!(
        status(
            &app,
            post(pending.replacen("PENDING_RUNTIME", "PENDING_EXPIRY", 1))
        )
        .await?,
        StatusCode::BAD_REQUEST,
        "PENDING_EXPIRY needs an EXPIRE command"
    );
    let changed = pending.replacen(
        r#""decided_at_ms":1700000000500"#,
        r#""decided_at_ms":1700000000501"#,
        1,
    );
    assert_eq!(status(&app, post(changed)).await?, StatusCode::CONFLICT);
    // A command_digest that is not the stored command's.
    let foreign = result_with(r#""receipt_revision":1"#, r#""receipt_revision":2"#).replacen(
        &digest(COMMAND_APPLY),
        &digest(COMMAND_REVOKE),
        1,
    );
    assert_eq!(status(&app, post(foreign)).await?, StatusCode::CONFLICT);
    // The stream must be the command's; the state must fit the intent.
    let wrong_stream = result_with(
        "019a0000-0000-7000-8000-000000000201",
        "019a0000-0000-7000-8000-000000000299",
    );
    assert_eq!(
        status(&app, post(wrong_stream)).await?,
        StatusCode::BAD_REQUEST
    );
    let wrong_intent = result_with(r#""state":"APPLIED""#, r#""state":"REVOKED""#).replacen(
        r#""stream_state":"ACTIVE","effective_until_ms":1700003600000"#,
        r#""stream_state":"REVOKED","effective_until_ms":null"#,
        1,
    );
    assert_eq!(
        status(&app, post(wrong_intent)).await?,
        StatusCode::BAD_REQUEST
    );
    // Unknown operation.
    let unknown = result_with(
        "019a0000-0000-7000-8000-000000000101",
        "019a0000-0000-7000-8000-000000000199",
    );
    assert_eq!(status(&app, post(unknown)).await?, StatusCode::NOT_FOUND);

    for (from, to) in [
        (
            r#""accepted_decision_revision":1"#,
            r#""accepted_decision_revision":0"#,
        ),
        (
            r#""stream_state":"ACTIVE","effective_until_ms":1700003600000"#,
            r#""stream_state":"NONE","effective_until_ms":null"#,
        ),
    ] {
        let invalid =
            result_with(from, to).replacen(r#""receipt_revision":1"#, r#""receipt_revision":3"#, 1);
        assert!(invalid.contains(to));
        assert_eq!(status(&app, post(invalid)).await?, StatusCode::BAD_REQUEST);
    }

    // Terminal at receipt 3.
    let terminal = result_with(r#""receipt_revision":1"#, r#""receipt_revision":3"#);
    assert_eq!(status(&app, post(terminal.clone())).await?, StatusCode::OK);
    // A result above a stored terminal, terminal or not.
    for (state, code) in [("APPLIED", "OK"), ("ACCEPTED_PENDING", "PENDING_RUNTIME")] {
        let above = result_with(
            r#""receipt_revision":1,"state":"APPLIED","result_code":"OK""#,
            &format!(r#""receipt_revision":4,"state":"{state}","result_code":"{code}""#),
        );
        assert_eq!(status(&app, post(above)).await?, StatusCode::CONFLICT);
    }
    // A second terminal below the stored one.
    let second = result_with(
        r#""receipt_revision":1,"state":"APPLIED","result_code":"OK""#,
        r#""receipt_revision":2,"state":"REJECTED","result_code":"STALE_REVISION""#,
    );
    assert_eq!(status(&app, post(second)).await?, StatusCode::CONFLICT);
    // A late non-terminal below the terminal is history and changes nothing.
    let late = pending.replacen(r#""receipt_revision":1"#, r#""receipt_revision":2"#, 1);
    assert_eq!(status(&app, post(late)).await?, StatusCode::OK);
    assert_eq!(db.count("support_enforcement_results").await?, 3);
    let (_, bytes, _) = send(
        &app,
        request(RECONCILE_PATH, RECONCILE_REQUEST, Some(READER)),
    )
    .await?;
    let page: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(page["items"][0]["state"], "APPLIED");
    assert_eq!(page["items"][0]["receipt_revision"], 3);
    assert_eq!(
        page["items"][0]["result_digest"],
        digest(terminal.as_bytes())
    );
    assert_eq!(page["items"][1]["state"], "PENDING");
    // The journal is append only.
    assert!(
        sqlx::query("DELETE FROM support_enforcement_results")
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE support_enforcement_commands SET decision_revision=9")
            .execute(&db.pool)
            .await
            .is_err()
    );
    db.cleanup().await
}

/// Producer fences: profile flag, stream identity and revision preconditions.
#[tokio::test]
async fn record_fences_profiles_streams_and_revisions_on_postgres() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    // A profile not enabled writes no command (§6.1, E8).
    let mut tx = db.pool.begin().await?;
    assert_eq!(record(&mut tx, &Profiles::default(), &apply()).await?, None);
    let jail = Command {
        profile: Profile::Jail,
        ..apply()
    };
    assert_eq!(record(&mut tx, &mute(), &jail).await?, None);
    tx.commit().await?;
    assert_eq!(db.count("support_enforcement_commands").await?, 0);
    // A later decision on a stream that never produced a command stays local.
    assert_eq!(db.record(&revoke()).await?, None);
    assert_eq!(db.count("support_enforcement_commands").await?, 0);

    db.record(&apply()).await?;
    let fresh = |n: u128| Uuid::from_u128(0x019a0000_0000_7000_8000_000000000900 + n);
    // Reused operation id, a second APPLY, or a changed profile or target.
    let reused = Command {
        sanction_stream_id: fresh(1),
        ..apply()
    };
    assert!(matches!(db.record(&reused).await, Err(Error::Conflict)));
    for case in [
        Command {
            operation_id: fresh(2),
            ..apply()
        },
        Command {
            operation_id: fresh(3),
            profile: Profile::Jail,
            ..revoke()
        },
        Command {
            operation_id: fresh(4),
            character_id: fresh(50),
            ..revoke()
        },
    ] {
        let mut tx = db.pool.begin().await?;
        let both = Profiles::parse(Some(r#"["MUTE","JAIL"]"#))?;
        assert!(matches!(
            record(&mut tx, &both, &case).await,
            Err(Error::Conflict)
        ));
    }
    // Stale precondition.
    let stale = Command {
        operation_id: fresh(5),
        decision_revision: 5,
        prior_decision_revision: Some(4),
        ..revoke()
    };
    assert!(matches!(db.record(&stale).await, Err(Error::Stale)));
    // EXPIRE names the current timed decision, once.
    let expire = |op: u128, revision: i64| Command {
        operation_id: fresh(op),
        intent: Intent::Expire,
        decision_revision: revision,
        prior_decision_revision: None,
        effective_at_ms: None,
        expires_at_ms: None,
        reason_code: None,
        ..apply()
    };
    assert!(matches!(db.record(&expire(6, 2)).await, Err(Error::Stale)));
    assert_eq!(
        db.record(&expire(7, 1))
            .await?
            .ok_or("not recorded")?
            .position,
        2
    );
    assert!(matches!(db.record(&expire(8, 1)).await, Err(Error::Stale)));
    // A gap in decision_revision (display-only N009 revisions) is allowed.
    let replace = Command {
        operation_id: fresh(9),
        intent: Intent::Replace,
        decision_revision: 4,
        prior_decision_revision: Some(1),
        effective_at_ms: Some(1_700_000_000_000),
        expires_at_ms: Some(1_700_007_200_000),
        ..revoke()
    };
    assert_eq!(
        db.record(&replace).await?.ok_or("not recorded")?.position,
        3
    );
    // Refused writes and their rollback leave no position gap.
    let committed: i64 = sqlx::query_scalar("SELECT position FROM support_enforcement_counter")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(committed, 3);
    db.cleanup().await
}

#[tokio::test]
async fn audit_w3_03_terminal_below_pending_refused_on_postgres() -> TestResult {
    let started = std::time::Instant::now();
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    db.record(&apply()).await?;
    let app = router(db.pool.clone(), on(6000), identities()?);
    let post = |body: String| request(RESULTS_PATH, body, Some(RESULTS));
    let pending = result_with(
        r#""receipt_revision":1,"state":"APPLIED","result_code":"OK""#,
        r#""receipt_revision":2,"state":"ACCEPTED_PENDING","result_code":"PENDING_RUNTIME""#,
    );
    assert_eq!(status(&app, post(pending)).await?, StatusCode::OK);
    assert_eq!(
        status(&app, post(String::from_utf8(RESULT_APPLIED.to_vec())?)).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(db.count("support_enforcement_results").await?, 1);
    let terminal = result_with(r#""receipt_revision":1"#, r#""receipt_revision":3"#);
    assert_eq!(status(&app, post(terminal)).await?, StatusCode::OK);
    let (_, bytes, _) = send(
        &app,
        request(RECONCILE_PATH, RECONCILE_REQUEST, Some(READER)),
    )
    .await?;
    let page: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(page["items"][0]["state"], "APPLIED");
    assert_eq!(page["items"][0]["receipt_revision"], 3);
    let late = result_with(
        r#""state":"APPLIED","result_code":"OK""#,
        r#""state":"ACCEPTED_PENDING","result_code":"PENDING_RUNTIME""#,
    );
    assert_eq!(status(&app, post(late)).await?, StatusCode::OK);
    db.cleanup().await?;
    eprintln!(
        "audit_w3_03_terminal_below_pending_refused_on_postgres duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

async fn insert_restore_notice(
    tx: &mut Transaction<'_, Postgres>,
    event: Uuid,
    restored: u64,
    generation: u64,
) -> TestResult {
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
        .fetch_one(&mut **tx)
        .await?;
    let notice = format!(
        r#"{{"contract_version":1,"operation":"PublishGameRestoreNoticeV1","source_authority":"oteryn-game/restore","restore_event_id":"{event}","restored_generation":"{restored}","new_recovery_generation":"{generation}","restore_point":"1792757050","backup_label":"game-pitr-2026-10-23T12:04Z"}}"#
    );
    sqlx::query("INSERT INTO character_restore_notices(restore_event_id, notice_json, new_recovery_generation) VALUES ($1, $2, $3)")
        .bind(event)
        .bind(notice)
        .bind(format!("{generation:020}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[tokio::test]
async fn receipt_below_committed_restore_generation_conflicts_on_postgres() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    db.record(&apply()).await?;
    let mut tx = db.pool.begin().await?;
    insert_restore_notice(&mut tx, id(0x601), 1, 2).await?;
    tx.commit().await?;
    let app = router(db.pool.clone(), on(6000), identities()?);
    let result = status(&app, request(RESULTS_PATH, RESULT_APPLIED, Some(RESULTS))).await?;
    let count = db.count("support_enforcement_results").await?;
    db.cleanup().await?;
    assert_eq!(result, StatusCode::CONFLICT);
    assert_eq!(count, 0);
    Ok(())
}

fn receipt_at(generation: u64) -> String {
    result_with(
        r#""recovery_generation":1"#,
        &format!(r#""recovery_generation":{generation}"#),
    )
}

async fn reconcile_items(app: &Router) -> TestResult<serde_json::Value> {
    let (code, bytes, _) = send(
        app,
        request(RECONCILE_PATH, RECONCILE_REQUEST, Some(READER)),
    )
    .await?;
    assert_eq!(code, StatusCode::OK);
    let page: serde_json::Value = serde_json::from_slice(&bytes)?;
    Ok(page["items"].clone())
}

#[tokio::test]
async fn restore_reopens_inclusive_generation_and_keeps_receipt_history() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::legacy().await?.ok_or("PostgreSQL required")?;
    db.seed_legacy_commands().await?;
    let lost = receipt_at(2);
    // Backfill legacy A3 bytes, including a late receipt that never changed
    // the authoritative state of the revoke.
    let revoked = std::str::from_utf8(RESULT_REVOKED)?;
    let preserved = revoked.replace(r#""receipt_revision":1"#, r#""receipt_revision":2"#);
    let late = revoked
        .replace(
            r#""state":"REVOKED","result_code":"OK""#,
            r#""state":"ACCEPTED_PENDING","result_code":"PENDING_RUNTIME""#,
        )
        .replace(r#""recovery_generation":1"#, r#""recovery_generation":2"#);
    for (command, revision, state, raw) in [
        (apply(), 1, "APPLIED", lost.as_bytes()),
        (revoke(), 2, "REVOKED", preserved.as_bytes()),
        (revoke(), 1, "ACCEPTED_PENDING", late.as_bytes()),
    ] {
        sqlx::query(
            "INSERT INTO support_enforcement_results
            (operation_id, receipt_revision, state, terminal, result, result_digest)
            VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(command.operation_id)
        .bind(revision)
        .bind(state)
        .bind(state != "ACCEPTED_PENDING")
        .bind(raw)
        .bind(digest(raw))
        .execute(&db.pool)
        .await?;
    }
    db.install_generation_fence().await?;
    let app = router(db.pool.clone(), on(6000), identities()?);
    let original = reconcile_items(&app).await?;
    assert_eq!(original[0]["result_digest"], digest(lost.as_bytes()));
    assert_eq!(original[1]["state"], "REVOKED");
    assert_eq!(original[1]["result_digest"], digest(preserved.as_bytes()));

    let first = id(0x601);
    let second = id(0x602);
    for (event, restored, new) in [(first, 2, 3), (second, 3, 4)] {
        let mut tx = db.pool.begin().await?;
        insert_restore_notice(&mut tx, event, restored, new).await?;
        assert_eq!(reopen_in_tx(&mut tx, event, restored, new).await?, 1);
        assert_eq!(outstanding_count_in_tx(&mut tx, event).await?, 1);
        tx.commit().await?;
    }
    let reopened = reconcile_items(&app).await?;
    assert_eq!(reopened[0]["state"], "PENDING");
    assert!(reopened[0]["receipt_revision"].is_null());
    assert!(reopened[0]["result_digest"].is_null());
    assert_eq!(reopened[1], original[1]);

    let post = |body| request(RESULTS_PATH, body, Some(RESULTS));
    for old in [lost.clone(), receipt_at(3)] {
        assert_eq!(status(&app, post(old)).await?, StatusCode::CONFLICT);
    }
    let replacement = receipt_at(4);
    for _ in 0..2 {
        let (code, bytes, _) = send(&app, post(replacement.clone())).await?;
        assert_eq!((code, bytes.as_slice()), (StatusCode::OK, RESULT_ACK));
    }
    let changed = replacement.replacen("1700000000500", "1700000000501", 1);
    assert_eq!(status(&app, post(changed)).await?, StatusCode::CONFLICT);
    let current = reconcile_items(&app).await?;
    assert_eq!(current[0]["receipt_revision"], 1);
    assert_eq!(current[0]["result_digest"], digest(replacement.as_bytes()));
    assert_eq!(current[1], original[1]);
    assert_eq!(
        db.count("support_enforcement_replacement_results").await?,
        1
    );
    let history: (i64, Vec<u8>) = sqlx::query_as(
        "SELECT recovery_generation, result FROM support_enforcement_results WHERE operation_id=$1",
    )
    .bind(apply().operation_id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(history, (2, lost.into_bytes()));
    assert!(
        sqlx::query("DELETE FROM support_enforcement_replacement_results")
            .execute(&db.pool)
            .await
            .is_err()
    );

    let mut retry = db.pool.begin().await?;
    assert_eq!(reopen_in_tx(&mut retry, second, 3, 4).await?, 1);
    for event in [first, second] {
        assert_eq!(outstanding_count_in_tx(&mut retry, event).await?, 0);
    }
    retry.commit().await?;
    assert_eq!(reconcile_items(&app).await?, current);
    db.cleanup().await
}

// Poll PostgreSQL's lock graph until the named statement is blocked by the
// given transaction. The timeout only bounds a failure.
async fn wait_for_waiter(pool: &PgPool, blocker: i32, prefix: &str) -> TestResult<i32> {
    Ok(tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let pid: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity
                 WHERE starts_with(query, $1) AND $2=ANY(pg_blocking_pids(pid)) LIMIT 1",
            )
            .bind(prefix)
            .bind(blocker)
            .fetch_optional(pool)
            .await?;
            if let Some(pid) = pid {
                return Ok::<_, sqlx::Error>(pid);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??)
}

#[tokio::test]
async fn receipt_and_notice_serialize_on_the_restore_lock() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    db.record(&apply()).await?;
    let app = router(db.pool.clone(), on(6000), identities()?);

    // Result first: hold A3 behind a command lock after it acquires FOR SHARE.
    let mut command_lock = db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *command_lock)
        .await?;
    sqlx::query(
        "SELECT operation_id FROM support_enforcement_commands WHERE operation_id=$1 FOR UPDATE",
    )
    .bind(apply().operation_id)
    .fetch_one(&mut *command_lock)
    .await?;
    let result = status(&app, request(RESULTS_PATH, RESULT_APPLIED, Some(RESULTS)));
    let restore = async {
        let result_pid = wait_for_waiter(
            &db.pool,
            blocker,
            "SELECT sanction_stream_id,intent,command_digest,",
        )
        .await?;
        let mut tx = db.pool.begin().await?;
        let event = id(0x601);
        let release_command = async {
            wait_for_waiter(
                &db.pool,
                result_pid,
                "SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE",
            )
            .await?;
            command_lock.commit().await?;
            Ok(())
        };
        tokio::try_join!(insert_restore_notice(&mut tx, event, 1, 2), release_command)?;
        assert_eq!(reopen_in_tx(&mut tx, event, 1, 2).await?, 1);
        tx.commit().await?;
        Ok(())
    };
    let (response, ()) = tokio::try_join!(result, restore)?;
    assert_eq!(response, StatusCode::OK);

    // Notice first: generation 2 is admissible until this transaction commits.
    let mut notice_tx = db.pool.begin().await?;
    let second = id(0x602);
    insert_restore_notice(&mut notice_tx, second, 2, 3).await?;
    assert_eq!(reopen_in_tx(&mut notice_tx, second, 2, 3).await?, 1);
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *notice_tx)
        .await?;
    let result = status(&app, request(RESULTS_PATH, receipt_at(2), Some(RESULTS)));
    let commit = async {
        wait_for_waiter(
            &db.pool,
            blocker,
            "SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE",
        )
        .await?;
        notice_tx.commit().await?;
        Ok(())
    };
    let (response, ()) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::try_join!(result, commit)
    })
    .await??;
    assert_eq!(response, StatusCode::CONFLICT);
    db.cleanup().await
}

#[tokio::test]
async fn results_refuse_receipts_below_the_committed_restore_generation() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let app = router(db.pool.clone(), on(6000), identities()?);
    db.record(&apply()).await?;

    let mut tx = db.pool.begin().await?;
    insert_restore_notice(&mut tx, id(0x701), 1, 2).await?;
    let restore_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    let release_notice = async {
        let blocked = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                    WHERE $1 = ANY(pg_blocking_pids(pid)))",
                )
                .bind(restore_pid)
                .fetch_one(&db.pool)
                .await?;
                if waiting {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        tx.commit().await?;
        blocked??;
        Ok(())
    };
    let (actual, ()) = tokio::try_join!(
        status(&app, request(RESULTS_PATH, RESULT_APPLIED, Some(RESULTS))),
        release_notice
    )?;
    db.cleanup().await?;
    assert_eq!(actual, StatusCode::CONFLICT);
    Ok(())
}

#[tokio::test]
async fn restore_reopens_affected_evidence_and_carries_unanswered_operations() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::legacy().await? else {
        return Ok(());
    };
    db.seed_legacy_commands().await?;
    let pending = result_with(
        r#""state":"APPLIED","result_code":"OK""#,
        r#""state":"ACCEPTED_PENDING","result_code":"PENDING_RUNTIME""#,
    );
    let previous = result_with(r#""receipt_revision":1"#, r#""receipt_revision":2"#).replacen(
        r#""recovery_generation":1"#,
        r#""recovery_generation":6"#,
        1,
    );
    // Populate the previous schema to prove migration of real receipt bytes.
    for (operation, revision, state, body) in [
        (
            apply().operation_id,
            1,
            "ACCEPTED_PENDING",
            pending.as_bytes(),
        ),
        (apply().operation_id, 2, "APPLIED", previous.as_bytes()),
        (revoke().operation_id, 1, "REVOKED", RESULT_REVOKED),
    ] {
        sqlx::query("INSERT INTO support_enforcement_results(operation_id,receipt_revision,state,terminal,result,result_digest) VALUES ($1,$2,$3,$4,$5,$6)")
            .bind(operation).bind(revision).bind(state).bind(state != "ACCEPTED_PENDING")
            .bind(body).bind(digest(body)).execute(&db.pool).await?;
    }
    db.install_generation_fence().await?;
    let app = router(db.pool.clone(), on(6000), identities()?);
    let first = id(0x701);
    let second = id(0x702);
    let third = id(0x703);
    let reconcile = || async {
        let (code, bytes, _) = send(
            &app,
            request(RECONCILE_PATH, RECONCILE_REQUEST, Some(READER)),
        )
        .await?;
        assert_eq!(code, StatusCode::OK);
        Ok::<_, Box<dyn std::error::Error>>(serde_json::from_slice::<serde_json::Value>(&bytes)?)
    };

    let mut tx = db.pool.begin().await?;
    insert_restore_notice(&mut tx, first, 2, 3).await?;
    assert_eq!(reopen_in(&mut tx, first, 2).await?, 1);
    assert_eq!(outstanding_in(&mut tx, first).await?, 1);
    tx.rollback().await?;
    assert_eq!(
        reconcile().await?["items"][0]["result_digest"],
        digest(previous.as_bytes())
    );

    let mut tx = db.pool.begin().await?;
    insert_restore_notice(&mut tx, first, 2, 3).await?;
    assert_eq!(reopen_in(&mut tx, first, 2).await?, 1);
    tx.commit().await?;
    let page = reconcile().await?;
    assert_eq!(
        page["items"][0],
        serde_json::json!({
            "operation_id": apply().operation_id,
            "sanction_stream_id": apply().sanction_stream_id,
            "state": "PENDING",
            "receipt_revision": null,
            "result_digest": null,
        })
    );
    assert_eq!(page["items"][1]["result_digest"], digest(RESULT_REVOKED));

    let post = |body: String| request(RESULTS_PATH, body, Some(RESULTS));
    // A superseded receipt cannot be acknowledged again even if its generation
    // is not below the notice floor.
    assert_eq!(
        status(&app, post(previous.clone())).await?,
        StatusCode::CONFLICT
    );
    let reused_revision = previous.replacen(
        r#""recovery_generation":6"#,
        r#""recovery_generation":3"#,
        1,
    );
    assert_eq!(
        status(&app, post(reused_revision)).await?,
        StatusCode::CONFLICT
    );
    let new_pending = pending
        .replacen(r#""receipt_revision":1"#, r#""receipt_revision":3"#, 1)
        .replacen(
            r#""recovery_generation":1"#,
            r#""recovery_generation":3"#,
            1,
        );
    assert_eq!(
        status(&app, post(new_pending.clone())).await?,
        StatusCode::OK
    );
    let mut tx = db.pool.begin().await?;
    assert_eq!(outstanding_in(&mut tx, first).await?, 1);
    insert_restore_notice(&mut tx, second, 3, 4).await?;
    assert_eq!(reopen_in(&mut tx, second, 3).await?, 1);
    tx.commit().await?;
    assert_eq!(reconcile().await?["items"][0]["state"], "PENDING");

    let mut tx = db.pool.begin().await?;
    insert_restore_notice(&mut tx, third, 4, 5).await?;
    assert_eq!(reopen_in(&mut tx, third, 4).await?, 1);
    tx.commit().await?;
    let replacement = result_with(r#""receipt_revision":1"#, r#""receipt_revision":4"#).replacen(
        r#""recovery_generation":1"#,
        r#""recovery_generation":5"#,
        1,
    );
    for _ in 0..2 {
        assert_eq!(
            status(&app, post(replacement.clone())).await?,
            StatusCode::OK
        );
    }

    let mut tx = db.pool.begin().await?;
    for event in [first, second, third] {
        assert_eq!(outstanding_in(&mut tx, event).await?, 0);
    }
    tx.commit().await?;
    let page = reconcile().await?;
    assert_eq!(page["items"][0]["state"], "APPLIED");
    assert_eq!(page["items"][0]["receipt_revision"], 4);
    assert_eq!(
        page["items"][0]["result_digest"],
        digest(replacement.as_bytes())
    );

    type EvidenceRow = (i32, i64, Vec<u8>, String, Option<Uuid>);
    let history: Vec<EvidenceRow> = sqlx::query_as(
        "SELECT receipt_revision,recovery_generation,result,result_digest,superseded_by_restore_event_id
         FROM support_enforcement_result_history WHERE operation_id=$1 ORDER BY receipt_revision",
    )
    .bind(apply().operation_id)
    .fetch_all(&db.pool)
    .await?;
    let expected = [
        (1, 1, pending, Some(first)),
        (2, 6, previous, Some(first)),
        (3, 3, new_pending, Some(second)),
        (4, 5, replacement, None),
    ]
    .map(|(revision, generation, body, event)| {
        let digest = digest(body.as_bytes());
        (revision, generation, body.into_bytes(), digest, event)
    });
    assert_eq!(history, expected);
    assert!(sqlx::query("UPDATE support_enforcement_results SET superseded_by_restore_event_id=NULL WHERE receipt_revision=2")
        .execute(&db.pool).await.is_err());
    assert!(sqlx::query("UPDATE support_enforcement_replacement_results SET result_digest=repeat('a',64) WHERE operation_id=$1 AND result_epoch=5 AND receipt_revision=4")
        .bind(apply().operation_id).execute(&db.pool).await.is_err());
    assert!(sqlx::query("UPDATE support_enforcement_result_history SET superseded_by_restore_event_id=$1 WHERE operation_id=$2 AND receipt_revision=4")
        .bind(third).bind(apply().operation_id).execute(&db.pool).await.is_err());
    db.cleanup().await
}
