use super::*;
use axum::{body::Body, http::Request as HttpRequest};
use oteryn_identity::newsletter_mail::{Copy, Mailer};
use oteryn_notify::{CaptureSender, Delivery, EmailTemplate, Unsubscribe};
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[test]
fn postgres_newsletter_worker_rechecks_serving_unsubscribe_on_retry() -> TestResult {
    const CHILD: &str = "PORTAL_TEST_NEWSLETTER_TLS_KEY_FILE";
    if let Ok(key_file) = std::env::var(CHILD) {
        return tokio::runtime::Runtime::new()?.block_on(exercise(&key_file));
    }

    let fixture = tempfile::tempdir()?;
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let cert_file = fixture.path().join("ca.der");
    let key_file = fixture.path().join("key.der");
    std::fs::write(&cert_file, cert.der())?;
    std::fs::write(&key_file, signing_key.serialize_der())?;
    let roots = fixture.path().join("ca.pem");
    std::fs::write(&roots, cert.pem())?;
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "account_lifecycle_http::unsubscribe_tests::postgres_newsletter_worker_rechecks_serving_unsubscribe_on_retry",
            "--nocapture",
        ])
        .env("SSL_CERT_FILE", roots)
        .env("PORTAL_TEST_NEWSLETTER_TLS_CERT_FILE", cert_file)
        .env(CHILD, key_file)
        .status()?;
    assert!(status.success(), "newsletter fixture subprocess: {status}");
    Ok(())
}

async fn exercise(key_file: &str) -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = crate::privacy_web::test_support::database(&url).await?;
    let result = exercise_with_pool(&pool, key_file).await;
    crate::privacy_web::test_support::close(pool, admin, schema).await?;
    result
}

