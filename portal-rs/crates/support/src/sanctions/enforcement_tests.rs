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

const ENFORCEMENT_ALARM_EPOCHS: &str =
    include_str!("../../../../migrations/20261207200220_support_enforcement_alarm_epochs.sql");
const ENFORCEMENT_ALARM_DEADLINE: &str =
    include_str!("../../../../migrations/20261208100210_support_enforcement_preserve_deadline.sql");
const ENFORCEMENT_ALARM_BACKFILL: &str = include_str!(
    "../../../../migrations/20261209100940_support_enforcement_backfill_restore_alarms.sql"
);

const ENFORCEMENT_ALARM_PER_EPOCH: &str =
    include_str!("../../../../migrations/20261210101780_support_enforcement_alarm_per_epoch.sql");

async fn migrate_alarms(db: &Database, migration: &'static str) -> TestResult {
    let mut tx = db.pool.begin().await?;
    sqlx::raw_sql(migration).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

const ENFORCEMENT_ALARM_QUEUE: &str = concat!(
    include_str!("../../../../migrations/20261105170000_t10_rbac_audit.sql"),
    include_str!("../../../../migrations/20261128130600_gap_ctl_17_enforcement_maintenance.sql"),
);

// Model the deployed scan's writes before upgrading the schema.
async fn legacy_alarm_scan(db: &Database, age_minutes: i32) -> TestResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "WITH timing AS (
             SELECT -make_interval(mins => $1) AS shift
         ), retired AS (
             DELETE FROM support_enforcement_result_candidates
             WHERE published_at <= statement_timestamp() + (SELECT shift FROM timing) - interval '5 minutes'
             RETURNING operation_id, published_at
         )
         INSERT INTO audit_log (id, action, target, before, after, request_id, created_at)
         SELECT uuidv7(shift), 'support.enforcement_result_overdue', operation_id::text, 'null'::jsonb,
                jsonb_build_object('published_at', published_at), uuidv7(shift), statement_timestamp() + shift
         FROM retired CROSS JOIN timing RETURNING target::uuid",
    )
    .bind(age_minutes)
    .fetch_all(&db.pool)
    .await?)
}

async fn publish_alarm_command(
    db: &Database,
    position: i64,
    command: &Command,
    age_minutes: i32,
) -> TestResult<time::OffsetDateTime> {
    let bytes = command.encode()?;
    Ok(sqlx::query_scalar(
        "INSERT INTO support_enforcement_commands
            (position, operation_id, sanction_stream_id, decision_revision, intent, profile,
             account_id, character_id, command, command_digest, created_at)
         VALUES ($1, $2, $3, $4, $5, 'MUTE', $6, $7, $8, $9,
                 clock_timestamp() - make_interval(mins => $10)) RETURNING created_at",
    )
    .bind(position)
    .bind(command.operation_id)
    .bind(command.sanction_stream_id)
    .bind(command.decision_revision)
    .bind(command.intent.as_str())
    .bind(command.account_id)
    .bind(command.character_id)
    .bind(&bytes)
    .bind(digest(&bytes))
    .bind(age_minutes)
    .fetch_one(&db.pool)
    .await?)
}

