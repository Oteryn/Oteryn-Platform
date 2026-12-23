use super::*;
use axum::{
    Extension,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;
struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED OAuth PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("oauth_test_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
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
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    async fn account(&self) -> Result<Uuid, sqlx::Error> {
        sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,'test-hash','active','en',now()) RETURNING id").bind(format!("{}@example.test",Uuid::now_v7())).fetch_one(&self.pool).await
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
fn config() -> Config {
    Config {
        enabled: true,
        game_ticket_enabled: true,
        clients: vec![Client {
            client_id: "native-test".into(),
            redirect_uris: vec!["http://127.0.0.1:43210/callback".into()],
        }],
    }
}
// SOURCE: RFC 7636 Appendix B, public PKCE S256 test vector.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
fn authorization() -> Authorization {
    Authorization {
        response_type: "code".into(),
        client_id: "native-test".into(),
        redirect_uri: "http://127.0.0.1:43210/callback".into(),
        scope: "game:ticket".into(),
        state: "random-state-for-test".into(),
        code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into(),
        code_challenge_method: "S256".into(),
    }
}
fn code_request() -> TokenRequest {
    TokenRequest {
        grant_type: "authorization_code".into(),
        client_id: "native-test".into(),
        redirect_uri: authorization().redirect_uri,
        code_verifier: VERIFIER.into(),
        ..Default::default()
    }
}
#[test]
fn account_read_is_a_distinct_authorization_scope() {
    let mut request = authorization();
    request.scope = "account:read".into();
    assert!(request.valid(&config()));
    request.scope.push_str(" game:ticket");
    assert!(!request.valid(&config()));
}

async fn code(db: &Database, account: Uuid) -> Result<TokenRequest, Error> {
    Ok(TokenRequest {
        code: authorize(&db.pool, &config(), account, &authorization()).await?,
        ..code_request()
    })
}
fn refresh_input(token: &str) -> TokenRequest {
    TokenRequest {
        grant_type: "refresh_token".into(),
        client_id: "native-test".into(),
        refresh_token: token.into(),
        ..Default::default()
    }
}
#[test]
fn validation_denies_every_unsupported_authorization_parameter() -> TestResult {
    assert!(authorization().valid(&config()));
    for key in [
        "response_type",
        "client_id",
        "redirect_uri",
        "scope",
        "state",
        "code_challenge",
        "code_challenge_method",
    ] {
        let a = authorization();
        let mut value = serde_json::json!({"response_type":a.response_type,"client_id":a.client_id,"redirect_uri":a.redirect_uri,"scope":a.scope,"state":a.state,"code_challenge":a.code_challenge,"code_challenge_method":a.code_challenge_method});
        value[key] = serde_json::json!("invalid");
        assert!(
            !serde_json::from_value::<Authorization>(value)?.valid(&config()),
            "{key}"
        );
    }
    for uri in [
        "http://localhost/callback",
        "http://127.0.0.1:43211/callback",
        "http://127.0.0.1:43210/other",
        "http://127.0.0.1:43210/callback?x=y",
        "http://127.0.0.1:43210/callback#fragment",
        "https://user@host/callback",
    ] {
        assert!(!config().redirect("native-test", uri, str::eq));
        assert_eq!(
            config().redirect("native-test", uri, registered_redirect),
            uri == "http://127.0.0.1:43211/callback"
        );
    }
    let mut c = config();
    c.clients.push(c.clients[0].clone());
    assert!(!authorization().valid(&c));
    assert!(!authorization().valid(&Config::default()));
    assert!(!verifier("short"));
    assert!(!verifier(&"!".repeat(43)));
    assert!(!verifier(&"a".repeat(129)));
    Ok(())
}
#[tokio::test]
async fn postgres_token_route_preserves_grant_scope() -> TestResult {
    let db = Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let account = db.account().await?;
    let grant = code(&db, account).await?;
    let app = token_routes(db.pool.clone(), config());
    let send = |fields: &[(&str, &str)]| {
        let request = Request::post("/oauth/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(
                url::form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(fields)
                    .finish(),
            ))?;
        Ok::<_, axum::http::Error>(app.clone().oneshot(request))
    };
    let counts = || {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT count(DISTINCT f.id), count(t.id) FROM oauth_token_families f
             LEFT JOIN oauth_tokens t ON t.family_id=f.id WHERE f.account_id=$1",
        )
        .bind(account)
        .fetch_one(&db.pool)
    };
    let fields = [
        ("grant_type", "authorization_code"),
        ("client_id", grant.client_id.as_str()),
        ("redirect_uri", grant.redirect_uri.as_str()),
        ("code", grant.code.as_str()),
    ];
    let malformed = send(&fields)?.await?;
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&to_bytes(malformed.into_body(), 4096).await?)?
            ["error"],
        "invalid_request"
    );
    assert_eq!(counts().await?, (0, 0));

    let mut fields = fields.to_vec();
    fields.push(("code_verifier", VERIFIER));
    let (first, second) = tokio::join!(send(&fields)?, send(&fields)?);
    let (first, second) = (first?, second?);
    let (issued, repeated) = if first.status() == StatusCode::OK {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(issued.status(), StatusCode::OK);
    assert_eq!(repeated.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&to_bytes(repeated.into_body(), 4096).await?)?
            ["error"],
        "invalid_grant"
    );
    assert_eq!(issued.headers()["cache-control"], "no-store");
    assert_eq!(counts().await?, (1, 1));

    let tokens: serde_json::Value =
        serde_json::from_slice(&to_bytes(issued.into_body(), 4096).await?)?;
    assert_eq!(tokens["scope"], TICKET_SCOPE);
    let access = tokens["access_token"].as_str().ok_or("access token")?;
    let refresh = tokens["refresh_token"].as_str().ok_or("refresh token")?;
    assert_eq!(verify_access(&db.pool, &config(), access).await?, account);
    assert_eq!(
        verify_account_services(&db.pool, &config(), access)
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    let mut fields = [
        ("grant_type", "refresh_token"),
        ("client_id", grant.client_id.as_str()),
        ("refresh_token", refresh),
        ("scope", ACCOUNT_SERVICES_SCOPE),
    ];
    let refused = send(&fields)?.await?;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&to_bytes(refused.into_body(), 4096).await?)?["error"],
        "invalid_grant"
    );
    assert_eq!(counts().await?, (1, 1));
    fields[3].1 = TICKET_SCOPE;
    let rotated = send(&fields)?.await?;
    assert_eq!(rotated.status(), StatusCode::OK);
    assert_eq!(rotated.headers()["cache-control"], "no-store");
    let tokens: serde_json::Value =
        serde_json::from_slice(&to_bytes(rotated.into_body(), 4096).await?)?;
    assert_eq!(tokens["scope"], TICKET_SCOPE);
    let rotated_access = tokens["access_token"]
        .as_str()
        .ok_or("rotated access token")?;
    assert!(
        rotated_access != access,
        "rotation should issue a fresh access token"
    );
    assert_eq!(
        verify_access(&db.pool, &config(), rotated_access).await?,
        account
    );
    assert_eq!(
        verify_account_services(&db.pool, &config(), rotated_access)
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(counts().await?, (1, 2));
    db.close().await
}

