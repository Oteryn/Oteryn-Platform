use super::*;
use ed25519_dalek::Signer;
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Ca(rcgen::Certificate, KeyPair);
impl Ca {
    fn new() -> Result<Self> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(Vec::<String>::new())?;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        Ok(Self(params.self_signed(&key)?, key))
    }
    fn issue(
        &self,
        usage: ExtendedKeyUsagePurpose,
        names: Vec<String>,
    ) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(names)?;
        params.extended_key_usages = vec![usage];
        let cert = params.signed_by(&key, &self.0, &self.1)?;
        Ok((
            cert.der().clone(),
            PrivateKeyDer::try_from(key.serialize_der())?,
        ))
    }
}

async fn call(
    addr: std::net::SocketAddr,
    roots: rustls::RootCertStore,
    client: Option<&(CertificateDer<'static>, PrivateKeyDer<'static>)>,
    path: &str,
) -> Result<Option<String>> {
    let builder = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_root_certificates(roots);
    let mut tls = match client {
        Some((cert, key)) => builder.with_client_auth_cert(vec![cert.clone()], key.clone_key())?,
        None => builder.with_no_client_auth(),
    };
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
    let tcp = tokio::net::TcpStream::connect(addr).await?;
    let Ok(mut stream) = connector.connect("localhost".try_into()?, tcp).await else {
        return Ok(None);
    };
    let mut signature = String::new();
    for byte in ed25519_dalek::SigningKey::from_bytes(&[7; 32])
        .sign(b"{}")
        .to_bytes()
    {
        write!(signature, "{byte:02x}")?;
    }
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Oteryn-Key-Id: tls-test\r\nX-Oteryn-Signature: {signature}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    );
    if stream.write_all(request.as_bytes()).await.is_err() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    // TLS close without close_notify is valid refusal; preserve any HTTP bytes.
    let _ = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut bytes)).await?;
    Ok(if bytes.is_empty() {
        None
    } else {
        Some(String::from_utf8(bytes)?)
    })
}