async fn exercise_with_pool(pool: &PgPool, key_file: &str) -> TestResult {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!(
        "https://localhost:{}/unsubscribe",
        listener.local_addr()?.port()
    );
    let key = vec![49; 32];
    let signer = Unsubscribe::new(key.clone(), base.clone())?;
    let mailer = Mailer::new(key, base.clone())?;
    assert!(Mailer::new(vec![49; 32], format!("{base}/wrong")).is_err());
    let terminations = termination::Terminations::new(
        pool.clone(),
        termination::Config::default(),
        Arc::new(TerminationBoundary),
    )?;
    let portals = [
        None,
        Some(Unsubscribe::new(vec![78; 32], base.clone())?),
        Some(signer),
    ]
    .map(|signer| router_with_signer(pool.clone(), terminations.clone(), false, false, signer));
    let serving = Arc::new(AtomicUsize::new(0));
    let front = Router::new().fallback({
        let portals = portals.clone();
        let serving = serving.clone();
        move |mut request: Request| {
            let app = portals[serving.load(Ordering::Relaxed)].clone();
            async move {
                let lang = language(request.uri().path());
                request.extensions_mut().insert(lang);
                match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                }
            }
        }
    });
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_single_cert(
        vec![std::fs::read(std::env::var("PORTAL_TEST_NEWSLETTER_TLS_CERT_FILE")?)?.into()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(std::fs::read(key_file)?.into()),
    )?;
    let server = tokio::spawn(oteryn_gameauth::devices::tls::serve(
        listener, tls, 64, front,
    ));

    let mut tx = pool.begin().await?;
    let copy = Copy::new("Newsletter", "Campaign copy")?;
    let security = oteryn_identity::sessions::security_notifications(pool.clone())
        .map_err(|error| error.to_string())?;
    let mut recipients = Vec::new();
    for (code, locale) in [("en", MailLanguage::En), ("pl", MailLanguage::Pl)] {
        let address = format!("{code}@newsletter.example.test");
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts (email, password_hash, status, locale, mail_locale, email_verified_at)
             VALUES ($1, 'fixture', 'active', 'en', $2, now()) RETURNING id",
        )
        .bind(&address)
        .bind(code)
        .fetch_one(&mut *tx)
        .await?;
        assert!(
            mailer
                .enqueue(pool, &mut tx, id, address.clone(), locale, &copy)
                .await?
                .is_none()
        );
        sqlx::query(
            "INSERT INTO account_notification_prefs(account_id, category, email_enabled, portal_enabled)
             VALUES ($1, 'news', true, false)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        let mail = mailer
            .enqueue(pool, &mut tx, id, address, locale, &copy)
            .await?
            .ok_or("missing queued newsletter")?;
        if code == "en" {
            // A previously queued localized link can predate template metadata.
            sqlx::query("UPDATE email_outbox SET template_kind=NULL WHERE id=$1")
                .bind(mail)
                .execute(&mut *tx)
                .await?;
        }
        let link: String =
            sqlx::query_scalar("SELECT unsubscribe_url FROM email_outbox WHERE id=$1")
                .bind(mail)
                .fetch_one(&mut *tx)
                .await?;
        let (path, token) = link
            .strip_prefix(base.trim_end_matches("/unsubscribe"))
            .and_then(|link| link.split_once("?token="))
            .ok_or("missing link to the configured portal")?;
        assert_eq!(path, format!("/{code}/unsubscribe"));
        recipients.push((id, mail, path.to_owned(), token.to_owned()));
    }
    // Older rows can have a valid signature on an unmounted path or no URL.
    // Neither can be honoured, so each ends on its first attempt.
    sqlx::query(
        "INSERT INTO email_outbox (account_id, category, recipient, subject, text_body, html_body, unsubscribe_url)
         SELECT account_id, category, recipient, 'Older row', text_body, html_body, url
         FROM email_outbox CROSS JOIN LATERAL
         (VALUES (replace(unsubscribe_url, '/en/unsubscribe', '/unsubscribe')), (NULL)) AS old(url)
         WHERE account_id = $1",
    )
    .bind(recipients[0].0)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO outbox (kind, payload, idempotency_key, max_attempts)
         SELECT 'notify.email', to_jsonb(id::text), id::text, 5 FROM email_outbox WHERE subject='Older row'",
    )
    .execute(&mut *tx)
    .await?;
    security
        .enqueue(&mut tx, recipients[0].0, &EmailTemplate::PasswordChanged)
        .await?;
    tx.commit().await?;

    let capture = Arc::new(CaptureSender::default());
    // Build a new worker from its own configuration on every attempt. The
    // security-only service it owns has a key independent of the web signer.
    let batch = || async {
        let mut registry = crate::worker::Registry::default();
        let security = oteryn_identity::sessions::security_notifications(pool.clone())
            .map_err(|error| error.to_string())?;
        let delivery = Delivery::new(security, capture.clone(), Some(&base))
            .map_err(|error| error.to_string())?;
        registry.notifications(delivery)?;
        registry
            .batch(pool)
            .await
            .map_err(|error| error.to_string())
    };
    assert_eq!(batch().await?, 5);
    {
        let sent = capture.emails.lock().map_err(|e| e.to_string())?;
        assert_eq!(sent.len(), 1);
        assert!(sent[0].unsubscribe.is_none());
    }
    let panel: Vec<(String, i64)> = sqlx::query_as(
        "SELECT state, count(*) FROM admin_mail_outbox WHERE kind='notify.news'
         GROUP BY state ORDER BY state",
    )
    .fetch_all(pool)
    .await?;
    // The portal without a mounted unsubscribe route defers the campaign
    // without using its attempts; the unusable older rows are dead at once.
    assert_eq!(panel, [("dead".into(), 2), ("pending".into(), 2)]);
    let attempts: Vec<(String, i32)> = sqlx::query_as(
        "SELECT o.state, o.attempts FROM outbox o JOIN email_outbox e ON o.idempotency_key=e.id::text
         WHERE e.category='news' ORDER BY o.state, o.attempts",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(
        attempts,
        [
            ("dead".into(), 1),
            ("dead".into(), 1),
            ("pending".into(), 0),
            ("pending".into(), 0),
        ]
    );
    // Past the deferral window an unanswered probe uses the job's attempt.
    sqlx::query(
        "UPDATE outbox SET created_at=created_at-make_interval(hours=>$1+1)
         WHERE id=(SELECT min(o.id::text)::uuid FROM outbox o JOIN email_outbox e ON o.idempotency_key=e.id::text
                   WHERE e.category='news' AND o.state='pending')",
    )
    .bind(oteryn_notify::NEWS_DEFERRAL_HOURS)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE outbox SET run_after=now() WHERE state='pending'")
        .execute(pool)
        .await?;
    assert_eq!(batch().await?, 2);
    let waiting: Vec<(String, i32, Option<String>)> = sqlx::query_as(
        "SELECT o.state, o.attempts, o.last_error FROM outbox o JOIN email_outbox e ON o.idempotency_key=e.id::text
         WHERE e.category='news' AND o.state<>'dead' ORDER BY o.attempts",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(
        waiting,
        [
            ("pending".into(), 0, None),
            (
                "pending".into(),
                1,
                Some(crate::worker::NEWS_PORTAL_NOT_SERVING.into())
            ),
        ]
    );
    for mode in [1, 2] {
        let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox WHERE state='pending'")
            .fetch_one(pool)
            .await?;
        assert_eq!(pending, 2);
        serving.store(mode, Ordering::Relaxed);
        sqlx::query("UPDATE outbox SET run_after=now() WHERE state='pending'")
            .execute(pool)
            .await?;
        assert_eq!(batch().await?, 2);
        let sent = capture.emails.lock().map_err(|e| e.to_string())?.len();
        assert_eq!(sent, if mode == 1 { 1 } else { 3 });
    }
    let durable: (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE delivered_at IS NOT NULL),
                count(*) FILTER (WHERE delivered_at IS NULL)
         FROM email_outbox",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(durable, (3, 2));
    let sent: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM admin_mail_outbox WHERE kind='notify.news' AND state='sent'",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(sent, 2);

    sqlx::query(
        "UPDATE outbox SET state='pending',run_after=now()
         WHERE idempotency_key IN (SELECT id::text FROM email_outbox WHERE subject='Newsletter')",
    )
    .execute(pool)
    .await?;
    assert_eq!(batch().await?, 2);
    assert_eq!(capture.emails.lock().map_err(|e| e.to_string())?.len(), 3);
    server.abort();

    for (account, mail, path, token) in recipients {
        check_public_methods(pool, &portals, account, &path, &token).await?;
        check_account_readers(pool, &portals[0], account, mail, language(&path)).await?;
    }
    Ok(())
}

