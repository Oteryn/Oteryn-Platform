#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Byte-exact proof of `docs/contracts/fixtures/native-oauth-ticket-v1` (token
//! cases) through the real `/oauth/token` router, plus the manifest digests of
//! native client fixture directories, and the client directory and channel
//! probe vectors against their declared consumer outcome.
use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::FromRequest,
    http::Request,
};
use std::{collections::BTreeSet, path::PathBuf};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const ACCOUNT: &str = "019a5f4a-2000-7000-8000-000000000003";

fn root(dir: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../docs/contracts/fixtures")
        .join(dir)
}
fn manifest(dir: &str) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(root(dir).join("manifest.json")).unwrap()).unwrap()
}
fn file(dir: &str, name: &str) -> Vec<u8> {
    std::fs::read(root(dir).join(name)).unwrap()
}
fn case<'a>(manifest: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    manifest["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["case"] == name)
        .unwrap_or_else(|| panic!("case {name} missing from manifest"))
}
fn text<'a>(value: &'a serde_json::Value, key: &str) -> &'a str {
    value[key].as_str().unwrap()
}

#[test]
fn native_client_fixture_manifests_match_their_files() {
    for dir in [
        "native-oauth-ticket-v1",
        "native-characters-v1",
        "client-directory-v1",
        "client-channel-probe-v1",
    ] {
        let manifest = manifest(dir);
        let mut listed = BTreeSet::new();
        for entry in manifest["files"].as_array().unwrap() {
            let name = text(entry, "file");
            let bytes = file(dir, name);
            assert_eq!(
                bytes.len() as u64,
                entry["bytes"].as_u64().unwrap(),
                "{name}"
            );
            let digest: String = hash_bytes(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(digest, text(entry, "sha256"), "{name}");
            assert!(!bytes.ends_with(b"\n"), "{name} has a trailing newline");
            listed.insert(name.to_owned());
        }
        let mut on_disk = BTreeSet::new();
        for entry in std::fs::read_dir(root(dir)).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if name != "manifest.json" && name != "README.md" {
                on_disk.insert(name);
            }
        }
        assert_eq!(listed, on_disk, "{dir}: every vector is listed once");
        for c in manifest["cases"].as_array().unwrap() {
            for key in ["request", "response"] {
                if let Some(name) = c[key].as_str() {
                    assert!(listed.contains(name), "{dir}: {name}");
                }
            }
        }
    }
}
/// The v1 consumer rules of `OTERYN_V2_CLIENT_DIRECTORY_CONTRACT.md`, applied
/// to each `client-directory-v1` vector; the result must match `client_outcome`.
fn directory_outcome(bytes: &[u8]) -> &'static str {
    const FORBIDDEN: [&str; 12] = [
        "host",
        "port",
        "endpoint",
        "endpoint_uri",
        "protocol",
        "protocol_profile",
        "ticket",
        "credential",
        "game_session",
        "admission",
        "route",
        "address",
    ];
    fn forbidden(v: &serde_json::Value) -> bool {
        match v {
            serde_json::Value::Object(o) => o
                .iter()
                .any(|(k, c)| FORBIDDEN.contains(&k.as_str()) || forbidden(c)),
            serde_json::Value::Array(a) => a.iter().any(forbidden),
            _ => false,
        }
    }
    fn bounded(v: &serde_json::Value, key: &str, max: usize) -> bool {
        v[key]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control))
    }
    fn list<'a>(
        v: &'a serde_json::Value,
        key: &str,
        max: usize,
    ) -> Option<&'a Vec<serde_json::Value>> {
        v[key].as_array().filter(|a| a.len() <= max)
    }
    let valid = |root: &serde_json::Value| -> bool {
        root["epoch"].is_u64()
            && list(root, "worlds", 256).is_some_and(|worlds| {
                worlds.iter().all(|w| {
                    bounded(w, "id", 96)
                        && bounded(w, "name", 96)
                        && list(w, "channels", 128).is_some_and(|cs| {
                            cs.iter().all(|c| {
                                bounded(c, "id", 96)
                                    && bounded(c, "name", 96)
                                    && bounded(c, "region", 32)
                                    && matches!(
                                        c["pvp_type"].as_str(),
                                        Some("OPTIONAL_PVP" | "OPEN_PVP")
                                    )
                            })
                        })
                        && list(w, "characters", 256).is_some_and(|cs| {
                            cs.iter()
                                .all(|c| bounded(c, "id", 96) && bounded(c, "name", 96))
                        })
                })
            })
    };
    match serde_json::from_slice::<serde_json::Value>(bytes) {
        _ if bytes.len() > 1_048_576 => "reject:ResponseTooLarge",
        Err(_) => "reject:InvalidPayload",
        Ok(v) if forbidden(&v) => "reject:ForbiddenGameplayField",
        Ok(v) if valid(&v) => "accept",
        Ok(_) => "reject:InvalidPayload",
    }
}