#[tokio::test]
async fn postgres_success_rotation_and_family_reuse_revocation() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let input = code(&db, account).await?;
    let first = exchange(&db.pool, &config(), &input).await?;
    assert_eq!(
        verify_access(&db.pool, &config(), &first.access_token).await?,
        account
    );
    // SOURCE: Oteryn/Oteryn-Game@857f15f376907c592bb28d854fccff18a15cdf87 crates/platform-client/src/native_login.rs token decoder.
    let value = serde_json::to_value(&first)?;
    assert_eq!(value["token_type"], "bearer");
    assert!(
        value["access_token"]
            .as_str()
            .ok_or("missing access token")?
            .len()
            <= 8192
    );
    let second = exchange(&db.pool, &config(), &refresh_input(&first.refresh_token)).await?;
    assert_ne!(first.refresh_token, second.refresh_token);
    assert_eq!(
        exchange(&db.pool, &config(), &refresh_input(&first.refresh_token))
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(
        verify_access(&db.pool, &config(), &first.access_token)
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(
        verify_access(&db.pool, &config(), &second.access_token)
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(
        exchange(&db.pool, &config(), &refresh_input(&second.refresh_token))
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM oauth_security_events")
        .fetch_one(&db.pool)
        .await?;
    assert!(count >= 4);
    db.close().await
}
#[tokio::test]
async fn postgres_code_refusals_and_single_use() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let mut input = code(&db, account).await?;
    input.code_verifier = "a".repeat(43);
    assert_eq!(
        exchange(&db.pool, &config(), &input).await.err(),
        Some(Error::InvalidGrant)
    );
    input.code_verifier = VERIFIER.into();
    input.redirect_uri = "http://127.0.0.1:43211/callback".into();
    assert_eq!(
        exchange(&db.pool, &config(), &input).await.err(),
        Some(Error::InvalidRequest)
    );
    input.redirect_uri = authorization().redirect_uri;
    let mut other = config();
    other.clients.push(Client {
        client_id: "other".into(),
        redirect_uris: vec![input.redirect_uri.clone()],
    });
    input.client_id = "other".into();
    assert_eq!(
        exchange(&db.pool, &other, &input).await.err(),
        Some(Error::InvalidGrant)
    );
    input.client_id = "native-test".into();
    assert!(exchange(&db.pool, &config(), &input).await.is_ok());
    assert_eq!(
        exchange(&db.pool, &config(), &input).await.err(),
        Some(Error::InvalidGrant)
    );
    let input = code(&db, account).await?;
    sqlx::query("UPDATE oauth_authorization_codes SET expires_at=now()-interval '1 second' WHERE code_hash=$1").bind(hash(&input.code)).execute(&db.pool).await?;
    assert_eq!(
        exchange(&db.pool, &config(), &input).await.err(),
        Some(Error::InvalidGrant)
    );
    let mut input = code(&db, account).await?;
    input.code = secret()?;
    assert_eq!(
        exchange(&db.pool, &config(), &input).await.err(),
        Some(Error::InvalidGrant)
    );
    db.close().await
}
#[tokio::test]
async fn postgres_refresh_refusals_and_expiry() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let tokens = exchange(&db.pool, &config(), &code(&db, account).await?).await?;
    let mut input = refresh_input(&tokens.refresh_token);
    input.scope = "admin".into();
    assert_eq!(
        exchange(&db.pool, &config(), &input).await.err(),
        Some(Error::InvalidRequest)
    );
    input.scope.clear();
    input.client_id = "unknown".into();
    assert_eq!(
        exchange(&db.pool, &config(), &input).await.err(),
        Some(Error::InvalidClient)
    );
    let mut other = config();
    other.clients.push(Client {
        client_id: "other".into(),
        redirect_uris: vec![],
    });
    input.client_id = "other".into();
    assert_eq!(
        exchange(&db.pool, &other, &input).await.err(),
        Some(Error::InvalidGrant)
    );
    input.client_id = "native-test".into();
    input.refresh_token = "bad".into();
    assert_eq!(
        exchange(&db.pool, &config(), &input).await.err(),
        Some(Error::InvalidRequest)
    );
    input.refresh_token = secret()?;
    assert_eq!(
        exchange(&db.pool, &config(), &input).await.err(),
        Some(Error::InvalidGrant)
    );
    sqlx::query("UPDATE oauth_token_families SET expires_at=now()-interval '1 second'")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        exchange(&db.pool, &config(), &refresh_input(&tokens.refresh_token))
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(
        verify_access(&db.pool, &config(), &tokens.access_token)
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    db.close().await
}
#[tokio::test]
async fn postgres_concurrent_code_and_refresh_are_serialized() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let input = code(&db, account).await?;
    let c = config();
    let (a, b) = tokio::join!(
        exchange(&db.pool, &c, &input),
        exchange(&db.pool, &c, &input)
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let tokens = a.or(b)?;
    let input = refresh_input(&tokens.refresh_token);
    let (a, b) = tokio::join!(
        exchange(&db.pool, &c, &input),
        exchange(&db.pool, &c, &input)
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let tokens = a.or(b)?;
    assert_eq!(
        verify_access(&db.pool, &c, &tokens.access_token)
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    db.close().await
}
#[tokio::test]
async fn postgres_account_guards_credentials_and_explicit_revocation() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let old_code = code(&db, account).await?;
    let tokens = exchange(&db.pool, &config(), &code(&db, account).await?).await?;
    sqlx::query("UPDATE accounts SET password_hash='changed' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        exchange(&db.pool, &config(), &old_code).await.err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(
        verify_access(&db.pool, &config(), &tokens.access_token)
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(
        exchange(&db.pool, &config(), &refresh_input(&tokens.refresh_token))
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    let input = code(&db, account).await?;
    let tokens = exchange(&db.pool, &config(), &code(&db, account).await?).await?;
    let mut tx = db.pool.begin().await?;
    revoke_account(&mut tx, account).await?;
    tx.commit().await?;
    assert_eq!(
        exchange(&db.pool, &config(), &input).await.err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(
        verify_access(&db.pool, &config(), &tokens.access_token)
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    for change in [
        "status='suspended'",
        "status='closed'",
        "status='pending_verification'",
        "email_verified_at=NULL",
        "login_mfa_required=true",
    ] {
        sqlx::query("UPDATE accounts SET status='active',email_verified_at=now(),login_mfa_required=false WHERE id=$1").bind(account).execute(&db.pool).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE accounts SET {change} WHERE id=$1"
        )))
        .bind(account)
        .execute(&db.pool)
        .await?;
        assert_eq!(
            authorize(&db.pool, &config(), account, &authorization())
                .await
                .err(),
            Some(Error::InvalidGrant)
        );
    }
    assert_eq!(
        authorize(&db.pool, &config(), Uuid::now_v7(), &authorization())
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    db.close().await
}
#[tokio::test]
async fn postgres_http_consent_and_oauth_envelopes() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let browser = Browser {
        account: Some(account),
        csrf: "a".repeat(64),
        language: "en".into(),
        login_enabled: true,
    };
    let app = browser_routes(db.pool.clone(), config())
        .layer(Extension(browser.clone()))
        .layer(Extension(browser_proof(&db, account, None).await?));
    let a = authorization();
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in [
        ("response_type", a.response_type),
        ("client_id", a.client_id),
        ("redirect_uri", a.redirect_uri),
        ("scope", a.scope),
        ("state", a.state),
        ("code_challenge", a.code_challenge),
        ("code_challenge_method", a.code_challenge_method),
    ] {
        query.append_pair(k, &v);
    }
    let fields = query.finish();
    let r = app
        .clone()
        .oneshot(Request::get(format!("/oauth/authorize?{fields}")).body(Body::empty())?)
        .await?;
    assert_eq!(r.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(r.into_body(), 16384).await?.to_vec())?;
    assert!(html.contains("Authorize game sign-in"));
    assert!(html.contains("name=\"_csrf\""));
    for (decision, expected) in [("deny", "error=access_denied"), ("approve", "code=")] {
        let r = app
            .clone()
            .oneshot(
                Request::post("/oauth/authorize")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "{fields}&_csrf={}&decision={decision}",
                        browser.csrf
                    )))?,
            )
            .await?;
        assert_eq!(r.status(), StatusCode::FOUND);
        let location = r.headers()["location"].to_str()?;
        assert!(location.contains(expected));
        assert!(location.contains("state=random-state-for-test"));
    }
    for suffix in [
        "decision=approve",
        "_csrf=wrong&decision=approve",
        "_csrf=wrong&decision=unexpected",
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::post("/oauth/authorize")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("{fields}&{suffix}")))?,
            )
            .await?;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }
    for suffix in [
        format!("_csrf={}&decision=unexpected", browser.csrf),
        format!("_csrf={}&decision=approve&client_id=other", browser.csrf),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::post("/oauth/authorize")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("{fields}&{suffix}")))?,
            )
            .await?;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }
    let anonymous = browser_routes(db.pool.clone(), config()).layer(Extension(Browser {
        account: None,
        ..browser.clone()
    }));
    let r = anonymous
        .clone()
        .oneshot(Request::get(format!("/oauth/authorize?{fields}")).body(Body::empty())?)
        .await?;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_return(&r, "/en/login", &format!("/oauth/authorize?{fields}"))?;
    let r = anonymous
        .oneshot(
            Request::post("/oauth/authorize")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "{fields}&_csrf={}&decision=approve",
                    browser.csrf
                )))?,
        )
        .await?;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = app
        .oneshot(
            Request::get("/oauth/authorize?response_type=code&unexpected=true")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let app = token_routes(db.pool.clone(), config());
    for (body, expected) in [
        (
            "grant_type=password&client_id=native-test",
            "unsupported_grant_type",
        ),
        (
            "grant_type=authorization_code&client_id=native-test",
            "invalid_request",
        ),
        (
            "grant_type=authorization_code&client_id=unknown",
            "invalid_client",
        ),
        (
            "grant_type=refresh_token&client_id=native-test&unexpected=true",
            "invalid_request",
        ),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::post("/oauth/token")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(r.headers()["cache-control"], "no-store");
        let v: serde_json::Value = serde_json::from_slice(&to_bytes(r.into_body(), 8192).await?)?;
        assert_eq!(v["error"], expected);
    }
    db.close().await
}