async fn reopen_alarm_command(db: &Database, restored: u64, new: u64) -> TestResult {
    let mut tx = db.pool.begin().await?;
    let event = Uuid::now_v7();
    insert_restore_notice(&mut tx, event, restored, new).await?;
    assert_eq!(reopen_in_tx(&mut tx, event, restored, new).await?, 1);
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn overdue_alarm_uses_current_restore_epoch_and_retires_on_replacement_receipt() -> TestResult
{
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    migrate_alarms(&db, ENFORCEMENT_ALARM_QUEUE).await?;

    let command = apply();
    let operation = command.operation_id;
    let deadline = publish_alarm_command(&db, 1, &command, 0).await? + time::Duration::minutes(5);
    let put_receipt = async |generation| {
        let body = receipt_at(generation);
        let receipt = Receipt::decode(&canonical::decode(body.as_bytes(), 1024, 4)?)?;
        Ok::<_, Box<dyn std::error::Error>>(ingest(&db.pool, &receipt, body.as_bytes()).await)
    };
    put_receipt(1).await??;
    reopen_alarm_command(&db, 1, 2).await?;
    // Upgrade data that already contains a reopen with only superseded evidence.
    migrate_alarms(&db, ENFORCEMENT_ALARM_EPOCHS).await?;
    migrate_alarms(&db, ENFORCEMENT_ALARM_DEADLINE).await?;
    migrate_alarms(&db, ENFORCEMENT_ALARM_BACKFILL).await?;
    migrate_alarms(&db, ENFORCEMENT_ALARM_PER_EPOCH).await?;
    assert!(matches!(put_receipt(1).await?, Err(Error::Conflict)));
    let scan = Scan::new(db.pool.clone());
    assert_eq!(scan.overdue_at(deadline).await?, [operation]);
    let restarted = Scan::new(db.pool.clone());
    assert!(restarted.overdue_at(deadline).await?.is_empty());

    put_receipt(2).await??;
    reopen_alarm_command(&db, 2, 3).await?;
    assert_eq!(db.count("support_enforcement_alarm_candidates").await?, 1);
    put_receipt(3).await??;
    assert_eq!(db.count("support_enforcement_alarm_candidates").await?, 0);
    assert!(restarted.overdue_at(deadline).await?.is_empty());
    assert_eq!(db.count("audit_log").await?, 1);
    db.cleanup().await
}

async fn overdue_alarm_fixture(replacement: bool) -> TestResult<(Database, Router, u64)> {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    migrate_alarms(&db, ENFORCEMENT_ALARM_QUEUE).await?;
    migrate_alarms(&db, ENFORCEMENT_ALARM_EPOCHS).await?;
    publish_alarm_command(&db, 1, &apply(), 6).await?;
    let app = router(db.pool.clone(), on(6000), identities()?);
    if replacement {
        // The original receipt arrived before the deadline. Its replacement
        // will be the first receipt in the reopened epoch, after the deadline.
        sqlx::query(
            "ALTER TABLE support_enforcement_results ALTER COLUMN received_at
             SET DEFAULT clock_timestamp() - interval '2 minutes'",
        )
        .execute(&db.pool)
        .await?;
        assert_eq!(
            status(&app, request(RESULTS_PATH, RESULT_APPLIED, Some(RESULTS))).await?,
            StatusCode::OK
        );
        reopen_alarm_command(&db, 1, 2).await?;
    }
    Ok((db, app, if replacement { 2 } else { 1 }))
}

#[tokio::test]
async fn late_receipt_preserves_overdue_alarm_across_worker_restart() -> TestResult {
    use crate::enforcement_overdue::Scan;
    use sqlx::postgres::PgListener;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let operation = apply().operation_id;
    for replacement in [false, true] {
        let (db, app, generation) = overdue_alarm_fixture(replacement).await?;
        migrate_alarms(&db, ENFORCEMENT_ALARM_DEADLINE).await?;
        migrate_alarms(&db, ENFORCEMENT_ALARM_BACKFILL).await?;
        migrate_alarms(&db, ENFORCEMENT_ALARM_PER_EPOCH).await?;
        let scan = Scan::new(db.pool.clone());
        let body = receipt_at(generation);
        assert_eq!(
            status(&app, request(RESULTS_PATH, body.clone(), Some(READER))).await?,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(&app, request(RESULTS_PATH, "{}", Some(RESULTS))).await?,
            StatusCode::BAD_REQUEST
        );
        if replacement {
            assert_eq!(
                status(&app, request(RESULTS_PATH, RESULT_APPLIED, Some(RESULTS))).await?,
                StatusCode::CONFLICT
            );
        }

        // Stall the real A3 INSERT after it takes the command lock. The scan
        // skips the lock while the receipt is outstanding and must find the
        // same deadline after A3 commits.
        let mut gate = db.pool.begin().await?;
        let (table, lock) = if replacement {
            (
                "support_enforcement_replacement_results",
                "LOCK TABLE support_enforcement_replacement_results IN SHARE MODE",
            )
        } else {
            (
                "support_enforcement_results",
                "LOCK TABLE support_enforcement_results IN SHARE MODE",
            )
        };
        sqlx::query(lock).execute(&mut *gate).await?;
        let scan_then_release = async {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE relation = $1::regclass
                                        AND mode = 'RowExclusiveLock' AND NOT granted)",
                    )
                    .bind(table)
                    .fetch_one(&db.pool)
                    .await?;
                    if waiting {
                        return Ok::<_, sqlx::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await??;
            assert!(scan.overdue().await?.is_empty());
            assert_eq!(db.count("audit_log").await?, 0);
            gate.rollback().await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        let (response, scanned) = tokio::join!(
            send(&app, request(RESULTS_PATH, body.clone(), Some(RESULTS))),
            scan_then_release
        );
        scanned?;
        let (code, bytes, _) = response?;
        assert_eq!((code, bytes.as_slice()), (StatusCode::OK, RESULT_ACK));
        assert_eq!(db.count("support_enforcement_current_results").await?, 1);
        let reconciled = reconcile_items(&app).await?;
        assert_eq!(reconciled[0]["state"], "APPLIED");
        assert_eq!(db.count("audit_log").await?, 0);

        let mut listener = PgListener::connect_with(&db.pool).await?;
        listener.listen("oteryn_operator_alerts").await?;
        let restarted = Scan::new(db.pool.clone());
        let competing = Scan::new(db.pool.clone());
        let (first, second) = tokio::join!(restarted.overdue(), competing.overdue());
        assert_eq!([first?, second?].concat(), [operation]);
        let alarm_id: Uuid = sqlx::query_scalar(
            "SELECT alarm.id FROM audit_log alarm
             JOIN support_enforcement_commands command ON alarm.target = command.operation_id::text
             WHERE alarm.action = 'support.enforcement_result_overdue' AND command.operation_id = $1
               AND alarm.actor IS NULL AND alarm.before = 'null'::jsonb
               AND alarm.after = jsonb_build_object('published_at', command.created_at,
                                                        'result_epoch', $2::bigint)",
        )
        .bind(operation)
        .bind(if replacement { 2_i64 } else { 0 })
        .fetch_one(&db.pool)
        .await?;
        let notice = tokio::time::timeout(Duration::from_secs(2), listener.recv()).await??;
        assert_eq!(notice.payload(), alarm_id.to_string());
        drop(listener);
        let (code, bytes, _) = send(&app, request(RESULTS_PATH, body, Some(RESULTS))).await?;
        assert_eq!((code, bytes.as_slice()), (StatusCode::OK, RESULT_ACK));
        assert!(restarted.overdue().await?.is_empty());
        assert_eq!(db.count("audit_log").await?, 1);
        assert_eq!(reconcile_items(&app).await?, reconciled);
        db.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn deadline_migration_recovers_erased_candidates_without_repeating_alarms() -> TestResult {
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    for replacement in [false, true] {
        let (db, app, generation) = overdue_alarm_fixture(replacement).await?;
        assert_eq!(
            status(
                &app,
                request(RESULTS_PATH, receipt_at(generation), Some(RESULTS))
            )
            .await?,
            StatusCode::OK
        );
        assert!(legacy_alarm_scan(&db, 0).await?.is_empty());

        // A different legacy operation already raised its E7 alarm before
        // getting a late receipt. The backfill must leave that alarm alone.
        let already_alarmed = revoke();
        publish_alarm_command(&db, 2, &already_alarmed, 6).await?;
        assert_eq!(
            legacy_alarm_scan(&db, 0).await?,
            [already_alarmed.operation_id]
        );
        let body = std::str::from_utf8(RESULT_REVOKED)?.replace(
            r#""recovery_generation":1"#,
            &format!(r#""recovery_generation":{generation}"#),
        );
        sqlx::query(
            "ALTER TABLE support_enforcement_results ALTER COLUMN received_at SET DEFAULT clock_timestamp()",
        )
        .execute(&db.pool)
        .await?;
        assert_eq!(
            status(&app, request(RESULTS_PATH, body, Some(RESULTS))).await?,
            StatusCode::OK
        );

        migrate_alarms(&db, ENFORCEMENT_ALARM_DEADLINE).await?;
        migrate_alarms(&db, ENFORCEMENT_ALARM_BACKFILL).await?;
        migrate_alarms(&db, ENFORCEMENT_ALARM_PER_EPOCH).await?;
        let scan = Scan::new(db.pool.clone());
        assert_eq!(scan.overdue().await?, [apply().operation_id]);
        assert!(scan.overdue().await?.is_empty());
        assert_eq!(db.count("audit_log").await?, 2);
        db.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn backfill_recovers_replacement_epoch_after_an_original_alarm() -> TestResult {
    use crate::{enforcement_overdue::Scan, sanctions::enforcement_maintenance::Maintenance};
    use oteryn_db::outbox::Cleanup;
    use sqlx::postgres::PgListener;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    for replacement_alarmed in [false, true] {
        let db = Database::new().await?.ok_or("PostgreSQL required")?;
        migrate_alarms(&db, ENFORCEMENT_ALARM_QUEUE).await?;
        migrate_alarms(&db, ENFORCEMENT_ALARM_EPOCHS).await?;
        let command = apply();
        let operation = command.operation_id;
        publish_alarm_command(&db, 1, &command, 24).await?;
        assert_eq!(legacy_alarm_scan(&db, 13).await?, [operation]);

        let app = router(db.pool.clone(), on(6000), identities()?);
        let post = |body| request(RESULTS_PATH, body, Some(RESULTS));
        // Place the verified reopen more than five minutes before the A3 receipt.
        sqlx::raw_sql(
            "ALTER TABLE support_enforcement_results ALTER COLUMN received_at
             SET DEFAULT clock_timestamp() - interval '12 minutes 30 seconds';
             ALTER TABLE character_restore_notices ALTER COLUMN received_at
             SET DEFAULT clock_timestamp() - interval '12 minutes'",
        )
        .execute(&db.pool)
        .await?;
        assert_eq!(status(&app, post(receipt_at(1))).await?, StatusCode::OK);
        reopen_alarm_command(&db, 1, 2).await?;
        if replacement_alarmed {
            assert_eq!(legacy_alarm_scan(&db, 6).await?, [operation]);
        }
        for (body, peer, code) in [
            (receipt_at(2), READER, StatusCode::UNAUTHORIZED),
            ("{}".into(), RESULTS, StatusCode::BAD_REQUEST),
            (receipt_at(1), RESULTS, StatusCode::CONFLICT),
        ] {
            assert_eq!(
                status(&app, request(RESULTS_PATH, body, Some(peer))).await?,
                code
            );
        }
        assert_eq!(
            db.count("support_enforcement_replacement_results").await?,
            0
        );
        let body = receipt_at(2);
        assert_eq!(status(&app, post(body.clone())).await?, StatusCode::OK);
        assert!(legacy_alarm_scan(&db, 0).await?.is_empty());
        migrate_alarms(&db, ENFORCEMENT_ALARM_DEADLINE).await?;
        assert_eq!(db.count("support_enforcement_result_candidates").await?, 0);
        migrate_alarms(&db, ENFORCEMENT_ALARM_BACKFILL).await?;
        migrate_alarms(&db, ENFORCEMENT_ALARM_PER_EPOCH).await?;
        let disabled = Maintenance::new(db.pool.clone(), Settings::default());
        disabled.clean().await?;
        assert_eq!(
            db.count("audit_log").await?,
            1 + i64::from(replacement_alarmed)
        );

        let mut listener = PgListener::connect_with(&db.pool).await?;
        listener.listen("oteryn_operator_alerts").await?;
        let restarted = Scan::new(db.pool.clone());
        let competing = Scan::new(db.pool.clone());
        let (first, second) = tokio::join!(restarted.overdue(), competing.overdue());
        let actual = [first?, second?].concat();
        if replacement_alarmed {
            assert!(actual.is_empty());
        } else {
            assert_eq!(actual, [operation]);
            let notice = tokio::time::timeout(Duration::from_secs(2), listener.recv()).await??;
            let alarm_id: Uuid = sqlx::query_scalar(
                "SELECT id FROM audit_log WHERE action = 'support.enforcement_result_overdue'
                    AND target = $1 AND actor IS NULL AND after->'result_epoch' = '2'::jsonb",
            )
            .bind(operation.to_string())
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(notice.payload(), alarm_id.to_string());
        }
        drop(listener);
        assert_eq!(status(&app, post(body)).await?, StatusCode::OK);
        assert_eq!(
            db.count("support_enforcement_replacement_results").await?,
            1
        );
        assert_eq!(reconcile_items(&app).await?[0]["state"], "APPLIED");
        assert!(restarted.overdue().await?.is_empty());
        assert_eq!(db.count("audit_log").await?, 2);
        db.cleanup().await?;
    }
    Ok(())
}

async fn migrate_previous_alarm_versions(db: &Database) -> TestResult {
    migrate_alarms(db, ENFORCEMENT_ALARM_DEADLINE).await?;
    migrate_alarms(db, ENFORCEMENT_ALARM_BACKFILL).await
}

async fn post_alarm_receipt(app: &Router, generation: u64) -> TestResult {
    let (code, body, _) = send(
        app,
        request(RESULTS_PATH, receipt_at(generation), Some(RESULTS)),
    )
    .await?;
    assert_eq!((code, body.as_slice()), (StatusCode::OK, RESULT_ACK));
    Ok(())
}

async fn alarm_epochs(db: &Database) -> TestResult<Vec<Option<i64>>> {
    Ok(sqlx::query_scalar(
        "SELECT (after->>'result_epoch')::bigint FROM audit_log
         WHERE action = 'support.enforcement_result_overdue' AND actor IS NULL AND target = $1
         ORDER BY (after->>'result_epoch')::bigint NULLS FIRST",
    )
    .bind(apply().operation_id.to_string())
    .fetch_all(&db.pool)
    .await?)
}

#[tokio::test]
async fn delayed_worker_keeps_two_late_restore_epochs_until_alarm_commit() -> TestResult {
    use crate::{enforcement_overdue::Scan, sanctions::enforcement_maintenance::Maintenance};
    use oteryn_db::outbox::Cleanup;
    use sqlx::postgres::PgListener;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (db, app, _) = overdue_alarm_fixture(true).await?;
    migrate_previous_alarm_versions(&db).await?;
    migrate_alarms(&db, ENFORCEMENT_ALARM_PER_EPOCH).await?;
    post_alarm_receipt(&app, 2).await?;
    reopen_alarm_command(&db, 2, 3).await?;

    for (body, peer, code) in [
        (receipt_at(3), READER, StatusCode::UNAUTHORIZED),
        ("{}".into(), RESULTS, StatusCode::BAD_REQUEST),
        (receipt_at(2), RESULTS, StatusCode::CONFLICT),
    ] {
        assert_eq!(
            status(&app, request(RESULTS_PATH, body, Some(peer))).await?,
            code
        );
    }
    assert_eq!(
        db.count("support_enforcement_replacement_results").await?,
        1
    );
    post_alarm_receipt(&app, 3).await?;
    post_alarm_receipt(&app, 3).await?;
    let reconciled = reconcile_items(&app).await?;

    Maintenance::new(db.pool.clone(), Settings::default())
        .clean()
        .await?;
    assert!(alarm_epochs(&db).await?.is_empty());
    sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT test_refuse_overdue_alarm CHECK (action <> 'support.enforcement_result_overdue')")
        .execute(&db.pool)
        .await?;
    assert!(Scan::new(db.pool.clone()).overdue().await.is_err());
    assert!(alarm_epochs(&db).await?.is_empty());
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT test_refuse_overdue_alarm")
        .execute(&db.pool)
        .await?;

    let mut listener = PgListener::connect_with(&db.pool).await?;
    listener.listen("oteryn_operator_alerts").await?;
    let restarted = Scan::new(db.pool.clone());
    let competing = Scan::new(db.pool.clone());
    let (first, second) = tokio::join!(restarted.overdue(), competing.overdue());
    assert_eq!([first?, second?].concat(), [apply().operation_id; 2]);
    assert_eq!(alarm_epochs(&db).await?, [Some(2), Some(3)]);
    let mut notified = Vec::new();
    for _ in 0..2 {
        let notice = tokio::time::timeout(Duration::from_secs(2), listener.recv()).await??;
        notified.push(Uuid::parse_str(notice.payload())?);
    }
    notified.sort_unstable();
    let committed: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM audit_log ORDER BY id")
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(notified, committed);
    drop(listener);
    post_alarm_receipt(&app, 3).await?;
    assert_eq!(reconcile_items(&app).await?, reconciled);
    assert!(restarted.overdue().await?.is_empty());
    assert_eq!(alarm_epochs(&db).await?, [Some(2), Some(3)]);
    db.cleanup().await
}

#[tokio::test]
async fn upgrade_recovers_each_late_restore_without_prior_alarms() -> TestResult {
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (db, app, _) = overdue_alarm_fixture(true).await?;
    post_alarm_receipt(&app, 2).await?;
    reopen_alarm_command(&db, 2, 3).await?;
    post_alarm_receipt(&app, 3).await?;
    assert!(legacy_alarm_scan(&db, 0).await?.is_empty());
    migrate_previous_alarm_versions(&db).await?;
    assert_eq!(db.count("support_enforcement_result_candidates").await?, 1);
    migrate_alarms(&db, ENFORCEMENT_ALARM_PER_EPOCH).await?;

    let scan = Scan::new(db.pool.clone());
    assert_eq!(scan.overdue().await?, [apply().operation_id; 2]);
    assert_eq!(alarm_epochs(&db).await?, [Some(2), Some(3)]);
    assert!(scan.overdue().await?.is_empty());
    db.cleanup().await
}

#[tokio::test]
async fn upgrade_recovers_original_breach_and_keeps_legacy_replacement_alarm() -> TestResult {
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (db, app, _) = overdue_alarm_fixture(false).await?;
    sqlx::raw_sql(
        "ALTER TABLE support_enforcement_results ALTER COLUMN received_at
         SET DEFAULT clock_timestamp() - interval '45 seconds';
         ALTER TABLE character_restore_notices ALTER COLUMN received_at
         SET DEFAULT clock_timestamp() - interval '30 seconds'",
    )
    .execute(&db.pool)
    .await?;
    post_alarm_receipt(&app, 1).await?;
    assert!(legacy_alarm_scan(&db, 0).await?.is_empty());
    reopen_alarm_command(&db, 1, 2).await?;
    assert_eq!(legacy_alarm_scan(&db, 0).await?, [apply().operation_id]);
    let legacy_alarm: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(a) FROM audit_log a")
        .fetch_one(&db.pool)
        .await?;
    post_alarm_receipt(&app, 2).await?;
    migrate_previous_alarm_versions(&db).await?;
    migrate_alarms(&db, ENFORCEMENT_ALARM_PER_EPOCH).await?;

    let scan = Scan::new(db.pool.clone());
    assert_eq!(scan.overdue().await?, [apply().operation_id]);
    assert_eq!(alarm_epochs(&db).await?, [None, Some(0)]);
    assert!(scan.overdue().await?.is_empty());
    let preserved: serde_json::Value =
        sqlx::query_scalar("SELECT to_jsonb(a) FROM audit_log a WHERE id::text = $1")
            .bind(legacy_alarm["id"].as_str().ok_or("missing alarm id")?)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(preserved, legacy_alarm);
    db.cleanup().await
}

#[tokio::test]
async fn missed_epoch_without_any_receipt_survives_restore_live_and_on_upgrade() -> TestResult {
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    for upgrade in [false, true] {
        let (db, app, _) = overdue_alarm_fixture(true).await?;
        if !upgrade {
            migrate_previous_alarm_versions(&db).await?;
            migrate_alarms(&db, ENFORCEMENT_ALARM_PER_EPOCH).await?;
        }
        // The participant carries outstanding epoch 2 forward. An epoch 3
        // receipt cannot clear the window that expired without an epoch 2 receipt.
        reopen_alarm_command(&db, 2, 3).await?;
        post_alarm_receipt(&app, 3).await?;
        if upgrade {
            migrate_previous_alarm_versions(&db).await?;
            migrate_alarms(&db, ENFORCEMENT_ALARM_PER_EPOCH).await?;
        }
        let scan = Scan::new(db.pool.clone());
        assert_eq!(scan.overdue().await?, [apply().operation_id; 2]);
        assert_eq!(alarm_epochs(&db).await?, [Some(2), Some(3)]);
        assert!(scan.overdue().await?.is_empty());
        db.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn supersession_before_deadline_retires_only_the_closed_epoch() -> TestResult {
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    for upgrade in [false, true] {
        let db = Database::new().await?.ok_or("PostgreSQL required")?;
        migrate_alarms(&db, ENFORCEMENT_ALARM_QUEUE).await?;
        migrate_alarms(&db, ENFORCEMENT_ALARM_EPOCHS).await?;
        if !upgrade {
            migrate_previous_alarm_versions(&db).await?;
            migrate_alarms(&db, ENFORCEMENT_ALARM_PER_EPOCH).await?;
        }
        let published = publish_alarm_command(&db, 1, &apply(), 0).await?;
        let app = router(db.pool.clone(), on(6000), identities()?);
        post_alarm_receipt(&app, 1).await?;
        reopen_alarm_command(&db, 1, 2).await?;

        let event = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        insert_restore_notice(&mut tx, event, 2, 3).await?;
        assert_eq!(reopen_in_tx(&mut tx, event, 2, 3).await?, 1);
        tx.rollback().await?;
        assert_eq!(db.count("support_enforcement_reopens").await?, 1);

        let mut tx = db.pool.begin().await?;
        insert_restore_notice(&mut tx, event, 2, 3).await?;
        assert_eq!(reopen_in_tx(&mut tx, event, 2, 3).await?, 1);
        tx.commit().await?;
        let mut retry = db.pool.begin().await?;
        assert!(matches!(
            reopen_in_tx(&mut retry, event, 1, 3).await,
            Err(Error::Conflict)
        ));
        assert_eq!(reopen_in_tx(&mut retry, event, 2, 3).await?, 1);
        retry.commit().await?;
        if upgrade {
            migrate_previous_alarm_versions(&db).await?;
            migrate_alarms(&db, ENFORCEMENT_ALARM_PER_EPOCH).await?;
        }
        let scan = Scan::new(db.pool.clone());
        let deadline = published + time::Duration::minutes(5);
        assert!(
            scan.overdue_at(deadline - time::Duration::microseconds(1))
                .await?
                .is_empty()
        );
        assert_eq!(scan.overdue_at(deadline).await?, [apply().operation_id]);
        assert_eq!(alarm_epochs(&db).await?, [Some(3)]);
        assert!(scan.overdue_at(deadline).await?.is_empty());
        db.cleanup().await?;
    }
    Ok(())
}

#[derive(Clone)]
struct AlarmAuditor(Uuid);

impl oteryn_admin::web::StaffSession for AlarmAuditor {
    async fn resolve(
        &self,
        _: &oteryn_web::session::BrowserSession,
    ) -> Option<oteryn_admin::web::StaffIdentity> {
        Some(oteryn_admin::web::StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}

impl oteryn_admin::rbac::AccountStateReader for AlarmAuditor {
    async fn state(
        &self,
        _: Uuid,
    ) -> Result<oteryn_admin::rbac::AccountState, oteryn_admin::rbac::AccountStateUnavailable> {
        Ok(oteryn_admin::rbac::AccountState::Active)
    }

    async fn authenticated_in(
        &self,
        _: &mut sqlx::PgConnection,
        actor: oteryn_admin::rbac::CheckContext,
    ) -> Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        Ok(actor.account == self.0 && actor.mfa_verified)
    }
}

#[tokio::test]
async fn distinct_epoch_alarms_reach_bilingual_staff_audit_and_evidence_export() -> TestResult {
    use crate::enforcement_overdue::Scan;
    use oteryn_admin::{console::access, web};
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::empty().await?.ok_or("PostgreSQL required")?;
    oteryn_db::migrate(&db.pool).await?;
    sqlx::raw_sql(
        "ALTER TABLE support_enforcement_commands ALTER COLUMN created_at
         SET DEFAULT clock_timestamp() - interval '3 days';
         ALTER TABLE support_enforcement_results ALTER COLUMN received_at
         SET DEFAULT clock_timestamp() - interval '3 days' + interval '1 minute';
         ALTER TABLE character_restore_notices ALTER COLUMN received_at
         SET DEFAULT clock_timestamp() - interval '2 days';
         ALTER TABLE support_enforcement_replacement_results ALTER COLUMN received_at
         SET DEFAULT clock_timestamp() - interval '2 days'",
    )
    .execute(&db.pool)
    .await?;
    db.record(&apply()).await?;
    let wire = router(db.pool.clone(), on(6000), identities()?);
    for generation in 1..=3 {
        if generation > 1 {
            reopen_alarm_command(&db, generation - 1, generation).await?;
        }
        post_alarm_receipt(&wire, generation).await?;
    }
    let yesterday: time::OffsetDateTime = sqlx::query_scalar(
        "SELECT date_trunc('day', clock_timestamp(), 'UTC') - interval '12 hours'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        Scan::new(db.pool.clone()).overdue_at(yesterday).await?,
        [apply().operation_id; 2]
    );

    let auditor = AlarmAuditor(Uuid::now_v7());
    let other_staff = AlarmAuditor(Uuid::now_v7());
    sqlx::raw_sql(
        "INSERT INTO roles (key) VALUES ('no_audit_fixture');
         INSERT INTO role_permissions (role_id, permission)
         SELECT id, 'admin.access' FROM roles WHERE key = 'no_audit_fixture'",
    )
    .execute(&db.pool)
    .await?;
    for (actor, role) in [
        (&auditor, "platform_admin"),
        (&other_staff, "no_audit_fixture"),
    ] {
        sqlx::query(
            "INSERT INTO account_roles (account_id, role_id)
             SELECT $1, id FROM roles WHERE key = $2",
        )
        .bind(actor.0)
        .bind(role)
        .execute(&db.pool)
        .await?;
    }
    let panel = web::PanelConfig {
        admin_panel: true,
        host: "staff.test".into(),
    };
    let admin = |actor: AlarmAuditor| {
        let flags = access::Flags { console: true };
        let backend = access::StoredMetadata::new(
            db.pool.clone(),
            flags,
            actor.clone(),
            oteryn_admin::control::Config::default(),
        );
        let console = access::router(
            db.pool.clone(),
            flags,
            panel.clone(),
            actor.clone(),
            actor.clone(),
            backend,
        );
        console.merge(web::router(
            db.pool.clone(),
            panel.clone(),
            actor.clone(),
            actor,
        ))
    };
    let authorized = admin(auditor);
    let denied = admin(other_staff);
    let day = yesterday.date().to_string();
    for lang in ["en", "pl"] {
        let uri = format!(
            "/admin/console/audit?lang={lang}&operation=support.enforcement_result_overdue&target={}",
            apply().operation_id
        );
        let list = || {
            Request::get(&uri)
                .header(header::HOST, "staff.test")
                .body(Body::empty())
        };
        let response = authorized.clone().oneshot(list()?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
        assert!(html.contains(&format!(r#"<html lang="{lang}">"#)));
        for id in sqlx::query_scalar::<_, Uuid>(
            "SELECT request_id FROM audit_log WHERE action = 'support.enforcement_result_overdue'",
        )
        .fetch_all(&db.pool)
        .await?
        {
            assert!(html.contains(&id.to_string()));
        }
        assert_eq!(
            denied.clone().oneshot(list()?).await?.status(),
            StatusCode::FORBIDDEN
        );

        let page = || {
            Request::get("/admin/audit-evidence")
                .header(header::HOST, "staff.test")
                .header(header::ACCEPT_LANGUAGE, lang)
                .body(Body::empty())
        };
        assert_eq!(
            denied.clone().oneshot(page()?).await?.status(),
            StatusCode::FORBIDDEN
        );
        let response = authorized.clone().oneshot(page()?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .ok_or("missing cookie")?
            .to_str()?
            .split(';')
            .next()
            .ok_or("empty cookie")?
            .to_owned();
        let html = String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
        assert!(html.contains(&format!(r#"<html lang="{lang}">"#)));
        let (_, csrf) = html
            .split_once("name=\"_csrf\" value=\"")
            .ok_or("missing CSRF input")?;
        let (csrf, _) = csrf.split_once('"').ok_or("missing CSRF token")?;
        let export = |token: &str, date: &str| {
            Request::post("/admin/audit-evidence")
                .header(header::HOST, "staff.test")
                .header(header::ORIGIN, "https://staff.test")
                .header(header::ACCEPT_LANGUAGE, lang)
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string([
                    ("day", date),
                    ("_csrf", token),
                ])?))
                .map_err(Box::<dyn std::error::Error>::from)
        };
        assert_eq!(
            authorized
                .clone()
                .oneshot(export("invalid", &day)?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            authorized
                .clone()
                .oneshot(export(csrf, "invalid")?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let response = authorized.clone().oneshot(export(csrf, &day)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let evidence: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 200_000).await?)?;
        let entries = evidence["entries"]
            .as_array()
            .ok_or("missing export entries")?;
        let alarms: Vec<_> = entries
            .iter()
            .map(|entry| &entry["record"])
            .filter(|record| record["action"] == "support.enforcement_result_overdue")
            .collect();
        assert_eq!(alarms.len(), 2);
        assert_ne!(alarms[0]["after_digest"], alarms[1]["after_digest"]);
        assert_eq!(alarms[0]["target"], apply().operation_id.to_string());
        assert_eq!(alarms[1]["target"], alarms[0]["target"]);
    }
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
    db.record(&apply()).await?;
    db.record(&revoke()).await?;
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
    db.record(&apply()).await?;
    db.record(&revoke()).await?;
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