fn language(path: &str) -> Language {
    if path.starts_with("/pl/") {
        Language::Pl
    } else {
        Language::En
    }
}

async fn check_public_methods(
    pool: &PgPool,
    portals: &[Router; 3],
    account: Uuid,
    path: &str,
    token: &str,
) -> TestResult {
    let uri = format!("{path}?token={token}");
    let peer: SocketAddr = "127.0.0.1:22222".parse()?;
    let portals = portals.clone().map(|router| {
        router
            .layer(Extension(language(path)))
            .layer(Extension(ConnectInfo(peer)))
    });
    for (router, expected) in portals.iter().zip([404, 422]) {
        assert_eq!(
            router
                .clone()
                .oneshot(HttpRequest::get(&uri).body(Body::empty())?)
                .await?
                .status(),
            expected,
        );
    }
    let app = &portals[2];
    let post = |url: &str, body: String| {
        HttpRequest::post(url)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
    };
    assert_eq!(
        portals[0]
            .clone()
            .oneshot(post(&uri, "List-Unsubscribe=One-Click".into())?)
            .await?
            .status(),
        404,
    );
    let action = format!("{path}/confirm");
    let form = |csrf: &str| serde_urlencoded::to_string([("_csrf", csrf), ("token", token)]);
    assert_eq!(
        app.clone()
            .oneshot(post(&action, form(&"a".repeat(64))?)?)
            .await?
            .status(),
        403,
    );
    assert_eq!(
        app.clone()
            .oneshot(post(
                &format!("{uri}0"),
                "List-Unsubscribe=One-Click".into()
            )?)
            .await?
            .status(),
        422,
    );
    let consent = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT email_enabled FROM account_notification_prefs WHERE account_id=$1 AND category='news'",
        )
        .bind(account)
        .fetch_one(pool)
    };
    assert!(consent().await?);
    let page = app
        .clone()
        .oneshot(HttpRequest::get(&uri).body(Body::empty())?)
        .await?;
    assert_eq!(page.status(), 200);
    let cookie = page
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("missing CSRF cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("empty CSRF cookie")?
        .to_owned();
    let body = String::from_utf8(
        axum::body::to_bytes(page.into_body(), 32_768)
            .await?
            .to_vec(),
    )?;
    assert!(body.contains(&format!("action=\"{action}\"")));
    let csrf = body
        .split_once("name=\"_csrf\" value=\"")
        .and_then(|(_, value)| value.split('"').next())
        .ok_or("missing CSRF token")?;
    let mut confirm = post(&action, form(csrf)?)?;
    confirm
        .headers_mut()
        .insert(header::COOKIE, cookie.parse()?);
    assert_eq!(app.clone().oneshot(confirm).await?.status(), 200);
    assert!(!consent().await?);

    sqlx::query("UPDATE account_notification_prefs SET email_enabled=true WHERE account_id=$1 AND category='news'")
        .bind(account)
        .execute(pool)
        .await?;
    for _ in 0..2 {
        assert_eq!(
            app.clone()
                .oneshot(post(&uri, "List-Unsubscribe=One-Click".into())?)
                .await?
                .status(),
            200,
        );
        assert!(!consent().await?);
    }
    Ok(())
}