#[tokio::test]
async fn disabled_oauth_denies_without_database_access() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    assert_eq!(
        exchange(&pool, &Config::default(), &TokenRequest::default())
            .await
            .err(),
        Some(Error::Disabled)
    );
    assert_eq!(
        verify_access(&pool, &Config::default(), "bad").await.err(),
        Some(Error::Disabled)
    );
    assert_eq!(
        verify_access(&pool, &config(), "bad").await.err(),
        Some(Error::InvalidGrant)
    );
    let r = token_routes(pool.clone(), Config::default())
        .oneshot(Request::post("/oauth/token").body(Body::empty())?)
        .await?;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = browser_routes(pool, Config::default())
        .layer(Extension(Browser {
            account: None,
            csrf: String::new(),
            language: "pl".into(),
            login_enabled: true,
        }))
        .oneshot(Request::get("/oauth/authorize").body(Body::empty())?)
        .await?;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn consent_policy_keeps_form_origin_and_does_not_send_query_referrers() -> TestResult {
    use axum::{Router, middleware, response::Html, routing::get};
    let app = Router::new()
        .route("/consent", get(|| async { Html("<main>Consent</main>") }))
        .route(
            "/protocol",
            get(|| async { axum::Json(serde_json::json!({"error":"invalid_request"})) }),
        )
        .layer(middleware::from_fn(oauth_http::secure_response));
    for (path, expected) in [("/consent", "strict-origin"), ("/protocol", "no-referrer")] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.headers()["referrer-policy"], expected);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(
            response.headers()["content-security-policy"]
                .to_str()?
                .contains("form-action 'self'")
        );
    }
    Ok(())
}

fn authorize_query() -> String {
    query_fields(authorization())
}

fn query_fields(a: Authorization) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in [
        ("response_type", a.response_type),
        ("client_id", a.client_id),
        ("redirect_uri", a.redirect_uri),
        ("scope", a.scope),
        ("state", a.state),
        ("code_challenge", a.code_challenge),
        ("code_challenge_method", a.code_challenge_method),
    ] {
        query.append_pair(k, &v);
    }
    query.finish()
}
async fn mfa_account(db: &Database) -> Result<Uuid, sqlx::Error> {
    let account = db.account().await?;
    sqlx::query("UPDATE accounts SET login_mfa_required=true WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    Ok(account)
}
async fn browser_proof(
    db: &Database,
    account: Uuid,
    mfa: Option<Uuid>,
) -> Result<BrowserProof, sqlx::Error> {
    let session_hash = hash(&Uuid::now_v7().to_string());
    let grant = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    let mfa_grant_hash = mfa.map(|_| hash(&grant));
    if let Some(owner) = mfa {
        sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,decode('00','hex'),true) ON CONFLICT(account_id) DO NOTHING").bind(owner).execute(&db.pool).await?;
        let password: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
            .bind(owner)
            .fetch_one(&db.pool)
            .await?;
        sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) SELECT $1,$2,generation,$3,'grant',clock_timestamp()+interval '1 hour' FROM account_mfa_totp WHERE account_id=$2").bind(hash(&grant)).bind(owner).bind(hash(&password)).execute(&db.pool).await?;
    }
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,data,authorization_generation) SELECT $1,id,$3,'OAuth regression',clock_timestamp()+interval '1 hour',clock_timestamp()+interval '2 hours',jsonb_build_object('mfa_grant',$4::text),native_security_generation FROM accounts WHERE id=$2").bind(&session_hash).bind(account).bind("a".repeat(64)).bind(if mfa.is_some() {Some(grant)} else {None}).execute(&db.pool).await?;
    Ok(BrowserProof {
        session_hash,
        mfa_grant_hash,
    })
}
async fn browser_app(
    db: &Database,
    account: Uuid,
    language: &str,
    mfa: Option<Uuid>,
) -> Result<axum::Router, sqlx::Error> {
    let app = browser_routes(db.pool.clone(), config()).layer(Extension(Browser {
        account: Some(account),
        csrf: "a".repeat(64),
        language: language.into(),
        login_enabled: true,
    }));
    let app = app.layer(Extension(browser_proof(db, account, mfa).await?));
    Ok(match mfa {
        Some(account) => app.layer(Extension(MfaSession { account })),
        None => app,
    })
}
async fn approve_post(
    app: &axum::Router,
    fields: &str,
) -> Result<axum::response::Response, Box<dyn std::error::Error>> {
    Ok(app
        .clone()
        .oneshot(
            Request::post("/oauth/authorize")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "{fields}&_csrf={}&decision=approve",
                    "a".repeat(64)
                )))?,
        )
        .await?)
}
async fn codes(db: &Database, account: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM oauth_authorization_codes WHERE account_id=$1")
        .bind(account)
        .fetch_one(&db.pool)
        .await
}

