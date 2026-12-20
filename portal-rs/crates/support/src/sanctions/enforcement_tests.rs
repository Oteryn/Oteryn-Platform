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
async fn staff_issuer_requires_positive_policy_revision() -> TestResult {
    let pool = lazy_pool()?;
    let notifications = Arc::new(oteryn_notify::Notifications {
        pool: pool.clone(),
        accounts: Arc::new(oteryn_notify::DenyAccounts),
        unsubscribe: oteryn_notify::Unsubscribe::new(
            vec![1; 32],
            "https://portal.example.test/unsubscribe".to_owned(),
        )
        .map_err(|error| error.to_string())?,
    });
    let issuer = |configured: Option<&str>| {
        let lookup = |key: &str| match key {
            "PORTAL_GAME_ENFORCEMENT_POLICY_REVISION" => configured.map(str::to_owned),
            _ => None,
        };
        StaffIssuer::configured_from(pool.clone(), mute(), notifications.clone(), &lookup)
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
        let Some(db) = Self::empty().await? else {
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
    async fn empty() -> TestResult<Option<Self>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIP enforcement wire PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        Ok(Some(Self::isolated(&url).await?))
    }
    async fn isolated(url: &str) -> TestResult<Self> {
        let admin = PgPoolOptions::new().max_connections(1).connect(url).await?;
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
            .connect(url)
            .await?;
        Ok(Self {
            pool,
            admin,
            schema,
        })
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
            include_str!(
                "../../../../migrations/20261204111000_support_enforcement_unsigned_generations.sql"
            ),
            include_str!(
                "../../../../migrations/20261204111001_restore_enforcement_acknowledgements.sql"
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
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
fn result_with(from: &str, to: &str) -> String {
    let applied = String::from_utf8_lossy(RESULT_APPLIED);
    assert!(applied.contains(from), "{from}");
    applied.replacen(from, to, 1)
}

const REJECTED_REPLACEMENT_TIMER_MIGRATION: &str =
    include_str!("../../../../migrations/20261207100350_enforcement_restore_rejection_timers.sql");

#[tokio::test]
async fn postgres_first_apply_expires_without_terminal_receipt() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::empty()
        .await?
        .ok_or("PostgreSQL test database required")?;
    let result = first_apply_expiry(&db).await;
    db.cleanup().await?;
    result
}

async fn first_apply_expiry(db: &Database) -> TestResult {
    oteryn_db::MIGRATOR.run_to(20261202103000, &db.pool).await?;
    let apply = apply();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale)
         VALUES ($1,'owner@example.invalid','fixture','active','en'),
                ($2,'staff@example.invalid','fixture','active','en')",
    )
    .bind(apply.account_id)
    .bind(id(1))
    .execute(&db.pool)
    .await?;
    let future: i64 = sqlx::query_scalar(
        "SELECT floor(extract(epoch FROM clock_timestamp() + interval '1 hour')*1000)::bigint",
    )
    .fetch_one(&db.pool)
    .await?;
    let mut tx = db.pool.begin().await?;
    for (n, deadline) in [
        (0, apply.expires_at_ms),
        (1, apply.expires_at_ms),
        (2, apply.expires_at_ms),
        (3, Some(future)),
    ] {
        let mut command = Command {
            operation_id: id(0x101 + n),
            sanction_stream_id: id(0x201 + n),
            character_id: id(0x301 + n),
            expires_at_ms: deadline,
            ..apply.clone()
        };
        command.decision_revision = persist_platform_sanction(&mut tx, &command, id(1), None)
            .await
            .map_err(|error| format!("persist restriction: {error:?}"))?;
        persist_typed_decision(&mut tx, &command).await?;
        record(&mut tx, &mute(), &command)
            .await?
            .ok_or("missing APPLY")?;
    }
    tx.commit().await?;

    // Reproduce a pre-upgrade APPLY whose deadline was never scheduled.
    sqlx::query(
        "UPDATE support_character_enforcement_decisions SET reconcile_at_ms=NULL
         WHERE operation_id=$1",
    )
    .bind(id(0x102))
    .execute(&db.pool)
    .await?;

    let pending = result_with(
        r#""state":"APPLIED","result_code":"OK""#,
        r#""state":"ACCEPTED_PENDING","result_code":"PENDING_RUNTIME""#,
    );
    ingest_test_receipt(&db.pool, pending.as_bytes()).await?;
    let refused = Command {
        operation_id: id(0x103),
        sanction_stream_id: id(0x203),
        character_id: id(0x303),
        ..apply
    };
    let receipt = format!(
        concat!(
            r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
            r#""command_digest":"{}","receipt_revision":1,"state":"REJECTED","result_code":"TARGET_NOT_APPLICABLE","#,
            r#""accepted_decision_revision":0,"stream_state":"NONE","effective_until_ms":null,"#,
            r#""runtime_effect":"NONE","capability_revision":"enforcement.1","recovery_generation":1,"decided_at_ms":1700000000500}}"#,
        ),
        refused.operation_id,
        refused.sanction_stream_id,
        digest(&refused.encode()?),
    );
    ingest_test_receipt(&db.pool, receipt.as_bytes()).await?;

    let expired = || async {
        sqlx::query_as::<_, (Uuid, i64)>(
            "SELECT sanction_stream_id,decision_revision FROM support_enforcement_commands
             WHERE intent='EXPIRE' ORDER BY sanction_stream_id",
        )
        .fetch_all(&db.pool)
        .await
    };
    Expiry::new(db.pool.clone(), Profiles::default())
        .reconcile()
        .await?;
    assert!(expired().await?.is_empty());

    let worker = Expiry::new(db.pool.clone(), mute());
    worker.reconcile().await?;
    assert_eq!(expired().await?, [(id(0x201), 1)]);

    oteryn_db::migrate(&db.pool).await?;
    let scheduled: Vec<Uuid> = sqlx::query_scalar(
        "SELECT operation_id FROM support_character_enforcement_decisions
         WHERE reconcile_at_ms IS NOT NULL ORDER BY operation_id",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(scheduled, [id(0x102), id(0x104)]);
    worker.reconcile().await?;
    assert_eq!(expired().await?, [(id(0x201), 1), (id(0x202), 1)]);

    let late_confirmation = result_with(r#""receipt_revision":1"#, r#""receipt_revision":2"#);
    ingest_test_receipt(&db.pool, late_confirmation.as_bytes()).await?;
    worker.reconcile().await?;
    assert_eq!(expired().await?, [(id(0x201), 1), (id(0x202), 1)]);
    Ok(())
}

#[tokio::test]
async fn postgres_late_apply_refusal_allows_new_stream_during_pending_expiry() -> TestResult {
    const CHILD: &str = "OTERYN_TEST_LATE_APPLY_REFUSAL";
    if std::env::var_os(CHILD).is_none() {
        // The real browser composition reads its configuration from the process.
        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "sanctions::enforcement::enforcement_tests::postgres_late_apply_refusal_allows_new_stream_during_pending_expiry",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "f".repeat(32))
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                "https://portal.example.test/unsubscribe",
            )
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", "staff.example.test")
            .env("OTERYN_ADMIN_CONSOLE", "true")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_MFA", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_LCFA_ENABLED", "true")
            .env("OTERYN_LCFA_SOURCE_AUTHORITY", "game")
            .env("PORTAL_GAME_ENFORCEMENT_ENABLED", "true")
            .env("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE","JAIL"]"#)
            .env("PORTAL_GAME_ENFORCEMENT_POLICY_REVISION", "9")
            .status()?;
        assert!(child.success());
        return Ok(());
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::empty()
        .await?
        .ok_or("PostgreSQL test database required")?;
    let result = late_apply_refusal(&db).await;
    db.cleanup().await?;
    result
}

async fn late_apply_refusal(db: &Database) -> TestResult {
    let pool = &db.pool;
    oteryn_db::migrate(pool).await?;
    let (staff, owner, character, world) = (id(1), id(2), id(0x301), id(0x501));
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
        VALUES ($1,'staff@example.invalid','fixture','active','en',now()),
               ($2,'owner@example.invalid','fixture','active','pl',now())",
    )
    .bind(staff)
    .bind(owner)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
        SELECT $1,id FROM roles WHERE key IN ('moderator','game_master_senior')",
    )
    .bind(staff)
    .execute(pool)
    .await?;
    let (session, cookie) = crate::test_staff::proof_with_cookie(pool, staff).await?;
    crate::test_staff::recent_password(pool, &cookie).await?;
    let csrf: String = sqlx::query_scalar("UPDATE web_sessions
        SET data=data || jsonb_build_object('admin_control_step_up',
            jsonb_build_object('account',account_id,'step_up_at',floor(extract(epoch FROM clock_timestamp()))::bigint))
        WHERE id_hash=$1 RETURNING csrf_token")
        .bind(session.session_hash.as_slice()).fetch_one(pool).await?;

    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='game',
        complete_through=floor(extract(epoch FROM statement_timestamp()))::bigint,
        observed_at=floor(extract(epoch FROM statement_timestamp()))::bigint WHERE id=1")
        .execute(pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots
        (account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
        VALUES ($1,'game','1','1',0,decode(repeat('00',32),'hex'))")
        .bind(owner).execute(pool).await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
        VALUES ($1,$2,$3,'Test Character','AVAILABLE')",
    )
    .bind(owner)
    .bind(character)
    .bind(world)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,
        from_projection_revision,to_projection_revision,projection_epoch,recovery_generation)
        VALUES ($1,$2,$3,1,1,1,1,1)",
    )
    .bind(character)
    .bind(owner)
    .bind(world)
    .execute(pool)
    .await?;

    let profiles = Profiles {
        mute: true,
        jail: true,
    };
    let mut tx = pool.begin().await?;
    let old = [
        apply(),
        Command {
            operation_id: id(0x102),
            sanction_stream_id: id(0x202),
            profile: Profile::Jail,
            ..apply()
        },
    ];
    for command in &old {
        persist_platform_sanction(&mut tx, command, staff, None)
            .await
            .map_err(|error| format!("persist original sanction: {error:?}"))?;
        persist_typed_decision(&mut tx, command).await?;
        record(&mut tx, &profiles, command)
            .await?
            .ok_or("missing APPLY")?;
    }
    tx.commit().await?;

    let expiries = || async {
        sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT sanction_stream_id,operation_id
            FROM support_enforcement_commands WHERE intent='EXPIRE' ORDER BY sanction_stream_id",
        )
        .fetch_all(pool)
        .await
    };
    Expiry::new(pool.clone(), Profiles::default())
        .reconcile()
        .await?;
    assert!(expiries().await?.is_empty());
    Expiry::new(pool.clone(), profiles).reconcile().await?;
    let pending = expiries().await?;
    assert_eq!(
        pending.iter().map(|row| row.0).collect::<Vec<_>>(),
        [id(0x201), id(0x202)]
    );

    let origin = "https://staff.example.test";
    let console = oteryn_admin::console::access::configured_router(pool.clone())?;
    let app =
        crate::tickets::configured_support_router_with_enforcement(pool.clone(), origin, profiles)?
            .merge(configured_browser(pool.clone(), profiles)?)
            .merge(console.clone())
            .layer(axum::Extension(
                oteryn_admin::console::enforcement::BrowserEnabled,
            ));
    let off = crate::tickets::configured_support_router(pool.clone(), origin)?.merge(console);
    let receipts = router(
        pool.clone(),
        Settings {
            profiles,
            ..on(6000)
        },
        identities()?,
    );
    let call = |app: Router, method, path: String, lang, body: String| {
        let cookie = cookie.as_str();
        async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header(header::HOST, "staff.example.test")
                        .header(header::ORIGIN, origin)
                        .header(header::ACCEPT_LANGUAGE, lang)
                        .header(header::COOKIE, cookie)
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(body))?,
                )
                .await?;
            let status = response.status();
            let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
            Ok::<_, Box<dyn std::error::Error>>((status, html))
        }
    };
    let dossier = |app: &Router, lang| {
        call(
            app.clone(),
            "GET",
            format!("/admin/console/enforcement?lang={lang}&character={character}"),
            lang,
            String::new(),
        )
    };
    let sanction_form = |app: &Router, lang| {
        call(
            app.clone(),
            "GET",
            "/admin/moderation/enforcement/create".into(),
            lang,
            String::new(),
        )
    };
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let issue = |app: &Router, key, token: &str, reason, target| {
        call(
            app.clone(),
            "POST",
            format!("/admin/moderation/enforcement/{key}"),
            "en",
            format!(
                "_csrf={token}&lock_version=1&action=issue_game_sanction&profile=MUTE&target={target}&character={character}&reason_code={reason}&public_reason=Review&moderator_notes=&effective_at={}&expires_at={}",
                now - 1,
                now + 3600,
            ),
        )
    };
    for lang in ["en", "pl"] {
        let players = |app: &Router| {
            call(
                app.clone(),
                "GET",
                format!("/admin/console/players?lang={lang}"),
                lang,
                String::new(),
            )
        };
        let link = format!(r#"href="/admin/console/enforcement?lang={lang}""#);
        let (code, html) = players(&off).await?;
        assert_eq!(code, StatusCode::OK);
        assert!(!html.contains(&link));
        let (code, html) = players(&app).await?;
        assert_eq!(code, StatusCode::OK);
        assert!(html.contains(&link));
        assert_eq!(dossier(&off, lang).await?.0, StatusCode::NOT_FOUND);
        let (code, html) = sanction_form(&off, lang).await?;
        assert_eq!(code, StatusCode::OK);
        assert!(!html.contains("issue_game_sanction"));
        let (code, html) = sanction_form(&app, lang).await?;
        assert_eq!(code, StatusCode::OK);
        assert!(html.contains("issue_game_sanction"));
        let (code, html) = dossier(&app, lang).await?;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(html.matches("data-expiry-pending").count(), 2);
        assert!(!html.contains("data-action="));
    }
    let fresh = Uuid::now_v7();
    assert_eq!(
        issue(&off, fresh, &csrf, 7, owner).await?.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        issue(&app, fresh, &csrf, 7, owner).await?.0,
        StatusCode::CONFLICT
    );

    let refused_receipt = |command: &Command, generation| -> TestResult<String> {
        Ok(format!(
            concat!(
                r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
                r#""command_digest":"{}","receipt_revision":1,"state":"REJECTED","result_code":"TARGET_NOT_APPLICABLE","#,
                r#""accepted_decision_revision":0,"stream_state":"NONE","effective_until_ms":null,"#,
                r#""runtime_effect":"NONE","capability_revision":"enforcement.1","recovery_generation":{},"decided_at_ms":1700000000500}}"#,
            ),
            command.operation_id,
            command.sanction_stream_id,
            digest(&command.encode()?),
            generation,
        ))
    };
    let game_result = |body: String| status(&receipts, request(RESULTS_PATH, body, Some(RESULTS)));
    for command in &old {
        let receipt = refused_receipt(command, 1)?;
        let bad_digest = receipt.replace(&digest(&command.encode()?), &"00".repeat(32));
        assert_eq!(game_result(bad_digest).await?, StatusCode::CONFLICT);
        assert_eq!(game_result(receipt.clone()).await?, StatusCode::OK);
        assert_eq!(game_result(receipt).await?, StatusCode::OK);
    }
    // The same historical commands must still be pending after a worker restart.
    Expiry::new(pool.clone(), profiles).reconcile().await?;
    assert_eq!(expiries().await?, pending);
    let (_, html) = dossier(&app, "en").await?;
    assert_eq!(html.matches(r#"data-action="apply""#).count(), 2);

    // Restore supersedes the refusal evidence until Game republishes it.
    let event = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    insert_restore_notice(&mut tx, event, 1, 2).await?;
    assert_eq!(reopen_in_tx(&mut tx, event, 1, 2).await?, 2);
    tx.commit().await?;
    let (code, html) = dossier(&app, "en").await?;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(html.matches("data-expiry-pending").count(), 2);
    assert!(!html.contains("data-action="));
    for command in &old {
        assert_eq!(
            game_result(refused_receipt(command, 1)?).await?,
            StatusCode::CONFLICT
        );
        assert_eq!(
            game_result(refused_receipt(command, 2)?).await?,
            StatusCode::OK
        );
    }
    let mut tx = pool.begin().await?;
    assert_eq!(outstanding_count_in_tx(&mut tx, event).await?, 0);
    sqlx::query(
        "UPDATE character_restore_notices SET acknowledged_at=clock_timestamp()
        WHERE restore_event_id=$1",
    )
    .bind(event)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut jail_form = String::new();
    for (lang, label) in [("pl", "Nałóż"), ("en", "Apply")] {
        let (code, html) = dossier(&app, lang).await?;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(html.matches("data-expiry-pending").count(), 2);
        assert_eq!(html.matches(&format!(">{label}</button>")).count(), 2);
        assert_eq!(html.matches(r#"data-action="apply""#).count(), 2);
        assert!(!html.contains(r#"data-action="replace""#));
        assert!(!html.contains(r#"data-action="revoke""#));
        jail_form = html
            .split_once(r#"data-profile="JAIL""#)
            .ok_or("JAIL panel missing")?
            .1
            .to_owned();
    }
    let field = |name| -> TestResult<&str> {
        Ok(jail_form
            .split_once(&format!("name=\"{name}\" value=\""))
            .and_then(|(_, tail)| tail.split_once('"'))
            .ok_or("missing Apply form field")?
            .0)
    };
    assert_eq!(
        issue(&app, fresh, "bad", 7, owner).await?.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        issue(&app, fresh, &csrf, 0, owner).await?.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        issue(&app, fresh, &csrf, 7, staff).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(db.count("support_enforcement_commands").await?, 4);
    for _ in 0..2 {
        assert_eq!(
            issue(&app, fresh, &csrf, 7, owner).await?.0,
            StatusCode::SEE_OTHER
        );
    }

    let operation: Uuid = field("operation")?.parse()?;
    let post = |minutes| -> TestResult<_> {
        Ok(call(
            app.clone(),
            "POST",
            format!("/admin/console/enforcement?lang=en&character={character}"),
            "en",
            format!(
                "_csrf={csrf}&profile=JAIL&intent=apply&operation={operation}&proof={}&version={}&minutes={minutes}&reason=rule_violation",
                field("proof")?,
                field("version")?
            ),
        ))
    };
    assert_eq!(post(0)?.await?.0, StatusCode::BAD_REQUEST);
    for _ in 0..2 {
        assert_eq!(post(30)?.await?.0, StatusCode::SEE_OTHER);
    }
    let issued: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT c.operation_id,c.sanction_stream_id,c.profile
         FROM support_enforcement_commands c
         JOIN support_character_enforcement_decisions d ON d.operation_id=c.operation_id
         JOIN support_sanction_export_revisions n ON n.sanction_stream_id=d.sanction_id
              AND n.decision_revision=d.decision_revision AND NOT n.revoked
         JOIN audit_log a ON a.request_id=c.operation_id AND a.action='game.enforcement.requested'
         WHERE c.intent='APPLY' AND c.decision_revision=1 AND a.actor=$1 ORDER BY c.position",
    )
    .bind(staff)
    .fetch_all(pool)
    .await?;
    assert_eq!(issued.len(), 2);
    for ((key, stream, profile), (expected, old_command)) in
        issued.iter().zip([(fresh, &old[0]), (operation, &old[1])])
    {
        assert_eq!(*key, expected);
        assert_ne!(*stream, old_command.sanction_stream_id);
        assert_eq!(profile, old_command.profile.as_str());
    }
    let items = reconcile_items(&receipts).await?;
    for (i, (stream, operation)) in pending.iter().enumerate() {
        assert_eq!(items[i]["state"], "REJECTED");
        assert_eq!(items[i + 2]["operation_id"], operation.to_string());
        assert_eq!(items[i + 2]["sanction_stream_id"], stream.to_string());
        assert_eq!(items[i + 2]["state"], "PENDING");
    }
    assert_eq!(expiries().await?, pending);
    assert_eq!(db.count("support_enforcement_commands").await?, 6);
    assert_eq!(db.count("support_enforcement_current_results").await?, 2);
    assert_eq!(
        issue(&app, Uuid::now_v7(), &csrf, 7, owner).await?.0,
        StatusCode::CONFLICT
    );
    Ok(())
}

#[tokio::test]
async fn postgres_expiry_keeps_originating_policy_revision() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::empty()
        .await?
        .ok_or("PostgreSQL test database required")?;
    let mut sanction = Command {
        policy_revision: 9,
        ..apply()
    };
    let expired = async {
        oteryn_db::migrate(&db.pool).await?;
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale)
             VALUES ($1,'owner@example.invalid','fixture','active','en'),
                    ($2,'staff@example.invalid','fixture','active','en')",
        )
        .bind(sanction.account_id)
        .bind(id(1))
        .execute(&db.pool)
        .await?;

        let mut tx = db.pool.begin().await?;
        sanction.decision_revision = persist_platform_sanction(&mut tx, &sanction, id(1), None)
            .await
            .map_err(|error| format!("persist restriction: {error:?}"))?;
        persist_typed_decision(&mut tx, &sanction).await?;
        record(&mut tx, &mute(), &sanction)
            .await?
            .ok_or("missing APPLY")?;
        tx.commit().await?;

        Expiry::new(db.pool.clone(), mute()).reconcile().await?;
        let commands: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT command FROM support_enforcement_commands
             WHERE sanction_stream_id=$1 AND intent='EXPIRE'",
        )
        .bind(sanction.sanction_stream_id)
        .fetch_all(&db.pool)
        .await?;
        Ok::<_, Box<dyn std::error::Error>>(commands)
    }
    .await;
    db.cleanup().await?;

    let expired = expired?;
    assert_eq!(expired.len(), 1);
    let command: serde_json::Value = serde_json::from_slice(&expired[0])?;
    assert_eq!(command["policy_revision"], sanction.policy_revision);
    Ok(())
}

#[tokio::test]
async fn postgres_expiry_idle_tick_avoids_publication_counter() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::empty().await?.ok_or("PostgreSQL required")?;
    let result = async {
        oteryn_db::migrate(&db.pool).await?;
        let sanction = apply();
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale)
             VALUES ($1,'owner@example.invalid','fixture','active','en'),
                    ($2,'staff@example.invalid','fixture','active','en')",
        )
        .bind(sanction.account_id)
        .bind(id(1))
        .execute(&db.pool)
        .await?;
        let mut tx = db.pool.begin().await?;
        persist_platform_sanction(&mut tx, &sanction, id(1), None)
            .await
            .map_err(|error| format!("persist restriction: {error:?}"))?;
        persist_typed_decision(&mut tx, &sanction).await?;
        record(&mut tx, &mute(), &sanction)
            .await?
            .ok_or("missing APPLY")?;
        tx.commit().await?;

        let worker = Expiry::new(db.pool.clone(), mute());
        worker.reconcile().await?;
        let expires = || {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM support_enforcement_commands WHERE intent='EXPIRE'",
            )
            .fetch_one(&db.pool)
        };
        assert_eq!(expires().await?, 1);
        let mut locked = db.pool.begin().await?;
        // Any lookup of the publication counter would wait for this table lock.
        sqlx::query("LOCK TABLE support_enforcement_counter IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locked)
            .await?;
        let idle = worker.reconcile().await;
        locked.rollback().await?;
        idle?;
        assert_eq!(expires().await?, 1);
        Ok(())
    }
    .await;
    db.cleanup().await?;
    result
}

#[tokio::test]
async fn postgres_recovers_expiry_with_wrong_policy_revision() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::empty().await?.ok_or("PostgreSQL required")?;
    let result = async {
        oteryn_db::migrate(&db.pool).await?;
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale)
             VALUES ($1,'owner@example.invalid','fixture','active','en'),
                    ($2,'staff@example.invalid','fixture','active','en')",
        )
        .bind(apply().account_id)
        .bind(id(1))
        .execute(&db.pool)
        .await?;
        let worker = Expiry::new(db.pool.clone(), mute());
        let second_worker = Expiry::new(db.pool.clone(), mute());
        let disabled = Expiry::new(db.pool.clone(), Profiles::default());
        for (index, policy, code, confirmed, expected) in [
            (0, 1, "CAPABILITY_CONFLICT", true, 2),
            (1, 9, "CAPABILITY_CONFLICT", true, 1),
            (2, 1, "STALE_REVISION", true, 1),
            (3, 1, "CAPABILITY_CONFLICT", false, 1),
        ] {
            let sanction = Command {
                operation_id: id(0x110 + index),
                sanction_stream_id: id(0x210 + index),
                policy_revision: 9,
                ..apply()
            };
            let refused = Command {
                operation_id: id(0x120 + index),
                policy_revision: policy,
                intent: Intent::Expire,
                effective_at_ms: None,
                expires_at_ms: None,
                reason_code: None,
                ..sanction.clone()
            };
            let receipt = |command: &Command, state: &str, code: &str| -> TestResult<String> {
                Ok(std::str::from_utf8(RESULT_APPLIED)?
                    .replace(
                        &apply().operation_id.to_string(),
                        &command.operation_id.to_string(),
                    )
                    .replace(
                        &apply().sanction_stream_id.to_string(),
                        &command.sanction_stream_id.to_string(),
                    )
                    .replace(&digest(COMMAND_APPLY), &digest(&command.encode()?))
                    .replace("\"state\":\"APPLIED\"", &format!("\"state\":\"{state}\""))
                    .replace(
                        "\"result_code\":\"OK\"",
                        &format!("\"result_code\":\"{code}\""),
                    ))
            };
            let mut tx = db.pool.begin().await?;
            if expected == 2 {
                persist_platform_sanction(&mut tx, &sanction, id(1), None)
                    .await
                    .map_err(|error| format!("persist restriction: {error:?}"))?;
                persist_typed_decision(&mut tx, &sanction).await?;
            }
            assert!(record(&mut tx, &mute(), &sanction).await?.is_some());
            tx.commit().await?;
            if confirmed {
                ingest_test_receipt(&db.pool, receipt(&sanction, "APPLIED", "OK")?.as_bytes())
                    .await?;
            }
            let mut tx = db.pool.begin().await?;
            sqlx::query(
                "UPDATE support_character_enforcement_decisions SET reconcile_at_ms=NULL
                 WHERE operation_id=$1",
            )
            .bind(sanction.operation_id)
            .execute(&mut *tx)
            .await?;
            assert!(record(&mut tx, &mute(), &refused).await?.is_some());
            tx.commit().await?;
            let refusal = receipt(&refused, "REJECTED", code)?;
            ingest_test_receipt(&db.pool, refusal.as_bytes()).await?;

            let commands = || {
                sqlx::query_scalar::<_, Vec<u8>>(
                    "SELECT command FROM support_enforcement_commands
                     WHERE sanction_stream_id=$1 AND intent='EXPIRE' ORDER BY position",
                )
                .bind(sanction.sanction_stream_id)
                .fetch_all(&db.pool)
            };
            disabled.reconcile().await?;
            let original = refused.encode()?;
            assert_eq!(
                commands().await?.as_slice(),
                std::slice::from_ref(&original)
            );
            tokio::try_join!(worker.reconcile(), second_worker.reconcile())?;
            worker.reconcile().await?;
            let stored = commands().await?;
            assert_eq!(stored.len(), expected);
            assert_eq!(stored[0], original);
            if expected == 2 {
                let retry: serde_json::Value = serde_json::from_slice(&stored[1])?;
                assert_eq!(retry["policy_revision"], 9);
                assert_eq!(retry["decision_revision"], sanction.decision_revision);
                assert_ne!(retry["operation_id"], refused.operation_id.to_string());
                let operation_id = serde_json::from_value(retry["operation_id"].clone())?;
                let retry = Command {
                    operation_id,
                    policy_revision: 9,
                    decided_at_ms: serde_json::from_value(retry["decided_at_ms"].clone())?,
                    audit_ref: serde_json::from_value(retry["audit_ref"].clone())?,
                    correlation_id: operation_id,
                    ..refused.clone()
                };
                let expired = receipt(&retry, "EXPIRED", "OK")?
                    .replace(
                        "\"stream_state\":\"ACTIVE\"",
                        "\"stream_state\":\"EXPIRED\"",
                    )
                    .replace(
                        "\"effective_until_ms\":1700003600000",
                        "\"effective_until_ms\":null",
                    );
                let mut tx = db.pool.begin().await?;
                let head = latest_for_stream(&mut tx, sanction.sanction_stream_id)
                    .await?
                    .ok_or("missing retry")?;
                assert_eq!(head.operation_id, operation_id);
                assert!(head.state.is_none());
                assert!(!head.expiry_blocked);
                tx.commit().await?;
                ingest_test_receipt(&db.pool, expired.as_bytes()).await?;
            }
            ingest_test_receipt(&db.pool, refusal.as_bytes()).await?;
            worker.reconcile().await?;
            assert_eq!(commands().await?, stored);
        }
        Ok(())
    }
    .await;
    db.cleanup().await?;
    result
}