async fn check_account_readers(
    pool: &PgPool,
    router: &Router,
    account: Uuid,
    mail: Uuid,
    lang: Language,
) -> TestResult {
    let session = oteryn_identity::mfa::random_token()?;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                  idle_expires_at,absolute_expires_at,sudo_until)
         VALUES($1,$2,repeat('a',64),'newsletter reader',now()+interval '5 minutes',
                now()+interval '10 minutes',now()+interval '5 minutes')",
    )
    .bind(Sha256::digest(session.as_bytes()).to_vec())
    .bind(account)
    .execute(pool)
    .await?;
    let page = router
        .clone()
        .oneshot(
            HttpRequest::get(format!("/{}/account/notifications", lang.code()))
                .header(
                    header::COOKIE,
                    format!("{}={session}", oteryn_web::session::COOKIE_NAME),
                )
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), 200);
    let body = String::from_utf8(
        axum::body::to_bytes(page.into_body(), 32_768)
            .await?
            .to_vec(),
    )?;
    assert!(body.contains(r#"name="news_email" value="true">"#));
    assert!(!body.contains("/unsubscribe"));

    use oteryn_identity::export::{ExportConfig, stream_download};
    let body = stream_download(pool, &ExportConfig { enabled: true }, &session)
        .await
        .map_err(|status| status.to_string())?;
    let document: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(body, 1024 * 1024).await?)?;
    let mail_id = mail.to_string();
    let delivered = document["email_outbox"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == mail_id))
        .ok_or("missing newsletter in owner export")?;
    assert!(delivered["delivered_at"].is_string());
    assert!(delivered.get("unsubscribe_url").is_none());
    let consent = document["notification_preferences"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["category"] == "news"))
        .ok_or("missing News preference in owner export")?;
    assert_eq!(consent["email_enabled"], false);
    Ok(())
}