#[tokio::test]
async fn postgres_mfa_session_authorizes_exchanges_refreshes_and_verifies() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let account = mfa_account(&db).await?;
    let app = browser_app(&db, account, "en", Some(account)).await?;
    let fields = authorize_query();
    let r = app
        .clone()
        .oneshot(Request::get(format!("/oauth/authorize?{fields}")).body(Body::empty())?)
        .await?;
    assert_eq!(r.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(r.into_body(), 16384).await?.to_vec())?;
    assert!(html.contains("Authorize game sign-in"));
    let r = approve_post(&app, &fields).await?;
    assert_eq!(r.status(), StatusCode::FOUND);
    let location = url::Url::parse(r.headers()["location"].to_str()?)?;
    let code = location
        .query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .ok_or("code missing")?;
    assert_eq!(codes(&db, account).await?, 1);
    let tokens = exchange(
        &db.pool,
        &config(),
        &TokenRequest {
            grant_type: "authorization_code".into(),
            client_id: "native-test".into(),
            redirect_uri: authorization().redirect_uri,
            code,
            code_verifier: VERIFIER.into(),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        verify_access(&db.pool, &config(), &tokens.access_token).await?,
        account
    );
    let rotated = exchange(&db.pool, &config(), &refresh_input(&tokens.refresh_token)).await?;
    assert_eq!(
        verify_access(&db.pool, &config(), &rotated.access_token).await?,
        account
    );
    db.close().await
}

fn assert_return(r: &axum::response::Response, path: &str, target: &str) -> TestResult {
    let pending = r
        .extensions()
        .get::<PendingLogin>()
        .ok_or("pending login")?;
    let (actual, query) = r.headers()["location"]
        .to_str()?
        .split_once('?')
        .ok_or("OAuth return")?;
    assert_eq!(actual, path);
    assert_eq!(
        url::form_urlencoded::parse(query.as_bytes()).collect::<Vec<_>>(),
        [("native_login".into(), pending.id.to_string().into())]
    );
    let decoded = |uri: &str| {
        uri.split_once('?').map(|(route, query)| {
            (
                route.to_owned(),
                url::form_urlencoded::parse(query.as_bytes())
                    .into_owned()
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )
        })
    };
    assert_eq!(decoded(&pending.target), decoded(target));
    Ok(())
}

#[tokio::test]
async fn postgres_mfa_account_without_mfa_session_steps_up_without_a_code() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let account = mfa_account(&db).await?;
    let other = db.account().await?;
    let fields = authorize_query();
    for (language, mfa, expected) in [
        ("en", None, "/en/login"),
        ("pl", Some(other), "/pl/login"),
        ("//evil.example/x", None, "/pl/login"),
    ] {
        let app = browser_app(&db, account, language, mfa).await?;
        let response = app
            .clone()
            .oneshot(Request::get(format!("/oauth/authorize?{fields}")).body(Body::empty())?)
            .await?;
        for r in [response, approve_post(&app, &fields).await?] {
            assert_eq!(r.status(), StatusCode::SEE_OTHER, "{language}");
            assert_eq!(r.headers()["cache-control"], "no-store");
            let pending = r
                .extensions()
                .get::<PendingLogin>()
                .ok_or("pending MFA login")?;
            assert_eq!(
                r.headers()["location"],
                format!("{expected}?native_login={}", pending.id)
            );
            assert_eq!(pending.step_up, Some(account));
            assert_return(&r, expected, &format!("/oauth/authorize?{fields}"))?;
            let query = pending
                .target
                .strip_prefix("/oauth/authorize?")
                .ok_or("authorize path")?;
            assert_eq!(
                url::form_urlencoded::parse(query.as_bytes())
                    .into_owned()
                    .collect::<std::collections::BTreeMap<_, _>>(),
                url::form_urlencoded::parse(fields.as_bytes())
                    .into_owned()
                    .collect::<std::collections::BTreeMap<_, _>>(),
            );
        }
    }
    // A client-supplied MFA or return claim is never accepted.
    let app = browser_app(&db, account, "en", None).await?;
    for extra in [
        "mfa=true",
        "mfa_satisfied=1",
        "return_to=https%3A%2F%2Fevil.example%2F",
        "next=%2F%2Fevil.example",
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::get(format!("/oauth/authorize?{fields}&{extra}")).body(Body::empty())?,
            )
            .await?;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{extra}");
        let r = approve_post(&app, &format!("{fields}&{extra}")).await?;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{extra}");
    }
    assert_eq!(codes(&db, account).await?, 0);
    assert_eq!(
        authorize(&db.pool, &config(), account, &authorization())
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(codes(&db, account).await?, 0);
    let steps: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM oauth_security_events WHERE account_id=$1 AND event='mfa_step_up_required'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert!(steps >= 6);
    db.close().await
}