#[tokio::test]
async fn postgres_console_apply_uses_configured_policy_revision() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::empty()
        .await?
        .ok_or("PostgreSQL test database required")?;
    let target = Target {
        account: apply().account_id,
        character: apply().character_id,
        name: "Fixture".into(),
    };
    let decision = |operation| Decision {
        actor: id(1),
        profile: BrowserProfile::Mute,
        action: Action::Apply,
        operation,
        version: 0,
        minutes: Some(15),
        reason: oteryn_admin::console::enforcement::Reason::RuleViolation,
    };
    let journal = |profiles, policy_revision| BrowserJournal {
        profiles,
        policy_revision,
        authority: None,
    };
    let stored = async {
        oteryn_db::migrate(&db.pool).await?;
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale)
             VALUES ($1,'owner@example.invalid','fixture','active','en'),
                    ($2,'staff@example.invalid','fixture','active','en')",
        )
        .bind(target.account)
        .bind(id(1))
        .execute(&db.pool)
        .await?;
        // Without a configured policy revision the console offers and accepts nothing.
        for unavailable in [journal(mute(), None), journal(Profiles::default(), Some(9))] {
            let mut tx = db.pool.begin().await?;
            let rows = unavailable
                .restrictions(&mut tx, &target)
                .await
                .map_err(|error| format!("{error:?}"))?;
            assert!(rows.iter().all(|row| row.actions.is_empty()));
            assert!(matches!(
                unavailable
                    .submit(&mut tx, &target, decision(id(0x900)))
                    .await,
                Err(BrowserError::Unavailable)
            ));
            tx.rollback().await?;
        }
        let active = journal(mute(), Some(9));
        let mut tx = db.pool.begin().await?;
        active
            .submit(&mut tx, &target, decision(id(0x901)))
            .await
            .map_err(|error| format!("{error:?}"))?;
        tx.commit().await?;
        // A correction keeps the policy Game accepted, not the current setting.
        let (stream, position): (Uuid, i64) = sqlx::query_as(
            "SELECT sanction_stream_id,position FROM support_enforcement_commands
             WHERE operation_id=$1",
        )
        .bind(id(0x901))
        .fetch_one(&db.pool)
        .await?;
        super::correction_tests::store_active_receipt(&db.pool, stream, 1, 1, "APPLIED", "OK")
            .await?;
        // An unset policy revision only blocks new restrictions: a retry of a
        // committed decision and corrections of an accepted one still proceed.
        let unset = journal(mute(), None);
        let mut tx = db.pool.begin().await?;
        unset
            .submit(&mut tx, &target, decision(id(0x901)))
            .await
            .map_err(|error| format!("replay without revision: {error:?}"))?;
        let rows = unset
            .restrictions(&mut tx, &target)
            .await
            .map_err(|error| format!("{error:?}"))?;
        let mute_row = rows
            .iter()
            .find(|row| matches!(row.profile, BrowserProfile::Mute))
            .ok_or("mute restriction missing")?;
        assert_eq!(mute_row.actions, [Action::Replace, Action::Revoke]);
        tx.rollback().await?;
        for action in [Action::Replace, Action::Revoke] {
            let mut correction = db.pool.begin().await?;
            unset
                .submit(
                    &mut correction,
                    &target,
                    Decision {
                        action,
                        version: position,
                        minutes: (action == Action::Replace).then_some(30),
                        ..decision(id(0x903))
                    },
                )
                .await
                .map_err(|error| format!("{action:?} without revision: {error:?}"))?;
            correction.rollback().await?;
        }
        let mut tx = db.pool.begin().await?;
        journal(mute(), Some(23))
            .submit(
                &mut tx,
                &target,
                Decision {
                    action: Action::Replace,
                    version: position,
                    minutes: Some(30),
                    ..decision(id(0x902))
                },
            )
            .await
            .map_err(|error| format!("{error:?}"))?;
        tx.commit().await?;
        let commands: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT command FROM support_enforcement_commands WHERE account_id=$1
             ORDER BY position",
        )
        .bind(target.account)
        .fetch_all(&db.pool)
        .await?;
        Ok::<_, Box<dyn std::error::Error>>(commands)
    }
    .await;
    db.cleanup().await?;

    let stored = stored?
        .iter()
        .map(|command| serde_json::from_slice::<serde_json::Value>(command))
        .collect::<Result<Vec<_>, _>>()?;
    let stored: Vec<_> = stored
        .iter()
        .map(|command| {
            (
                command["intent"].clone(),
                command["policy_revision"].clone(),
            )
        })
        .collect();
    assert_eq!(
        stored,
        [
            (serde_json::json!("APPLY"), serde_json::json!(9)),
            (serde_json::json!("REPLACE"), serde_json::json!(9)),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn refused_expiry_blocks_replacement_in_dossier_on_postgres() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::isolated(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
    let result = refused_expiry_dossier(&db).await;
    db.cleanup().await?;
    result
}

async fn refused_expiry_dossier(db: &Database) -> TestResult {
    oteryn_db::migrate(&db.pool).await?;
    let apply = apply();
    let target = Target {
        account: apply.account_id,
        character: apply.character_id,
        name: "Fixture".into(),
    };
    let actor = id(1);
    for account in [actor, target.account] {
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale)
                     VALUES($1,$2,'fixture','active','en')",
        )
        .bind(account)
        .bind(format!("{account}@example.invalid"))
        .execute(&db.pool)
        .await?;
    }
    let mut tx = db.pool.begin().await?;
    persist_platform_sanction(&mut tx, &apply, actor, None)
        .await
        .map_err(|error| format!("persist APPLY: {error:?}"))?;
    persist_typed_decision(&mut tx, &apply).await?;
    record(&mut tx, &mute(), &apply)
        .await?
        .ok_or("APPLY missing")?;
    tx.commit().await?;

    let browser = BrowserJournal {
        profiles: mute(),
        policy_revision: Some(1),
        authority: None,
    };
    let dossier = async |browser: &BrowserJournal| -> TestResult<Restriction> {
        let mut tx = db.pool.begin().await?;
        let row = browser
            .restrictions(&mut tx, &target)
            .await
            .map_err(|error| format!("load dossier: {error:?}"))?
            .into_iter()
            .find(|row| matches!(row.profile, BrowserProfile::Mute))
            .ok_or("MUTE row missing")?;
        tx.commit().await?;
        Ok(row)
    };
    let app = router(db.pool.clone(), on(6000), identities()?);
    let post = async |body: Vec<u8>| status(&app, request(RESULTS_PATH, body, Some(RESULTS))).await;
    assert_eq!(post(RESULT_APPLIED.to_vec()).await?, StatusCode::OK);
    assert_eq!(
        dossier(&browser).await?.actions,
        &[Action::Replace, Action::Revoke]
    );

    let worker = Expiry::new(db.pool.clone(), mute());
    worker.reconcile().await?;
    let (operation, command_digest, decided_at): (Uuid, String, i64) = sqlx::query_as(
        "SELECT operation_id,command_digest,
                (convert_from(command,'UTF8')::jsonb->>'decided_at_ms')::bigint
         FROM support_enforcement_commands
         WHERE sanction_stream_id=$1 AND intent='EXPIRE' AND decision_revision=1",
    )
    .bind(apply.sanction_stream_id)
    .fetch_one(&db.pool)
    .await?;
    let pending = dossier(&browser).await?;
    assert!(pending.expiry_pending);
    assert!(!pending.expiry_blocked);
    assert!(pending.actions.is_empty());

    let expiry_receipt = std::str::from_utf8(RESULT_APPLIED)?
        .replace(&apply.operation_id.to_string(), &operation.to_string())
        .replace("\"recovery_generation\":1", "\"recovery_generation\":2")
        .replace("1700000000500", &decided_at.to_string())
        .replace(
            "\"runtime_effect\":\"ONLINE_APPLIED\"",
            "\"runtime_effect\":\"NONE\"",
        );
    let refused = expiry_receipt.replace(
        "APPLIED\",\"result_code\":\"OK",
        "REJECTED\",\"result_code\":\"LIFECYCLE_CONFLICT",
    );
    // An unbound receipt cannot change the pending dossier.
    assert_eq!(
        post(refused.as_bytes().to_vec()).await?,
        StatusCode::CONFLICT
    );
    assert!(dossier(&browser).await?.expiry_pending);
    let refused = refused.replace(&digest(COMMAND_APPLY), &command_digest);
    assert_eq!(post(refused.into_bytes()).await?, StatusCode::OK);
    let blocked = dossier(&browser).await?;
    assert!(matches!(blocked.state, StateLabel::Refused));
    assert!(matches!(blocked.current, StateLabel::Applied));
    assert_eq!(blocked.operation, Some(operation));
    assert!(!blocked.expiry_pending);
    assert!(
        blocked.expiry_blocked,
        "the refused EXPIRE still leaves the timed revision active"
    );
    assert_eq!(blocked.actions, &[Action::Revoke]);

    let mut tx = db.pool.begin().await?;
    let replace = Decision {
        actor,
        profile: BrowserProfile::Mute,
        action: Action::Replace,
        operation: Uuid::now_v7(),
        version: blocked.version,
        minutes: Some(60),
        reason: oteryn_admin::console::enforcement::Reason::DisruptiveBehavior,
    };
    assert!(matches!(
        browser.submit(&mut tx, &target, replace).await,
        Err(BrowserError::Conflict)
    ));
    tx.rollback().await?;
    // An unset policy revision blocks only new restrictions; a disabled
    // profile offers nothing.
    let unset = BrowserJournal {
        policy_revision: None,
        profiles: mute(),
        authority: None,
    };
    assert_eq!(dossier(&unset).await?.actions, &[Action::Revoke]);
    let disabled = BrowserJournal {
        policy_revision: Some(1),
        profiles: Profiles::default(),
        authority: None,
    };
    assert!(dossier(&disabled).await?.actions.is_empty());

    let mut tx = db.pool.begin().await?;
    let event = Uuid::now_v7();
    insert_restore_notice(&mut tx, event, 2, 3).await?;
    assert_eq!(restore::reopen_in_tx(&mut tx, event, 2, 3).await?, 1);
    tx.commit().await?;
    let reopened = dossier(&browser).await?;
    assert!(reopened.expiry_pending);
    assert!(!reopened.expiry_blocked);
    assert!(reopened.actions.is_empty());
    let expired = expiry_receipt
        .replace(&digest(COMMAND_APPLY), &command_digest)
        .replace("\"state\":\"APPLIED\"", "\"state\":\"EXPIRED\"")
        .replace(
            "\"stream_state\":\"ACTIVE\"",
            "\"stream_state\":\"EXPIRED\"",
        )
        .replace(
            "\"effective_until_ms\":1700003600000",
            "\"effective_until_ms\":null",
        )
        .replace("\"recovery_generation\":2", "\"recovery_generation\":3");
    assert_eq!(post(expired.into_bytes()).await?, StatusCode::OK);
    let expired = dossier(&browser).await?;
    assert!(matches!(expired.current, StateLabel::Expired));
    assert!(!expired.expiry_blocked);
    assert_eq!(expired.actions, &[Action::Apply]);
    Ok(())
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
async fn rejected_replacement_rearms_surviving_expiry_after_restore() -> TestResult {
    check_surviving_expiry_after_rejection(RejectionTiming::AfterMigration).await
}

#[tokio::test]
async fn rejected_replacement_backfill_rearms_surviving_replacement() -> TestResult {
    check_surviving_expiry_after_rejection(RejectionTiming::BeforeMigration).await
}

#[tokio::test]
async fn rejected_replacement_backfill_preserves_existing_expiry_attempt() -> TestResult {
    check_surviving_expiry_after_rejection(RejectionTiming::AfterExpiryAttempt).await
}

#[tokio::test]
async fn refused_expiry_is_blocked_after_restore_rejection() -> TestResult {
    check_surviving_expiry_after_rejection(RejectionTiming::AfterRefusedExpiry).await
}

#[tokio::test]
async fn refused_expiry_is_blocked_after_restore_rejection_backfill() -> TestResult {
    check_surviving_expiry_after_rejection(RejectionTiming::BackfillRefusedExpiry).await
}

#[derive(PartialEq, Eq)]
enum RejectionTiming {
    AfterMigration,
    BeforeMigration,
    AfterExpiryAttempt,
    AfterRefusedExpiry,
    BackfillRefusedExpiry,
}

async fn check_surviving_expiry_after_rejection(timing: RejectionTiming) -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::empty().await?.ok_or("PostgreSQL required")?;
    let refused_expiry = matches!(
        timing,
        RejectionTiming::AfterRefusedExpiry | RejectionTiming::BackfillRefusedExpiry
    );
    const REFUSED_EXPIRY_REPAIR_VERSION: i64 = 20261220121400;
    let backfill = matches!(
        timing,
        RejectionTiming::BeforeMigration | RejectionTiming::AfterExpiryAttempt
    );
    let install_fix = || sqlx::raw_sql(REJECTED_REPLACEMENT_TIMER_MIGRATION).execute(&db.pool);
    if timing == RejectionTiming::AfterRefusedExpiry {
        oteryn_db::MIGRATOR
            .run_to(REFUSED_EXPIRY_REPAIR_VERSION, &db.pool)
            .await?;
    } else if refused_expiry {
        oteryn_db::MIGRATOR.run_to(20261220121130, &db.pool).await?;
    } else {
        oteryn_db::MIGRATOR.run_to(20261202102800, &db.pool).await?;
        if !backfill {
            install_fix().await?;
        }
    }

    let apply = apply();
    let replace = Command {
        operation_id: id(0x102),
        intent: Intent::Replace,
        decision_revision: 2,
        prior_decision_revision: Some(1),
        expires_at_ms: Some(1_700_007_200_000),
        ..apply.clone()
    };
    let later = Command {
        operation_id: id(0x103),
        decision_revision: 3,
        prior_decision_revision: Some(2),
        expires_at_ms: Some(1_700_010_800_000),
        ..replace.clone()
    };
    let (confirmed, surviving, reopened) = if backfill {
        (vec![&apply, &replace, &later], &replace, &later)
    } else {
        (vec![&apply, &replace], &apply, &replace)
    };
    sqlx::query("INSERT INTO accounts(id,email,password_hash,locale) VALUES($1,'expiry@example.invalid','test-hash','en')")
        .bind(apply.account_id)
        .execute(&db.pool)
        .await?;
    sqlx::query(
        "INSERT INTO sanctions(id,account_id,category,status,public_reason,effective_at,expires_at,
                               enforcement_profile,enforcement_character_id,created_by)
         VALUES($1,$2,'restriction','active','Test restriction',to_timestamp(1700000000),
                to_timestamp(1700007200),'MUTE',$3,$2)",
    )
    .bind(apply.sanction_stream_id)
    .bind(apply.account_id)
    .bind(apply.character_id)
    .execute(&db.pool)
    .await?;

    let app = router(db.pool.clone(), on(120), identities()?);
    let post = |body: Vec<u8>| request(RESULTS_PATH, body, Some(RESULTS));
    let receipt = |command: &Command,
                   command_digest: &str,
                   state: &str,
                   result_code: &str,
                   generation: u64,
                   active: &Command|
     -> TestResult<Vec<u8>> {
        let result = object(vec![
            ("schema", text("oteryn.enforcement_result.v1")),
            ("operation_id", text(command.operation_id)),
            ("sanction_stream_id", text(command.sanction_stream_id)),
            ("command_digest", text(command_digest)),
            ("receipt_revision", Value::Unsigned(1)),
            ("state", text(state)),
            ("result_code", text(result_code)),
            (
                "accepted_decision_revision",
                Value::Signed(active.decision_revision),
            ),
            ("stream_state", text("ACTIVE")),
            (
                "effective_until_ms",
                Value::Signed(active.expires_at_ms.ok_or("expiry missing")?),
            ),
            ("runtime_effect", text("NONE")),
            ("capability_revision", text("test")),
            ("recovery_generation", Value::Unsigned(generation)),
            ("decided_at_ms", Value::Signed(command.decided_at_ms)),
        ]);
        Ok(canonical::encode_canonical(
            &result,
            MAX_RESULT,
            4,
            &RESULT_SHAPE,
        )?)
    };
    let timer = |operation| {
        sqlx::query_as::<_, (Option<i64>, Option<Uuid>)>(
            "SELECT reconcile_at_ms, expiry_blocked_by FROM support_character_enforcement_decisions
             WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&db.pool)
    };
    let mut reopened_digest = String::new();
    let mut old_expiry = None;
    // Seed the historical journal through the wire publisher because the current
    // console no longer offers Replace after an active expiry refusal.
    for &command in &confirmed {
        let mut tx = db.pool.begin().await?;
        persist_typed_decision(&mut tx, command).await?;
        let stored = record(&mut tx, &mute(), command)
            .await?
            .ok_or("command missing")?;
        tx.commit().await?;
        let confirmation = receipt(
            command,
            &stored.command_digest,
            if command.intent == Intent::Apply {
                "APPLIED"
            } else {
                "REPLACED"
            },
            "OK",
            u64::try_from(command.decision_revision)?,
            command,
        )?;
        assert_eq!(status(&app, post(confirmation)).await?, StatusCode::OK);
        assert_eq!(
            timer(command.operation_id).await?,
            (command.expires_at_ms, None)
        );
        if command.operation_id == reopened.operation_id {
            reopened_digest = stored.command_digest;
        }
        if refused_expiry && command.operation_id == surviving.operation_id {
            Expiry::new(db.pool.clone(), mute()).clean().await?;
            let expiry = sqlx::query_as::<_, (Uuid, String, i64)>(
                "SELECT operation_id, command_digest, position FROM support_enforcement_commands
                 WHERE sanction_stream_id=$1 AND intent='EXPIRE'",
            )
            .bind(surviving.sanction_stream_id)
            .fetch_one(&db.pool)
            .await?;
            let refusal = receipt(
                &Command {
                    operation_id: expiry.0,
                    ..surviving.clone()
                },
                &expiry.1,
                "REJECTED",
                "STALE_REVISION",
                1,
                surviving,
            )?;
            assert_eq!(status(&app, post(refusal)).await?, StatusCode::OK);
            old_expiry = Some(expiry);
        }
        if timing == RejectionTiming::AfterExpiryAttempt
            && command.operation_id == surviving.operation_id
        {
            let expire = Command {
                operation_id: id(0x104),
                intent: Intent::Expire,
                prior_decision_revision: None,
                effective_at_ms: None,
                expires_at_ms: None,
                reason_code: None,
                ..surviving.clone()
            };
            assert!(db.record(&expire).await?.is_some());
        }
    }
    assert_eq!(timer(surviving.operation_id).await?, (None, None));

    let event = id(0x601);
    let restored = u64::try_from(reopened.decision_revision)?;
    let generation = restored + 1;
    let mut tx = db.pool.begin().await?;
    insert_restore_notice(&mut tx, event, restored, generation).await?;
    assert_eq!(reopen_in_tx(&mut tx, event, restored, generation).await?, 1);
    tx.commit().await?;

    let rejected = |generation| {
        receipt(
            reopened,
            &reopened_digest,
            "REJECTED",
            "STALE_REVISION",
            generation,
            surviving,
        )
    };
    assert_eq!(
        status(&app, post(rejected(restored)?)).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(timer(surviving.operation_id).await?, (None, None));
    if refused_expiry {
        let disabled = router(db.pool.clone(), Settings::default(), identities()?);
        assert_eq!(
            status(&disabled, post(rejected(generation)?)).await?,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(timer(surviving.operation_id).await?, (None, None));
    }
    assert_eq!(
        status(&app, post(rejected(generation)?)).await?,
        StatusCode::OK
    );
    assert_eq!(timer(reopened.operation_id).await?, (None, None));
    sqlx::query("UPDATE character_restore_notices SET acknowledged_at=clock_timestamp() WHERE restore_event_id=$1")
        .bind(event)
        .execute(&db.pool)
        .await?;
    if backfill {
        assert_eq!(timer(surviving.operation_id).await?, (None, None));
        install_fix().await?;
        assert_eq!(timer(apply.operation_id).await?, (None, None));
    }
    if timing == RejectionTiming::BackfillRefusedExpiry {
        assert_eq!(timer(surviving.operation_id).await?, (None, None));
        oteryn_db::MIGRATOR
            .run_to(REFUSED_EXPIRY_REPAIR_VERSION, &db.pool)
            .await?;
    }
    if timing == RejectionTiming::AfterExpiryAttempt {
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261220121400_support_enforcement_refused_expiry_timers.sql"
        ))
        .execute(&db.pool)
        .await?;
    }
    let should_rearm = timing != RejectionTiming::AfterExpiryAttempt;
    let expected_expiry = surviving.expires_at_ms.filter(|_| should_rearm);
    let expected_block = should_rearm.then_some(reopened.operation_id);
    assert_eq!(
        timer(surviving.operation_id).await?,
        (expected_expiry, None)
    );

    if refused_expiry {
        Expiry::new(db.pool.clone(), Profiles::default())
            .clean()
            .await?;
        assert_eq!(
            timer(surviving.operation_id).await?,
            (expected_expiry, None)
        );
    }
    Expiry::new(db.pool.clone(), mute()).clean().await?;
    assert_eq!(timer(surviving.operation_id).await?, (None, expected_block));
    let expected_commands =
        i64::try_from(confirmed.len())? + i64::from(!should_rearm || refused_expiry);
    assert_eq!(
        db.count("support_enforcement_commands").await?,
        expected_commands
    );

    // Running the same repair again must retain a block for the current head.
    let mut tx = db.pool.begin().await?;
    restore::lock_restore(&mut tx, false).await?;
    lock_publication(&mut tx).await?;
    sqlx::query("SELECT support_rearm_enforcement_timer_after_rejection($1)")
        .bind(reopened.operation_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert_eq!(timer(surviving.operation_id).await?, (None, expected_block));
    if let Some(old_expiry) = old_expiry {
        let restarted_app = router(db.pool.clone(), on(120), identities()?);
        assert_eq!(
            status(&restarted_app, post(rejected(generation)?)).await?,
            StatusCode::OK
        );
        Expiry::new(db.pool.clone(), mute()).clean().await?;
        assert_eq!(timer(surviving.operation_id).await?, (None, expected_block));
        let expiry_commands = sqlx::query_as::<_, (Uuid, String, i64)>(
            "SELECT operation_id, command_digest, position FROM support_enforcement_commands
             WHERE sanction_stream_id=$1 AND intent='EXPIRE'",
        )
        .bind(surviving.sanction_stream_id)
        .fetch_all(&db.pool)
        .await?;
        assert_eq!(expiry_commands, [old_expiry]);

        let journal = BrowserJournal {
            profiles: mute(),
            policy_revision: Some(1),
            authority: None,
        };
        let target = Target {
            account: surviving.account_id,
            character: surviving.character_id,
            name: "Test character".into(),
        };
        let mut tx = db.pool.begin().await?;
        let rows = journal
            .restrictions(&mut tx, &target)
            .await
            .map_err(|error| format!("{error:?}"))?;
        let mute = rows
            .iter()
            .find(|row| row.profile.name() == "MUTE")
            .ok_or("mute panel missing")?;
        assert!(mute.expiry_blocked);
        assert_eq!(mute.actions, &[Action::Revoke]);
    }
    db.cleanup().await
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

#[tokio::test]
async fn overdue_alarm_uses_current_restore_epoch_and_retires_on_replacement_receipt() -> TestResult
{
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let mut tx = db.pool.begin().await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../../migrations/20261105170000_t10_rbac_audit.sql"),
        include_str!(
            "../../../../migrations/20261128130600_gap_ctl_17_enforcement_maintenance.sql"
        ),
    ))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let command = apply();
    let operation = command.operation_id;
    let bytes = command.encode()?;
    sqlx::query(
        "INSERT INTO support_enforcement_commands
            (position, operation_id, sanction_stream_id, decision_revision, intent, profile,
             account_id, character_id, command, command_digest, created_at)
         VALUES (1, $1, $2, $3, 'APPLY', 'MUTE', $4, $5, $6, $7, now() - interval '4 minutes')",
    )
    .bind(operation)
    .bind(command.sanction_stream_id)
    .bind(command.decision_revision)
    .bind(command.account_id)
    .bind(command.character_id)
    .bind(&bytes)
    .bind(digest(&bytes))
    .execute(&db.pool)
    .await?;
    let put_receipt = async |generation| {
        let body = receipt_at(generation);
        let receipt = Receipt::decode(&canonical::decode(body.as_bytes(), 1024, 4)?)?;
        Ok::<_, Box<dyn std::error::Error>>(ingest(&db.pool, &receipt, body.as_bytes()).await)
    };
    let reopen = async |restored, new| -> TestResult {
        let mut tx = db.pool.begin().await?;
        let event = Uuid::now_v7();
        insert_restore_notice(&mut tx, event, restored, new).await?;
        assert_eq!(reopen_in_tx(&mut tx, event, restored, new).await?, 1);
        tx.commit().await?;
        Ok(())
    };

    put_receipt(1).await??;
    reopen(1, 2).await?;
    // Upgrade data that already contains a reopen with only superseded evidence.
    let mut tx = db.pool.begin().await?;
    sqlx::raw_sql(concat!(
        include_str!(
            "../../../../migrations/20261202161600_support_enforcement_receipt_deadlines.sql"
        ),
        include_str!("../../../../migrations/20261207200220_support_enforcement_alarm_epochs.sql"),
        include_str!(
            "../../../../migrations/20261207200221_support_enforcement_receipt_windows.sql"
        ),
    ))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    assert!(matches!(put_receipt(1).await?, Err(Error::Conflict)));
    let scan = Scan::new(db.pool.clone());
    assert!(scan.overdue().await?.is_empty());
    let due: time::OffsetDateTime = sqlx::query_scalar(
        "SELECT published_at + interval '5 minutes' FROM support_enforcement_result_candidates
         WHERE operation_id=$1 AND result_epoch=2",
    )
    .bind(operation)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(scan.overdue_at(Some(due)).await?, [operation]);
    let restarted = Scan::new(db.pool.clone());
    assert!(restarted.overdue().await?.is_empty());

    put_receipt(2).await??;
    reopen(2, 3).await?;
    assert_eq!(db.count("support_enforcement_result_candidates").await?, 1);
    put_receipt(3).await??;
    assert_eq!(db.count("support_enforcement_result_candidates").await?, 0);
    assert!(restarted.overdue().await?.is_empty());
    assert_eq!(db.count("audit_log").await?, 1);
    db.cleanup().await
}