#[tokio::test]
async fn shared_closure_listener_refuses_untrusted_unpinned_and_cross_purpose_clients() -> Result {
    let started = std::time::Instant::now();
    let db = crate::reset_http::tests::db::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let ca = Ca::new()?;
    let foreign = Ca::new()?.issue(ExtendedKeyUsagePurpose::ClientAuth, Vec::new())?;
    let unpinned = ca.issue(ExtendedKeyUsagePurpose::ClientAuth, Vec::new())?;
    let command = ca.issue(ExtendedKeyUsagePurpose::ClientAuth, Vec::new())?;
    let portfolio = ca.issue(ExtendedKeyUsagePurpose::ClientAuth, Vec::new())?;
    let other_san = ca.issue(
        ExtendedKeyUsagePurpose::ClientAuth,
        vec!["closure-character-authority".into()],
    )?;
    let (server, key) = ca.issue(
        ExtendedKeyUsagePurpose::ServerAuth,
        vec!["localhost".into()],
    )?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.0.der().clone())?;
    let tls = crate::internal_tls::server_config(roots.clone(), vec![server], key)?;
    let ([character, portfolio_id], identities) = purpose_identities()?;
    let public_key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]).verifying_key();
    let config = runtime::Config::load(|_| None)?;
    let config = runtime::Config {
        enabled: true,
        public_key: Some(public_key),
        recovery_generation: Some(1),
        key_id: "tls-test".into(),
        ..config
    };
    let game = config
        .boundary(Arc::new(termination::UnavailableBoundary), true)?
        .ok_or("boundary")?;
    let app = routes(
        db.pool.clone(),
        game,
        &config.key_id,
        identities,
        oteryn_characters::lcfa::Settings {
            enabled: true,
            environment: oteryn_core::Environment::Testing,
            source_authority: config.authority,
            ..Default::default()
        },
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = socket.local_addr()?;
    let ingress = Ingress::new(
        app,
        [
            Sha256::digest(command.0.as_ref()).into(),
            Sha256::digest(portfolio.0.as_ref()).into(),
        ],
        [character, portfolio_id],
    );
    let listener = tokio::spawn(crate::internal_tls::serve(
        socket,
        tls,
        Router::new(),
        None,
        crate::game_ingress::GameIngress::closure_only(ingress),
    ));
    let wrong_purpose = call(
        address,
        roots.clone(),
        Some(&other_san),
        "/internal/v1/game-auth/account-closure",
    )
    .await?
    .ok_or("expected pin refusal even when the SAN matches a synthetic identity")?;
    assert!(wrong_purpose.starts_with("HTTP/1.1 401"), "{wrong_purpose}");
    let closure_paths = [
        "/internal/v1/game-auth/account-closure/lifecycle/read",
        "/internal/v1/game-auth/character-commands/pending",
        "/internal/v1/game-auth/character-commands/read",
        "/internal/v1/game-auth/character-commands/receipt",
        "/internal/v1/game-auth/account-closure",
        "/internal/v1/game-auth/account-closure/watermark",
    ];
    let portfolio_paths = [
        "/internal/v1/game-auth/native-account-characters",
        "/internal/v1/game-auth/native-account-characters/watermark",
    ];
    for path in closure_paths.iter().chain(&portfolio_paths) {
        for client in [None, Some(&foreign), Some(&unpinned)] {
            assert!(
                call(address, roots.clone(), client, path).await?.is_none(),
                "unauthorized transport reached {path}"
            );
        }
    }
    for (allowed, denied, paths) in [
        (&command, &portfolio, closure_paths.as_slice()),
        (&portfolio, &command, portfolio_paths.as_slice()),
    ] {
        for path in paths {
            let response = call(address, roots.clone(), Some(denied), path)
                .await?
                .ok_or("expected purpose refusal")?;
            assert!(response.starts_with("HTTP/1.1 401"), "{path}: {response}");
            // Positive controls reach payload validation for every route.
            let response = call(address, roots.clone(), Some(allowed), path)
                .await?
                .ok_or("valid pin refused")?;
            assert!(response.starts_with("HTTP/1.1 400"), "{path}: {response}");
        }
    }
    for table in [
        "plat3_closure_work",
        "plat3_closure_commands",
        "plat3_closure_receipts",
        "plat3_closure_snapshots",
        "account_character_snapshots",
        "account_characters",
    ] {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(count, 0, "refused client wrote {table}");
    }
    listener.abort();
    db.close().await?;
    eprintln!(
        "PG shared_closure_listener_refuses_untrusted_unpinned_and_cross_purpose_clients duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn roster_publisher_gates_localized_closure_intake_and_keeps_cancellation() -> Result {
    use axum::{Extension, body::Body, extract::ConnectInfo, http::Request};
    use oteryn_web::Language;
    use tower::ServiceExt;
    use uuid::Uuid;

    const TEST: &str = "account_closure::tls_tests::roster_publisher_gates_localized_closure_intake_and_keeps_cancellation";
    const CHILD: &str = "PORTAL_TEST_CLOSURE_ROSTER_PROFILE";
    let Ok(profile) = std::env::var(CHILD) else {
        for (profile, enabled, authority) in [
            ("disabled", "false", Some("roster-feed")),
            ("missing", "true", None),
            ("invalid", "true", Some("invalid authority")),
            ("available", "true", Some("roster-feed")),
        ] {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command
                .args(["--exact", TEST])
                .env(CHILD, profile)
                .env("OTERYN_ENV", "testing")
                .env("OTERYN_PUBLIC_ORIGIN", "https://localhost")
                .env("OTERYN_ACCOUNT_PRIVACY_ENABLED", "true")
                .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
                .env("OTERYN_LCFA_ENABLED", enabled)
                .env("PORTAL_ACCOUNT_TERMINATION_ENABLED", "true")
                .env("PORTAL_ACCOUNT_CLOSURE_ENABLED", "true")
                .env("PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION", "1")
                .env_remove("PORTAL_ACCOUNT_CLOSURE_PUBLIC_KEY_HEX");
            match authority {
                Some(authority) => {
                    command.env("OTERYN_LCFA_SOURCE_AUTHORITY", authority);
                }
                None => {
                    command.env_remove("OTERYN_LCFA_SOURCE_AUTHORITY");
                }
            }
            let output = command.output()?;
            assert!(
                output.status.success(),
                "{profile}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{profile} did not run"
            );
        }
        return Ok(());
    };
    let available = profile == "available";
    let db = crate::reset_http::tests::db::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let runtime = configured(db.pool.clone())?;
    assert!(runtime.game_enabled());
    assert_eq!(runtime.terminations.accepts_requests(), available);
    let app =
        crate::account_lifecycle_http::configured_router(db.pool.clone(), runtime.terminations)
            .merge(crate::privacy_web::configured_router(db.pool.clone()))
            .merge(crate::credentials_http::configured_router(
                db.pool.clone(),
                available,
            ));
    let peer = ConnectInfo("127.0.0.1:12345".parse::<std::net::SocketAddr>()?);
    for language in [Language::En, Language::Pl] {
        let lang = language.code();
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active',$3,now()) RETURNING id",
        )
        .bind(format!("{lang}@example.test"))
        .bind(oteryn_identity::password::hash("closure test password")?)
        .bind(lang)
        .fetch_one(&db.pool)
        .await?;
        let token = format!("{:064x}", account.as_u128());
        let csrf = "b".repeat(64);
        let seed_session = || async {
            sqlx::query(
                "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                         idle_expires_at,absolute_expires_at,sudo_until)
                 VALUES($1,$2,$3,'',now()+interval '5 min',now()+interval '10 min',now()+interval '5 min')",
            ).bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind(&csrf)
                .execute(&db.pool).await
        };
        seed_session().await?;
        let path = format!("/{lang}/account/privacy/delete");
        let form =
            format!("_csrf={csrf}&current_password=closure+test+password&confirmation=TERMINATE");
        let call = |method: &str, path: &str, body: &str| {
            let app = app.clone().layer(Extension(language));
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("host", "localhost")
                .header("origin", "https://localhost")
                .header("content-type", "application/x-www-form-urlencoded")
                .header(
                    "cookie",
                    format!("{}={token}", oteryn_web::session::COOKIE_NAME),
                )
                .extension(peer)
                .body(Body::from(body.to_owned()));
            async move { Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request?).await?) }
        };
        let has_closure_link = |pending| {
            oteryn_identity::navigation::overview_actions(lang, false, pending)
                .iter()
                .any(|link| link.url == path)
        };
        assert_eq!(has_closure_link(false), available);
        let privacy_path = format!("/{lang}/account/privacy");
        let sudo_path = format!("/{lang}/account/sudo?return_to=closure");
        let privacy = call("GET", &privacy_path, "").await?;
        assert_eq!(privacy.status(), 200);
        let body = axum::body::to_bytes(privacy.into_body(), 100_000).await?;
        assert_eq!(
            std::str::from_utf8(&body)?.contains(&format!("href=\"{path}\"")),
            available
        );
        assert_eq!(
            call("GET", &sudo_path, "").await?.status(),
            if available { 200 } else { 404 }
        );
        if available {
            let response = call("GET", &path, "").await?;
            assert_eq!(response.status(), 200);
            let body = axum::body::to_bytes(response.into_body(), 100_000).await?;
            assert!(std::str::from_utf8(&body)?.contains(&format!("action=\"{path}\"")));
            assert_eq!(
                call("POST", &path, "confirmation=TERMINATE")
                    .await?
                    .status(),
                403
            );
            assert_eq!(
                call("POST", &path, &form.replace("TERMINATE", "wrong"))
                    .await?
                    .status(),
                422
            );
            assert_eq!(call("POST", &path, &form).await?.status(), 303);
            seed_session().await?;
        } else {
            assert_eq!(call("GET", &path, "").await?.status(), 404);
            assert_eq!(call("POST", &path, &form).await?.status(), 405);
            let sudo_form = format!("_csrf={csrf}&current_password=closure+test+password");
            assert_eq!(call("POST", &sudo_path, &sudo_form).await?.status(), 404);
            assert_eq!(
                call("GET", &format!("/{lang}/account/sudo"), "")
                    .await?
                    .status(),
                200
            );
            let termination: Uuid = sqlx::query_scalar(
                "INSERT INTO account_terminations(account_id,scheduled_for)
                         VALUES($1,now()+interval '14 days') RETURNING id",
            )
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
            sqlx::query("INSERT INTO plat3_closure_lifecycle(account_id,generation) VALUES($1,1)")
                .bind(account)
                .execute(&db.pool)
                .await?;
            sqlx::query("INSERT INTO plat3_closure_work(termination_id,account_id,generation,close_operation_id)
                         VALUES($1,$2,1,CASE WHEN $3 THEN uuidv7() END)")
                .bind(termination).bind(account).bind(profile == "disabled").execute(&db.pool).await?;
        }
        assert!(has_closure_link(true));
        assert_eq!(call("GET", &sudo_path, "").await?.status(), 200);
        let cancel = format!("{path}/cancel");
        let response = call("GET", &path, "").await?;
        assert_eq!(response.status(), 200);
        let body = axum::body::to_bytes(response.into_body(), 100_000).await?;
        assert!(std::str::from_utf8(&body)?.contains(&format!("action=\"{cancel}\"")));
        assert_eq!(call("POST", &cancel, &form).await?.status(), 303);
        assert!(sqlx::query_scalar::<_, bool>(
            "SELECT cancelled_at IS NOT NULL AND finalized_at IS NULL FROM account_terminations WHERE account_id=$1",
        ).bind(account).fetch_one(&db.pool).await?);
        if profile == "disabled" {
            assert!(sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM plat3_closure_commands c
                    JOIN plat3_closure_work w USING(termination_id)
                    WHERE w.account_id=$1 AND c.command='ResolveAccountClosure' AND w.resolution='CANCEL')",
            ).bind(account).fetch_one(&db.pool).await?);
        }
    }
    db.close().await
}