async fn stale_events(db: &Database, account: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM oauth_security_events WHERE account_id=$1 AND event='family_generation_stale'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
}
/// Turning MFA on rotates `game_auth_generation`: every family issued before it
/// is revoked on its next refresh or access check, and a family issued after
/// it (with the MFA proof) works.
#[tokio::test]
async fn postgres_mfa_enabled_after_issue_revokes_older_families() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let refreshed = exchange(&db.pool, &config(), &code(&db, account).await?).await?;
    let verified = exchange(&db.pool, &config(), &code(&db, account).await?).await?;
    // A change that rotates no generation keeps the families working.
    sqlx::query("UPDATE accounts SET locale='pl' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        verify_access(&db.pool, &config(), &verified.access_token).await?,
        account
    );
    let refreshed = exchange(
        &db.pool,
        &config(),
        &refresh_input(&refreshed.refresh_token),
    )
    .await?;
    sqlx::query("UPDATE accounts SET login_mfa_required=true WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        exchange(
            &db.pool,
            &config(),
            &refresh_input(&refreshed.refresh_token)
        )
        .await
        .err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(
        verify_access(&db.pool, &config(), &refreshed.access_token)
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(
        verify_access(&db.pool, &config(), &verified.access_token)
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    assert_eq!(
        exchange(&db.pool, &config(), &refresh_input(&verified.refresh_token))
            .await
            .err(),
        Some(Error::InvalidGrant)
    );
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM oauth_token_families WHERE account_id=$1 AND revoked_at IS NULL",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(live, 0);
    assert_eq!(stale_events(&db, account).await?, 2);
    let fresh = approve(&db.pool, &config(), account, true, &authorization())
        .await?
        .ok_or("step up")?;
    let input = TokenRequest {
        code: fresh,
        ..code_request()
    };
    let tokens = exchange(&db.pool, &config(), &input).await?;
    assert_eq!(
        verify_access(&db.pool, &config(), &tokens.access_token).await?,
        account
    );
    let rotated = exchange(&db.pool, &config(), &refresh_input(&tokens.refresh_token)).await?;
    assert_eq!(
        verify_access(&db.pool, &config(), &rotated.access_token).await?,
        account
    );
    db.close().await
}
/// A family without a stored generation (issued before generations existed)
/// or with another one fails closed on both paths and is revoked.
#[tokio::test]
async fn postgres_family_without_current_generation_fails_closed() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    for generation in ["NULL", "game_generation+1"] {
        let tokens = exchange(&db.pool, &config(), &code(&db, account).await?).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE oauth_token_families SET game_generation={generation} WHERE account_id=$1 AND revoked_at IS NULL"
        )))
        .bind(account)
        .execute(&db.pool)
        .await?;
        assert_eq!(
            verify_account_services(&db.pool, &config(), &tokens.access_token)
                .await
                .err(),
            Some(Error::InvalidGrant)
        );
        assert_eq!(
            verify_access(&db.pool, &config(), &tokens.access_token)
                .await
                .err(),
            Some(Error::InvalidGrant)
        );
        assert_eq!(
            exchange(&db.pool, &config(), &refresh_input(&tokens.refresh_token))
                .await
                .err(),
            Some(Error::InvalidGrant)
        );
    }
    assert_eq!(stale_events(&db, account).await?, 2);
    db.close().await
}

/// Extensions freeze the request after proof validation; revocation commits before consent.
#[tokio::test]
async fn postgres_ida_consent_rechecks_live_session_and_mfa_after_revocation() -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    for change in [
        "password",
        "password_plain",
        "enrollment",
        "suspension",
        "logout",
        "grant",
        "expiry",
        "mfa_generation",
        "grant_credentials",
    ] {
        let account = if matches!(change, "enrollment" | "password_plain") {
            db.account().await?
        } else {
            mfa_account(&db).await?
        };
        let app = browser_app(
            &db,
            account,
            "en",
            (!matches!(change, "enrollment" | "password_plain")).then_some(account),
        )
        .await?;
        let sql = match change {
            "password" | "password_plain" => {
                "UPDATE accounts SET password_hash='changed-after-proof' WHERE id=$1"
            }
            "enrollment" => "UPDATE accounts SET login_mfa_required=true WHERE id=$1",
            "suspension" => "UPDATE accounts SET status='suspended' WHERE id=$1",
            "logout" => "DELETE FROM web_sessions WHERE account_id=$1",
            "grant" => "DELETE FROM account_mfa_tokens WHERE account_id=$1",
            "expiry" => {
                "UPDATE web_sessions SET idle_expires_at=clock_timestamp()-interval '1 second' WHERE account_id=$1"
            }
            "mfa_generation" => {
                "UPDATE account_mfa_tokens SET generation=uuidv7() WHERE account_id=$1"
            }
            "grant_credentials" => {
                "UPDATE account_mfa_tokens SET credential_hash=decode(repeat('00',32),'hex') WHERE account_id=$1"
            }
            _ => unreachable!(),
        };
        sqlx::query(sql).bind(account).execute(&db.pool).await?;
        let response = approve_post(&app, &authorize_query()).await?;
        assert!(
            matches!(
                response.status(),
                StatusCode::BAD_REQUEST | StatusCode::SEE_OTHER
            ),
            "{change}: {}",
            response.status()
        );
        assert_eq!(codes(&db, account).await?, 0, "{change}");
    }
    db.close().await?;
    eprintln!(
        "postgres_ida_consent_rechecks_live_session_and_mfa_after_revocation duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

async fn consent_response(
    db: &Database,
    language: &str,
    scope: &str,
) -> Result<axum::response::Response, Box<dyn std::error::Error>> {
    let account = db.account().await?;
    let app = browser_app(db, account, language, None)
        .await?
        .layer(axum::middleware::from_fn(secure_response));
    let fields = query_fields(Authorization {
        scope: scope.into(),
        ..authorization()
    });
    let response = app
        .oneshot(Request::get(format!("/oauth/authorize?{fields}")).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(response)
}

#[tokio::test]
async fn regression_consent_origin() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let r = consent_response(&db, "en", TICKET_SCOPE).await?;
    assert!(
        r.headers()["content-security-policy"]
            .to_str()?
            .split(';')
            .any(|s| s.trim() == "form-action 'self' http://127.0.0.1:43210"),
        "missing exact callback origin"
    );
    db.close().await
}

#[tokio::test]
async fn regression_consent_scopes() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    for language in ["en", "pl"] {
        for scope in [ACCOUNT_SERVICES_SCOPE, TICKET_SCOPE, ACCOUNT_READ_SCOPE] {
            let r = consent_response(&db, language, scope).await?;
            let html = String::from_utf8(to_bytes(r.into_body(), 16384).await?.to_vec())?;
            let (_, description) = html.split_once("<p>").ok_or("missing consent paragraph")?;
            assert!(
                description
                    .split("</p>")
                    .next()
                    .unwrap_or_default()
                    .contains(scope),
                "missing {scope} in {language} consent"
            );
        }
    }
    db.close().await
}

#[test]
fn authorization_accepts_loopback_port_changes() {
    for host in ["127.0.0.1", "[::1]"] {
        let mut c = config();
        c.clients[0].redirect_uris = vec![format!("http://{host}:43210/callback")];
        let mut a = authorization();
        a.redirect_uri = format!("http://{host}:51234/callback");
        assert!(a.valid(&c), "loopback port change rejected");
        a.redirect_uri = format!("http://{host}:51234/other/../callback");
        assert!(!a.valid(&c));
    }
}

#[test]
fn enrollment_refuses_unsupported_client_uuid() {
    let mut c = config();
    for id in [
        Uuid::nil(),
        Uuid::from_u128(0x90008000000000000000),
        Uuid::from_u128(0x40000000000000000000),
    ] {
        c.clients[0].client_id = id.to_string();
        assert!(
            !native_client(&c, id),
            "unsupported enrollment client accepted: {id}"
        );
    }
}