#[test]
fn client_directory_vectors_match_their_declared_outcome() {
    const DIR: &str = "client-directory-v1";
    let m = manifest(DIR);
    let cases = m["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 7);
    for c in cases {
        let name = text(c, "case");
        let body = file(DIR, text(c, "response"));
        assert_eq!(text(c, "path"), "/v1/client/directory", "{name}");
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        if c["status"] != 200 {
            // A non-200 directory response carries only the retryable error
            // body, and the client retries after `retry-after`.
            assert_eq!(c["status"], 503, "{name}");
            assert_eq!(
                parsed,
                serde_json::json!({"error": "directory_unavailable", "retryable": true}),
                "{name}"
            );
            assert_eq!(text(&c["response_headers"], "retry-after"), "60", "{name}");
            assert_eq!(text(c, "client_outcome"), "retryable HTTP 503", "{name}");
            continue;
        }
        assert_eq!(
            directory_outcome(&body),
            text(c, "client_outcome"),
            "{name}"
        );
        let anonymous = c["headers"].get("authorization").is_none();
        let characters = parsed["worlds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["characters"].as_array().unwrap().len())
            .sum::<usize>();
        if anonymous {
            assert_eq!(characters, 0, "{name}: anonymous bodies list no characters");
        } else {
            assert!(characters > 0, "{name}");
        }
    }
    assert_eq!(
        text(&case(&m, "directory-owner")["headers"], "authorization"),
        format!("Bearer {}", text(&m, "synthetic_access_token"))
    );
}
/// The v1 consumer rules of `OTERYN_V2_CLIENT_CHANNEL_PROBE_CONTRACT.md`,
/// applied to each probe list vector of `client-channel-probe-v1`.
fn probe_list_outcome(bytes: &[u8]) -> &'static str {
    const FORBIDDEN: [&str; 12] = [
        "host",
        "port",
        "endpoint",
        "endpoint_uri",
        "protocol",
        "protocol_profile",
        "ticket",
        "credential",
        "game_session",
        "admission",
        "route",
        "address",
    ];
    fn forbidden(v: &serde_json::Value) -> bool {
        match v {
            serde_json::Value::Object(o) => o
                .iter()
                .any(|(k, c)| FORBIDDEN.contains(&k.as_str()) || forbidden(c)),
            serde_json::Value::Array(a) => a.iter().any(forbidden),
            _ => false,
        }
    }
    fn probe_url(url: &str) -> bool {
        let Some(rest) = url.strip_prefix("https://") else {
            return false;
        };
        let Some((authority, path)) = rest.split_once('/') else {
            return false;
        };
        url.len() <= 256
            && !url.contains(['?', '#'])
            && !url.chars().any(|c| c.is_control() || c.is_whitespace())
            && !authority.is_empty()
            && !authority.contains(['@', ':'])
            && path == "v1/probe"
    }
    let valid = |root: &serde_json::Value| -> bool {
        let mut seen = BTreeSet::new();
        root["epoch"].is_u64()
            && root["probes"]
                .as_array()
                .filter(|a| a.len() <= 256 * 128)
                .is_some_and(|probes| {
                    probes.iter().all(|p| {
                        p["channel_id"].as_str().is_some_and(|id| {
                            !id.is_empty()
                                && id.len() <= 96
                                && !id.chars().any(char::is_control)
                                && seen.insert(id)
                        }) && p["probe_url"].as_str().is_some_and(probe_url)
                    })
                })
    };
    match serde_json::from_slice::<serde_json::Value>(bytes) {
        _ if bytes.len() > 262_144 => "reject:ResponseTooLarge",
        Err(_) => "reject:InvalidPayload",
        Ok(v) if forbidden(&v) => "reject:ForbiddenGameplayField",
        Ok(v) if valid(&v) => "accept",
        Ok(_) => "reject:InvalidPayload",
    }
}

#[test]
fn client_channel_probe_vectors_match_their_declared_outcome() {
    const DIR: &str = "client-channel-probe-v1";
    let m = manifest(DIR);
    let cases = m["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 5);
    for c in cases {
        let name = text(c, "case");
        let body = file(DIR, text(c, "response"));
        match text(c, "path") {
            "/v1/client/channel-probes" => {
                assert_eq!(c["status"], 200, "{name}");
                assert_eq!(
                    probe_list_outcome(&body),
                    text(c, "client_outcome"),
                    "{name}"
                );
            }
            "/v1/probe" => {
                assert_eq!(c["status"], 204, "{name}");
                assert!(body.is_empty(), "{name}: a probe answers with no body");
                assert_eq!(
                    c["response_headers"],
                    serde_json::json!({"cache-control": "no-store"}),
                    "{name}: no-store and no Access-Control-Allow-Origin"
                );
                assert_eq!(text(c, "client_outcome"), "accept", "{name}");
            }
            other => panic!("{name}: unexpected path {other}"),
        }
    }
    let directory: serde_json::Value =
        serde_json::from_slice(&file("client-directory-v1", "directory-anonymous.json")).unwrap();
    let channels: BTreeSet<&str> = directory["worlds"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|w| w["channels"].as_array().unwrap())
        .map(|c| text(c, "id"))
        .collect();
    let ok: serde_json::Value = serde_json::from_slice(&file(DIR, "probes-ok.json")).unwrap();
    let probes = ok["probes"].as_array().unwrap();
    let ids: BTreeSet<&str> = probes.iter().map(|p| text(p, "channel_id")).collect();
    let urls: BTreeSet<&str> = probes.iter().map(|p| text(p, "probe_url")).collect();
    assert_eq!(ids, channels, "probes-ok covers the directory's channels");
    assert_eq!(urls.len(), 2, "probes-ok uses two regional edges");
}
fn hash_bytes(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

/// The handler's own extractor and response type read and write these bytes.
#[tokio::test]
async fn token_fixtures_parse_with_the_handler_types() -> TestResult {
    const DIR: &str = "native-oauth-ticket-v1";
    let m = manifest(DIR);
    let form = |name: &str| {
        Request::post("/oauth/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(file(DIR, name)))
            .unwrap()
    };
    let axum::Form(code) =
        axum::Form::<TokenRequest>::from_request(form("token-request-code.form"), &())
            .await
            .map_err(|e| e.to_string())?;
    assert_eq!(code.grant_type, "authorization_code");
    assert_eq!(code.client_id, text(&m, "client_id"));
    assert_eq!(code.redirect_uri, text(&m, "redirect_uri"));
    assert_eq!(code.code, text(&m, "synthetic_authorization_code"));
    assert_eq!(code.code_verifier, text(&m, "code_verifier"));
    assert!(opaque(&code.code) && verifier(&code.code_verifier));
    assert_eq!(
        URL_SAFE_NO_PAD.encode(hash(&code.code_verifier)),
        text(&m, "code_challenge")
    );
    let axum::Form(refresh) =
        axum::Form::<TokenRequest>::from_request(form("token-request-refresh.form"), &())
            .await
            .map_err(|e| e.to_string())?;
    assert_eq!(refresh.grant_type, "refresh_token");
    assert_eq!(refresh.refresh_token, text(&m, "synthetic_refresh_token"));
    assert!(
        axum::Form::<TokenRequest>::from_request(form("token-request-unknown-field.form"), &())
            .await
            .is_err()
    );
    let placeholders = &m["placeholders"];
    let tokens = Tokens {
        token_type: "bearer",
        expires_in: 1800,
        access_token: text(placeholders, "access_token").into(),
        refresh_token: text(placeholders, "refresh_token").into(),
        scope: "game:ticket",
    };
    assert!(opaque(&tokens.access_token) && opaque(&tokens.refresh_token));
    assert_eq!(
        serde_json::to_vec(&tokens)?,
        file(DIR, "token-response.json")
    );
    Ok(())
}

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED OAuth fixture PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        // Generated from a UUID only, never from input.
        let schema = format!("oauth_fixture_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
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
    async fn close(self) -> TestResult {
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

/// Replaces the one random opaque value of `field` with its fixture placeholder.
fn normalize(body: &[u8], field: &str, placeholder: &str) -> (Vec<u8>, String) {
    let value: serde_json::Value = serde_json::from_slice(body).unwrap();
    let actual = value[field].as_str().unwrap().to_owned();
    assert!(opaque(&actual), "{field} is not a 32-byte base64url value");
    let text = std::str::from_utf8(body).unwrap();
    let from = format!(r#""{field}":"{actual}""#);
    assert_eq!(text.matches(&from).count(), 1, "{field}");
    let to = format!(r#""{field}":"{placeholder}""#);
    (text.replace(&from, &to).into_bytes(), actual)
}

/// Sends one manifest case and checks status, listed headers and body bytes.
/// Returns the raw body, before normalization.
async fn drive(app: &Router, m: &serde_json::Value, name: &str) -> Vec<u8> {
    const DIR: &str = "native-oauth-ticket-v1";
    let c = case(m, name);
    let mut request = Request::builder()
        .method(text(c, "method"))
        .uri(text(c, "path"));
    for (key, value) in c["headers"].as_object().unwrap() {
        request = request.header(key.as_str(), value.as_str().unwrap());
    }
    let body = c["request"]
        .as_str()
        .map_or_else(Vec::new, |f| file(DIR, f));
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    assert_eq!(
        u64::from(response.status().as_u16()),
        c["status"].as_u64().unwrap(),
        "{name}"
    );
    for (key, value) in c["response_headers"].as_object().unwrap() {
        assert_eq!(
            response
                .headers()
                .get(key.as_str())
                .map(|v| v.to_str().unwrap()),
            value.as_str(),
            "{name}: {key}"
        );
    }
    let raw = to_bytes(response.into_body(), 65536)
        .await
        .unwrap()
        .to_vec();
    let mut actual = raw.clone();
    for field in c["normalized"].as_array().unwrap() {
        let field = field.as_str().unwrap();
        actual = normalize(&actual, field, text(&m["placeholders"], field)).0;
    }
    let expected = c["response"]
        .as_str()
        .map_or_else(Vec::new, |f| file(DIR, f));
    assert_eq!(
        String::from_utf8_lossy(&actual),
        String::from_utf8_lossy(&expected),
        "{name}"
    );
    raw
}

#[tokio::test]
async fn pg_token_endpoint_matches_native_oauth_ticket_fixture() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let m = manifest("native-oauth-ticket-v1");
    let client = text(&m, "client_id");
    let redirect = text(&m, "redirect_uri");
    let config = Config {
        enabled: true,
        game_ticket_enabled: true,
        clients: vec![Client {
            client_id: client.into(),
            redirect_uris: vec![redirect.into()],
        }],
    };
    let account = Uuid::parse_str(ACCOUNT)?;
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'fixture-player@example.invalid','test-hash','active','en',now())")
        .bind(account).execute(&db.pool).await?;
    let code = authorize(
        &db.pool,
        &config,
        account,
        &Authorization {
            response_type: "code".into(),
            client_id: client.into(),
            redirect_uri: redirect.into(),
            scope: "game:ticket".into(),
            state: "fixture-state-0001".into(),
            code_challenge: text(&m, "code_challenge").into(),
            code_challenge_method: "S256".into(),
        },
    )
    .await
    .map_err(|e| format!("{e:?}"))?;
    // Pin the server-chosen code to the fixture's synthetic value.
    sqlx::query("UPDATE oauth_authorization_codes SET code_hash=$1 WHERE code_hash=$2")
        .bind(hash(text(&m, "synthetic_authorization_code")))
        .bind(hash(&code))
        .execute(&db.pool)
        .await?;
    let app = token_routes(db.pool.clone(), config);
    let mut covered = BTreeSet::new();

    let raw = drive(&app, &m, "token-code-success").await;
    let issued: serde_json::Value = serde_json::from_slice(&raw)?;
    let refresh = issued["refresh_token"].as_str().unwrap();
    assert_ne!(issued["access_token"], issued["refresh_token"]);
    sqlx::query("UPDATE oauth_tokens SET refresh_hash=$1 WHERE refresh_hash=$2")
        .bind(hash(text(&m, "synthetic_refresh_token")))
        .bind(hash(refresh))
        .execute(&db.pool)
        .await?;
    for name in [
        "token-code-success",
        "token-code-replay",
        "token-refresh-success",
        "token-unknown-field",
        "token-unsupported-grant",
        "token-unknown-client",
    ] {
        if name != "token-code-success" {
            drive(&app, &m, name).await;
        }
        covered.insert(name.to_owned());
    }
    let listed: BTreeSet<String> = m["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| text(c, "case").to_owned())
        .filter(|c| c.starts_with("token-"))
        .collect();
    assert_eq!(covered, listed);
    db.close().await
}