#[tokio::test]
async fn enforcement_preserves_unsigned_restore_generations() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let signed_max = i64::MAX as u64;
    let event = id(0x601);
    let mut tx = db.pool.begin().await?;
    insert_restore_notice(&mut tx, event, signed_max, signed_max + 1).await?;
    assert_eq!(
        reopen_in_tx(&mut tx, event, signed_max, signed_max + 1).await?,
        0
    );
    tx.rollback().await?;

    db.record(&apply()).await?;
    let app = router(db.pool.clone(), on(6000), identities()?);
    assert_eq!(
        status(
            &app,
            request(RESULTS_PATH, receipt_at(signed_max), Some(RESULTS))
        )
        .await?,
        StatusCode::OK
    );

    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        reopen_in_tx(&mut tx, event, 0, signed_max).await,
        Err(Error::Invalid)
    ));
    insert_restore_notice(&mut tx, event, signed_max, signed_max + 1).await?;
    assert!(matches!(
        reopen_in_tx(&mut tx, event, signed_max, signed_max + 1).await,
        Err(Error::Encoding)
    ));
    tx.rollback().await?;
    assert_eq!(db.count("character_restore_notices").await?, 0);
    assert_eq!(db.count("support_enforcement_restore_events").await?, 0);
    assert_eq!(db.count("support_enforcement_current_results").await?, 1);

    // The retained A3 result precedes the cut, so there's no enforcement work.
    let mut tx = db.pool.begin().await?;
    insert_restore_notice(&mut tx, event, signed_max + 1, u64::MAX).await?;
    for _ in 0..2 {
        assert_eq!(
            reopen_in_tx(&mut tx, event, signed_max + 1, u64::MAX).await?,
            0
        );
    }
    assert!(matches!(
        reopen_in_tx(&mut tx, event, signed_max, u64::MAX).await,
        Err(Error::Conflict)
    ));
    assert_eq!(outstanding_count_in_tx(&mut tx, event).await?, 0);
    tx.commit().await?;
    db.cleanup().await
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
pub(super) async fn wait_for_waiter(pool: &PgPool, blocker: i32, prefix: &str) -> TestResult<i32> {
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

#[tokio::test]
async fn late_receipt_deadlines_survive_upgrade_and_restore() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let mut tx = db.pool.begin().await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../../migrations/20261105170000_t10_rbac_audit.sql"),
        include_str!(
            "../../../../migrations/20261128130600_gap_ctl_17_enforcement_maintenance.sql"
        ),
        "ALTER TABLE support_enforcement_commands ALTER COLUMN created_at
            SET DEFAULT clock_timestamp()-interval '45 minutes';
         ALTER TABLE support_enforcement_results ALTER COLUMN received_at
            SET DEFAULT clock_timestamp()-interval '30 minutes';",
    ))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    db.record(&apply()).await?;
    db.record(&revoke()).await?;
    let app = router(db.pool.clone(), on(6000), identities()?);
    let submit =
        async |body: Vec<u8>| status(&app, request(RESULTS_PATH, body, Some(RESULTS))).await;
    assert_eq!(submit(receipt_at(2).into_bytes()).await?, StatusCode::OK);
    assert_eq!(submit(RESULT_REVOKED.to_vec()).await?, StatusCode::OK);
    // This original operation was already alarmed by the legacy worker.
    sqlx::query(
        "INSERT INTO audit_log (action, target, before, after, request_id)
         SELECT 'support.enforcement_result_overdue', operation_id::text, 'null'::jsonb,
                jsonb_build_object('published_at', created_at), uuidv7()
         FROM support_enforcement_commands WHERE operation_id=$1",
    )
    .bind(revoke().operation_id)
    .execute(&db.pool)
    .await?;
    assert_eq!(db.count("support_enforcement_result_candidates").await?, 0);

    let reopen = async |event, restored, generation, minutes_ago: i32| -> TestResult {
        let mut tx = db.pool.begin().await?;
        insert_restore_notice(&mut tx, event, restored, generation).await?;
        sqlx::query(
            "UPDATE character_restore_notices SET received_at=clock_timestamp()-make_interval(mins=>$2)
             WHERE restore_event_id=$1",
        )
        .bind(event)
        .bind(minutes_ago)
        .execute(&mut *tx)
        .await?;
        assert_eq!(reopen_in_tx(&mut tx, event, restored, generation).await?, 1);
        tx.commit().await?;
        Ok(())
    };
    reopen(id(0x601), 2, 3, 20).await?;
    sqlx::query(
        "ALTER TABLE support_enforcement_replacement_results ALTER COLUMN received_at
         SET DEFAULT clock_timestamp()-interval '8 minutes'",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(submit(receipt_at(3).into_bytes()).await?, StatusCode::OK);

    let mut tx = db.pool.begin().await?;
    sqlx::raw_sql(concat!(
        include_str!(
            "../../../../migrations/20261202161600_support_enforcement_receipt_deadlines.sql"
        ),
        include_str!("../../../../migrations/20261207200220_support_enforcement_alarm_epochs.sql"),
        include_str!(
            "../../../../migrations/20261207200221_support_enforcement_receipt_windows.sql"
        ),
    ))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let scan = crate::enforcement_overdue::Scan::new(db.pool.clone());
    let (worker, sibling) = tokio::join!(scan.overdue(), scan.overdue());
    let mut alarms = worker?;
    alarms.extend(sibling?);
    assert_eq!(alarms, [apply().operation_id, apply().operation_id]);

    reopen(id(0x602), 3, 4, 6).await?;
    sqlx::query(
        "ALTER TABLE support_enforcement_replacement_results ALTER COLUMN received_at
         SET DEFAULT clock_timestamp()",
    )
    .execute(&db.pool)
    .await?;
    let receipt = receipt_at(4);
    let wrong_digest = receipt.replace(&digest(COMMAND_APPLY), &"0".repeat(64));
    assert_ne!(wrong_digest, receipt);
    assert_eq!(
        submit(wrong_digest.into_bytes()).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(submit(receipt.as_bytes().to_vec()).await?, StatusCode::OK);
    assert_eq!(submit(receipt.into_bytes()).await?, StatusCode::OK);
    assert_eq!(scan.overdue().await?, [apply().operation_id]);
    assert!(scan.overdue().await?.is_empty());

    let epochs: Vec<i64> = sqlx::query_scalar(
        "SELECT (after->>'result_epoch')::bigint FROM audit_log
         WHERE action='support.enforcement_result_overdue' AND target=$1 ORDER BY 1",
    )
    .bind(apply().operation_id.to_string())
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(epochs, [0, 3, 4]);
    assert_eq!(db.count("audit_log").await?, 4);
    db.cleanup().await
}

#[test]
fn console_policy_revision_matches_staff_support_parsing() {
    let revision = |staff: Option<&str>, game: Option<&str>| {
        super::configured_policy_revision(&|key| match key {
            "PORTAL_STAFF_ENFORCEMENT_POLICY_REVISION" => staff.map(str::to_owned),
            "PORTAL_GAME_ENFORCEMENT_POLICY_REVISION" => game.map(str::to_owned),
            _ => None,
        })
    };
    assert_eq!(revision(None, Some("5")), Some(5));
    assert_eq!(revision(Some("5"), None), Some(5));
    assert_eq!(revision(Some("5"), Some("5")), Some(5));
    for (staff, game) in [
        (None, Some("05")),
        (None, Some("+5")),
        (Some("05"), None),
        (None, Some("0")),
        (Some("5"), Some("6")),
        (None, None),
    ] {
        assert_eq!(revision(staff, game), None, "{staff:?} {game:?}");
    }
}