#[tokio::test]
async fn postgres_code_exchange_on_selected_loopback_port() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let mut a = authorization();
    a.redirect_uri = "http://127.0.0.1:51234/callback".into();
    let code = authorize(&db.pool, &config(), account, &a).await?;
    let mut input = TokenRequest {
        code,
        ..code_request()
    };
    input.redirect_uri = "http://127.0.0.1:51235/callback".into();
    assert_eq!(
        exchange(&db.pool, &config(), &input).await.err(),
        Some(Error::InvalidRequest)
    );
    input.redirect_uri = a.redirect_uri;
    exchange(&db.pool, &config(), &input).await?;
    db.close().await
}

#[tokio::test]
async fn r2_native_authorize_when_browser_login_is_unavailable() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Err("PostgreSQL required".into());
    };
    let path = format!("/oauth/authorize?{}", authorize_query());
    for (login_enabled, expected) in [
        (false, StatusCode::SERVICE_UNAVAILABLE),
        (true, StatusCode::SEE_OTHER),
    ] {
        let app = browser_routes(db.pool.clone(), config()).layer(Extension(Browser {
            account: None,
            csrf: String::new(),
            language: "en".into(),
            login_enabled,
        }));
        let result = app
            .clone()
            .oneshot(Request::get(&path).body(Body::empty())?)
            .await?;
        assert_eq!(result.status(), expected);
        assert_eq!(result.headers().contains_key("location"), login_enabled);
        assert_eq!(
            result.extensions().get::<PendingLogin>().is_some(),
            login_enabled
        );
        assert_eq!(result.headers()["cache-control"], "no-store");
        let invalid = app
            .oneshot(Request::get("/oauth/authorize?state=bad").body(Body::empty())?)
            .await?;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        assert!(!invalid.headers().contains_key("location"));
    }
    db.close().await
}

fn ticket_scope_enabled(pairs: &[(&str, &str)]) -> bool {
    game_ticket_enabled(|key| {
        pairs
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| (*value).into())
    })
}

const DEVICE_SETTINGS: [(&str, &str); 3] = [
    ("OTERYN_ENV", "testing"),
    ("APP_ENV", "testing"),
    ("OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED", "true"),
];

const NATIVE_TLS_SETTINGS: [(&str, &str); 3] = [
    ("OTERYN_NATIVE_TLS_BIND", "127.0.0.1:3443"),
    ("OTERYN_NATIVE_TLS_CERT_FILE", "cert.pem"),
    ("OTERYN_NATIVE_TLS_KEY_FILE", "key.pem"),
];

#[test]
fn remembered_device_ticket_scope_requires_native_tls() {
    assert!(!ticket_scope_enabled(&DEVICE_SETTINGS));

    let mut settings = DEVICE_SETTINGS.to_vec();
    settings.extend(NATIVE_TLS_SETTINGS);
    assert!(ticket_scope_enabled(&settings));

    for (index, (key, _)) in NATIVE_TLS_SETTINGS.into_iter().enumerate() {
        let mut incomplete = settings.clone();
        incomplete.remove(DEVICE_SETTINGS.len() + index);
        assert!(!ticket_scope_enabled(&incomplete), "missing {key}");
        incomplete.push((key, " "));
        assert!(!ticket_scope_enabled(&incomplete), "blank {key}");
    }
    settings[DEVICE_SETTINGS.len()].1 = "invalid-bind";
    assert!(!ticket_scope_enabled(&settings));

    settings.push(("PORTAL_GAME_TICKETS_ENABLED", "true"));
    assert!(ticket_scope_enabled(&settings));
}

#[test]
fn game_ticket_scope_follows_native_deployment_settings() -> TestResult {
    let enabled = ticket_scope_enabled;
    let with_tls = |settings: &[(&str, &str)]| {
        let mut settings = settings.to_vec();
        settings.extend(NATIVE_TLS_SETTINGS);
        enabled(&settings)
    };
    assert!(!enabled(&[
        ("OTERYN_ENV", "testing"),
        ("APP_ENV", "testing")
    ]));
    assert!(enabled(&[
        ("OTERYN_ENV", "testing"),
        ("PORTAL_GAME_TICKETS_ENABLED", "true"),
    ]));
    assert!(!enabled(&[
        ("OTERYN_ENV", "preprod"),
        ("APP_ENV", "preproduction"),
        ("OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED", "true"),
    ]));
    assert!(with_tls(&[
        ("OTERYN_ENV", "preprod"),
        ("APP_ENV", "preproduction"),
        ("OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED", "true"),
    ]));
    assert!(!with_tls(&[
        ("OTERYN_ENV", "testing"),
        ("APP_ENV", "testing"),
        ("OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED", "true"),
        ("OTERYN_NATIVE_REMEMBERED_DEVICES_IDLE_SECONDS", "0"),
    ]));
    assert!(!with_tls(&[
        ("OTERYN_ENV", "production"),
        ("APP_ENV", "testing"),
        ("PORTAL_GAME_TICKETS_ENABLED", "true"),
        ("OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED", "true"),
    ]));
    assert!(
        !serde_json::from_str::<Config>(r#"{"enabled":true,"clients":[]}"#)?.game_ticket_enabled
    );
    assert!(
        serde_json::from_str::<Config>(
            r#"{"enabled":true,"clients":[],"game_ticket_enabled":true}"#
        )
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_disabled_game_ticket_scope_refuses_consent_and_minting() -> TestResult {
    let db = Database::open().await?.ok_or("test PostgreSQL required")?;
    let account = db.account().await?;
    let csrf = "a".repeat(64);
    let disabled = Config {
        game_ticket_enabled: false,
        ..config()
    };
    let app = browser_routes_with(db.pool.clone(), disabled.clone(), Default::default())
        .layer(Extension(Browser {
            account: Some(account),
            csrf: csrf.clone(),
            language: "en".into(),
            login_enabled: true,
        }))
        .layer(Extension(browser_proof(&db, account, None).await?));
    let read_fields = query_fields(Authorization {
        scope: ACCOUNT_READ_SCOPE.into(),
        ..authorization()
    });
    for (fields, show_status, approve_status) in [
        (
            authorize_query(),
            StatusCode::BAD_REQUEST,
            StatusCode::BAD_REQUEST,
        ),
        (read_fields, StatusCode::OK, StatusCode::FOUND),
    ] {
        let shown = app
            .clone()
            .oneshot(Request::get(format!("/oauth/authorize?{fields}")).body(Body::empty())?)
            .await?;
        assert_eq!(shown.status(), show_status);
        let approved = app
            .clone()
            .oneshot(
                Request::post("/oauth/authorize")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "{fields}&_csrf={csrf}&decision=approve"
                    )))?,
            )
            .await?;
        assert_eq!(approved.status(), approve_status);
        if approve_status == StatusCode::FOUND {
            let url = url::Url::parse(approved.headers()["location"].to_str()?)?;
            let (_, value) = url
                .query_pairs()
                .find(|(key, _)| key == "code")
                .ok_or("missing code")?;
            let input = TokenRequest {
                code: value.into_owned(),
                ..code_request()
            };
            let tokens = exchange(&db.pool, &disabled, &input).await?;
            assert_eq!(tokens.scope, ACCOUNT_READ_SCOPE);
            let rotated =
                exchange(&db.pool, &disabled, &refresh_input(&tokens.refresh_token)).await?;
            assert_eq!(rotated.scope, ACCOUNT_READ_SCOPE);
        }
    }
    assert_eq!(codes(&db, account).await?, 1);
    let existing_ticket_tokens = exchange(&db.pool, &config(), &code(&db, account).await?).await?;
    let pending_ticket_code = code(&db, account).await?;
    for input in [
        pending_ticket_code,
        refresh_input(&existing_ticket_tokens.refresh_token),
    ] {
        assert!(matches!(
            exchange(&db.pool, &disabled, &input).await,
            Err(Error::InvalidGrant)
        ));
        assert_eq!(
            exchange(&db.pool, &config(), &input).await?.scope,
            TICKET_SCOPE
        );
    }
    db.close().await
}

fn grant_request(input: &TokenRequest) -> Result<Request<Body>, axum::http::Error> {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("client_id", &input.client_id)
        .append_pair("grant_type", &input.grant_type);
    if input.grant_type == "authorization_code" {
        form.append_pair("code", &input.code)
            .append_pair("redirect_uri", &input.redirect_uri)
            .append_pair("code_verifier", &input.code_verifier);
    } else {
        form.append_pair("refresh_token", &input.refresh_token);
    }
    Request::post("/oauth/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.finish()))
}

async fn submit_grant(
    app: axum::Router,
    request: Request<Body>,
) -> Result<(StatusCode, serde_json::Value), String> {
    let Ok(response) = app.oneshot(request).await;
    let status = response.status();
    let body = to_bytes(response.into_body(), 4096)
        .await
        .map_err(|error| error.to_string())?;
    Ok((
        status,
        serde_json::from_slice(&body).map_err(|error| error.to_string())?,
    ))
}

#[tokio::test]
async fn postgres_token_route_refuses_credentials_pruned_while_waiting_for_account() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let account = db.account().await?;
    let app = token_routes(db.pool.clone(), config());

    let (status, body) =
        submit_grant(app.clone(), grant_request(&code(&db, account).await?)?).await?;
    assert_eq!(status, StatusCode::OK);
    let refresh = refresh_input(body["refresh_token"].as_str().ok_or("refresh token")?);
    let (status, body) = submit_grant(app.clone(), grant_request(&refresh)?).await?;
    assert_eq!(status, StatusCode::OK);
    let refresh = refresh_input(
        body["refresh_token"]
            .as_str()
            .ok_or("rotated refresh token")?,
    );

    for input in [code(&db, account).await?, refresh] {
        let mut lock = db.pool.begin().await?;
        let pid: i32 =
            sqlx::query_scalar("SELECT pg_backend_pid() FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(account)
                .fetch_one(&mut *lock)
                .await?;
        let app = app.clone();
        let request = tokio::spawn(submit_grant(app, grant_request(&input)?));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))")
                    .bind(pid).fetch_one(&db.pool).await?;
                if waiting {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        let mut prune = db.pool.begin().await?;
        if input.grant_type == "authorization_code" {
            sqlx::query("UPDATE oauth_authorization_codes SET expires_at=clock_timestamp()-interval '1 second' WHERE code_hash=$1")
                .bind(hash(&input.code)).execute(&mut *prune).await?;
            sqlx::query("DELETE FROM oauth_authorization_codes WHERE code_hash=$1 AND expires_at<clock_timestamp()")
                .bind(hash(&input.code)).execute(&mut *prune).await?;
        } else {
            sqlx::query("UPDATE oauth_token_families SET expires_at=clock_timestamp()-interval '1 second' WHERE account_id=$1")
                .bind(account).execute(&mut *prune).await?;
            sqlx::query("DELETE FROM oauth_tokens WHERE family_id IN (SELECT id FROM oauth_token_families WHERE account_id=$1 AND expires_at<clock_timestamp())")
                .bind(account).execute(&mut *prune).await?;
            sqlx::query("DELETE FROM oauth_token_families WHERE account_id=$1 AND expires_at<clock_timestamp()")
                .bind(account).execute(&mut *prune).await?;
        }
        prune.commit().await?;
        lock.commit().await?;
        let (status, body) = request.await??;
        assert_eq!(
            (status, &body["error"]),
            (StatusCode::BAD_REQUEST, &serde_json::json!("invalid_grant"))
        );
    }
    db.close().await
}

pub(super) async fn expire_browser_while_blocked(
    pool: &PgPool,
    blocker: &mut Transaction<'_, Postgres>,
    session_hash: &[u8],
    expire: bool,
) -> TestResult {
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **blocker)
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let (waiting, expired): (bool, bool) = sqlx::query_as(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid))),
                        EXISTS(SELECT 1 FROM web_sessions WHERE id_hash=$2
                               AND absolute_expires_at<=clock_timestamp())",
            )
            .bind(pid)
            .bind(session_hash)
            .fetch_one(pool)
            .await?;
            if waiting && expired == expire {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn postgres_browser_consent_rechecks_session_after_last_write_wait() -> TestResult {
    let db = Database::open().await?.ok_or("test PostgreSQL required")?;
    let account = db.account().await?;
    sqlx::raw_sql(
        "CREATE FUNCTION block_consent() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock(1888); RETURN NEW; END $$;
         CREATE TRIGGER block_consent BEFORE INSERT ON oauth_security_events
         FOR EACH ROW WHEN (NEW.event IN ('consent_presented','consent_denied','authorization_approved'))
         EXECUTE FUNCTION block_consent()",
    )
    .execute(&db.pool)
    .await?;
    for (decision, event, status) in [
        ("show", "consent_presented", StatusCode::OK),
        ("deny", "consent_denied", StatusCode::FOUND),
        ("approve", "authorization_approved", StatusCode::FOUND),
    ] {
        for expire in [true, false] {
            let proof = browser_proof(&db, account, None).await?;
            let app = browser_routes(db.pool.clone(), config())
                .layer(Extension(Browser {
                    account: Some(account),
                    csrf: "a".repeat(64),
                    language: "en".into(),
                    login_enabled: true,
                }))
                .layer(Extension(proof.clone()));
            let mut blocker = db.pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(1888)")
                .execute(&mut *blocker)
                .await?;
            if expire {
                sqlx::query("UPDATE web_sessions SET absolute_expires_at=clock_timestamp()+interval '1 second' WHERE id_hash=$1")
                    .bind(&proof.session_hash).execute(&db.pool).await?;
            }
            let fields = authorize_query();
            let request = if decision == "show" {
                Request::get(format!("/oauth/authorize?{fields}")).body(Body::empty())?
            } else {
                Request::post("/oauth/authorize")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "{fields}&_csrf={}&decision={decision}",
                        "a".repeat(64)
                    )))?
            };
            let (response, wait) = tokio::join!(app.oneshot(request), async {
                let result = expire_browser_while_blocked(
                    &db.pool,
                    &mut blocker,
                    &proof.session_hash,
                    expire,
                )
                .await;
                blocker.rollback().await?;
                result
            });
            wait?;
            let events: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM oauth_security_events WHERE account_id=$1 AND event=$2",
            )
            .bind(account)
            .bind(event)
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(events, i64::from(!expire), "{decision}");
            assert_eq!(
                codes(&db, account).await?,
                i64::from(decision == "approve" && !expire)
            );
            assert_eq!(
                response?.status(),
                if expire {
                    StatusCode::BAD_REQUEST
                } else {
                    status
                },
            );
        }
    }
    db.close().await
}

/// Runs `request` and returns its answer with the text of every statement it ran.
async fn statements<T>(
    request: impl Future<Output = T>,
) -> Result<(T, Vec<String>), Box<dyn std::error::Error>> {
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::layer::SubscriberExt;
    let log = crate::admission::audit05_tests::StatementLog::default();
    // A second live dispatcher keeps the statement events enabled for this one.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let answer = request
        .with_subscriber(tracing_subscriber::registry().with(log.clone()))
        .await;
    let statements = log.0.lock().map_err(|_| "statement log")?.clone();
    Ok((answer, statements))
}
fn assert_statements(step: &str, ran: &[String], expected: &[&str]) {
    assert!(
        ran.len() == expected.len()
            && ran
                .iter()
                .zip(expected)
                .all(|(sql, part)| sql.contains(part)),
        "{step}: expected {expected:#?}, ran:\n{}",
        ran.join("\n")
    );
}
/// The account row is read once per transaction; the session is still checked last.
#[tokio::test]
async fn postgres_sign_in_reads_the_locked_account_once() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let account = db.account().await?;
    let app = browser_app(&db, account, "en", None).await?;
    let fields = authorize_query();
    let show = Request::get(format!("/oauth/authorize?{fields}")).body(Body::empty())?;
    let (response, ran) = statements(app.clone().oneshot(show)).await?;
    assert_eq!(response?.status(), StatusCode::OK);
    assert_statements(
        "show",
        &ran,
        &[
            "FROM accounts WHERE id=$1 FOR UPDATE",
            "INSERT INTO oauth_security_events",
            "FROM web_sessions WHERE id_hash=$1 FOR SHARE",
            "COMMIT",
        ],
    );
    let (response, ran) = statements(approve_post(&app, &fields)).await?;
    let response = response?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_statements(
        "approve",
        &ran,
        &[
            "FROM accounts WHERE id=$1 FOR UPDATE",
            "FROM web_sessions s JOIN accounts a",
            "INSERT INTO oauth_authorization_codes",
            "INSERT INTO oauth_security_events",
            "FROM web_sessions WHERE id_hash=$1 FOR SHARE",
            "COMMIT",
        ],
    );
    let location = url::Url::parse(response.headers()["location"].to_str()?)?;
    let input = TokenRequest {
        code: location
            .query_pairs()
            .find(|(key, _)| key == "code")
            .map(|(_, value)| value.into_owned())
            .ok_or("code missing")?,
        ..code_request()
    };
    let (tokens, ran) = statements(exchange(&db.pool, &config(), &input)).await?;
    assert_statements(
        "exchange",
        &ran,
        &[
            "SELECT account_id FROM oauth_authorization_codes",
            "FROM accounts WHERE id=$1 FOR UPDATE",
            "FROM oauth_authorization_codes WHERE code_hash=$1 FOR UPDATE",
            "FROM native_login_challenges WHERE code_hash=$1",
            "UPDATE oauth_authorization_codes",
            "INSERT INTO oauth_token_families",
            "INSERT INTO oauth_tokens",
            "INSERT INTO oauth_security_events",
            "COMMIT",
        ],
    );
    assert_eq!(
        verify_access(&db.pool, &config(), &tokens?.access_token).await?,
        account
    );
    db.close().await
}

/// A change that commits while the request waits for the account decides it.
#[tokio::test]
async fn postgres_sign_in_uses_the_account_as_it_is_after_the_lock_wait() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    for (change, allowed) in [
        ("locale='pl'", true),
        ("game_auth_generation=game_auth_generation+1", true),
        (
            "native_security_generation=native_security_generation+1",
            false,
        ),
        ("password_hash='changed-while-waiting'", false),
        ("status='suspended'", false),
        ("login_mfa_required=true", false),
    ] {
        for step in ["show", "approve", "exchange"] {
            let account = db.account().await?;
            let proof = browser_proof(&db, account, None).await?;
            let fields = authorize_query();
            let (app, request) = if step == "exchange" {
                (
                    token_routes(db.pool.clone(), config()),
                    grant_request(&code(&db, account).await?)?,
                )
            } else {
                let app = browser_routes(db.pool.clone(), config())
                    .layer(Extension(Browser {
                        account: Some(account),
                        csrf: "a".repeat(64),
                        language: "en".into(),
                        login_enabled: true,
                    }))
                    .layer(Extension(proof.clone()));
                let request = if step == "show" {
                    Request::get(format!("/oauth/authorize?{fields}")).body(Body::empty())?
                } else {
                    Request::post("/oauth/authorize")
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(format!(
                            "{fields}&_csrf={}&decision=approve",
                            "a".repeat(64)
                        )))?
                };
                (app, request)
            };
            let mut blocker = db.pool.begin().await?;
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(account)
                .execute(&mut *blocker)
                .await?;
            let (response, changed) = tokio::join!(app.oneshot(request), async {
                expire_browser_while_blocked(&db.pool, &mut blocker, &proof.session_hash, false)
                    .await?;
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE accounts SET {change} WHERE id=$1"
                )))
                .bind(account)
                .execute(&mut *blocker)
                .await?;
                blocker.commit().await?;
                TestResult::Ok(())
            });
            changed?;
            let status = match (allowed, step) {
                (false, _) => StatusCode::BAD_REQUEST,
                (true, "approve") => StatusCode::FOUND,
                (true, _) => StatusCode::OK,
            };
            assert_eq!(response?.status(), status, "{step}: {change}");
            // What was issued carries the generations of the changed row.
            let (approved, families): (i64, i64) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM oauth_authorization_codes c
                         WHERE c.account_id=a.id AND c.native_generation=a.native_security_generation),
                        (SELECT count(*) FROM oauth_token_families f
                         WHERE f.account_id=a.id AND f.game_generation=a.game_auth_generation
                           AND f.native_generation=a.native_security_generation)
                 FROM accounts a WHERE a.id=$1",
            )
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
            let all_families: i64 =
                sqlx::query_scalar("SELECT count(*) FROM oauth_token_families WHERE account_id=$1")
                    .bind(account)
                    .fetch_one(&db.pool)
                    .await?;
            assert_eq!(
                (families, all_families),
                if allowed && step == "exchange" {
                    (1, 1)
                } else {
                    (0, 0)
                },
                "{step}: {change}"
            );
            if step != "exchange" {
                let issued = i64::from(allowed && step == "approve");
                assert_eq!(
                    (approved, codes(&db, account).await?),
                    (issued, issued),
                    "{step}: {change}"
                );
            }
        }
    }
    db.close().await
}
