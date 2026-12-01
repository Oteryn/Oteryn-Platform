use super::*;
use axum::{body::Body, http::Request};
use oteryn_notify::{CaptureSender, Category, EmailTemplate, Notifications, Unsubscribe};
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn postgres_stale_settings_cannot_restore_unsubscribed_consent() -> TestResult {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await? else {
        eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let (pool, admin, schema) =
        crate::privacy_web::test_support::database(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
            .await?;
    let result = async {
        for (language, other) in [(Language::En, "pl"), (Language::Pl, "en")] {
            exercise(&pool, language, other).await?;
        }
        Ok(())
    }
    .await;
    crate::privacy_web::test_support::close(pool, admin, schema).await?;
    result
}

async fn exercise(pool: &PgPool, language: Language, other: &str) -> TestResult {
    let lang = language.code();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES($1,'!fixture','active',$2,now()) RETURNING id",
    )
    .bind(format!("preferences-{lang}@example.test"))
    .bind(lang)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_notification_prefs(account_id,category,updated_at)
         VALUES ($1,'news',now()-interval '1 year')",
    )
    .bind(account)
    .execute(pool)
    .await?;
    let session = oteryn_identity::mfa::random_token()?;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until)
         VALUES($1,$2,$3,'settings fixture',now()+interval '1 hour',now()+interval '1 day',
                now()+interval '5 minutes')",
    )
    .bind(Sha256::digest(session.as_bytes()).to_vec())
    .bind(account)
    .bind(oteryn_identity::mfa::random_token()?)
    .execute(pool)
    .await?;
    let cookie = format!("{}={session}", oteryn_web::session::COOKIE_NAME);
    let settings = format!("/{lang}/account/notifications");
    let unsubscribe = format!("/{lang}/unsubscribe");
    let confirm = format!("{unsubscribe}/confirm");
    let make_router = |tokens| -> TestResult<Router> {
        let peer: SocketAddr = if lang == "en" {
            "127.0.0.1:12345"
        } else {
            "127.0.0.2:12345"
        }
        .parse()?;
        let closure = termination::Terminations::new(
            pool.clone(),
            termination::Config::default(),
            Arc::new(TerminationBoundary),
        )?;
        Ok(router(pool.clone(), closure, false, tokens)
            .layer(Extension(language))
            .layer(Extension(ConnectInfo(peer))))
    };
    let off = make_router(None)?;
    assert_eq!(
        off.clone()
            .oneshot(Request::get(&unsubscribe).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND,
    );
    for path in [&unsubscribe, &confirm] {
        assert_eq!(
            post(&off, path, None, &[("List-Unsubscribe", "One-Click")])
                .await?
                .status(),
            StatusCode::NOT_FOUND,
        );
    }
    let empty = settings_page(&off, &settings, &cookie).await?;
    assert!(!empty.contains(&unsubscribe));
    assert_checked(&empty, false);
    assert!(empty.contains(&format!("value=\"{lang}\" lang=\"{lang}\" selected")));
    assert_eq!(
        save_form(&off, &settings, &cookie, &empty, lang, true)
            .await?
            .status(),
        StatusCode::SEE_OTHER,
    );

    let tokens = Unsubscribe::new(vec![1; 32], format!("https://example.test{unsubscribe}"))?;
    let on = make_router(Some(tokens.clone()))?;
    let notifications = Notifications {
        pool: pool.clone(),
        accounts: Arc::new(AccountState(pool.clone())),
        unsubscribe: tokens.clone(),
    };
    let mut tx = pool.begin().await?;
    for template in [
        EmailTemplate::Newsletter {
            title: "Fixture newsletter".into(),
            body: "Fixture".into(),
        },
        EmailTemplate::Support {
            body: "Fixture support reply".into(),
        },
    ] {
        assert!(
            notifications
                .enqueue(&mut tx, account, &template)
                .await?
                .is_some()
        );
    }
    tx.commit().await?;
    let initial = settings_page(&on, &settings, &cookie).await?;
    assert_checked(&initial, true);
    let csrf = hidden(&initial, "_csrf").ok_or("missing settings CSRF")?;
    let expiry = sqlx::types::time::OffsetDateTime::now_utc().unix_timestamp() + 600;
    let mut refreshed = initial.clone();
    let mut stale = String::new();
    for (category, checkbox) in [
        (Category::News, "news_email"),
        (Category::Support, "support_email"),
        (Category::Operational, "operational_email"),
    ] {
        stale = refreshed;
        assert!(email_checked(&stale, checkbox));
        let token = tokens.token(account, category, expiry)?;
        if category == Category::Support {
            let link = format!("{unsubscribe}?token={token}");
            assert_eq!(
                on.clone()
                    .oneshot(
                        Request::get(link)
                            .header("cookie", &cookie)
                            .body(Body::empty())?
                    )
                    .await?
                    .status(),
                StatusCode::OK,
            );
            assert_eq!(
                post(
                    &on,
                    &confirm,
                    Some(&cookie),
                    &[("_csrf", csrf), ("token", &token)]
                )
                .await?
                .status(),
                StatusCode::OK,
            );
        } else {
            assert_eq!(
                post(
                    &on,
                    &format!("{unsubscribe}?token={token}"),
                    None,
                    &[("List-Unsubscribe", "One-Click")]
                )
                .await?
                .status(),
                StatusCode::OK,
            );
        }
        assert!(!notifications.preference(account, category).await?.0);
        let result = save_form(&on, &settings, &cookie, &stale, other, false).await?;
        assert!(
            !notifications.preference(account, category).await?.0,
            "stale save restored {category:?} consent for {lang}",
        );
        assert_eq!(result.status(), StatusCode::CONFLICT);
        refreshed = response_body(result).await?;
        assert!(!email_checked(&refreshed, checkbox));
    }
    assert_preferences(pool, account, lang).await?;
    assert_checked(&refreshed, false);

    let notice = text(language, "settings-changed");
    assert!(!notice.is_empty() && refreshed.contains(&notice));
    drop(on);
    let restarted = make_router(Some(tokens.clone()))?;
    assert_eq!(
        save_form(&restarted, &settings, &cookie, &stale, other, false)
            .await?
            .status(),
        StatusCode::CONFLICT,
    );
    assert_eq!(
        post(
            &restarted,
            &settings,
            Some(&cookie),
            &[
                ("_csrf", csrf),
                ("mail_locale", other),
                ("news_email", "true")
            ]
        )
        .await?
        .status(),
        StatusCode::CONFLICT,
    );
    assert_eq!(
        post(
            &restarted,
            &settings,
            Some(&cookie),
            &[("_csrf", "invalid"), ("mail_locale", other)]
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN,
    );
    assert_eq!(
        save_form(&restarted, &settings, &cookie, &refreshed, "invalid", false)
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY,
    );
    assert_preferences(pool, account, lang).await?;
    assert_eq!(
        save_form(&restarted, &settings, &cookie, &refreshed, other, false)
            .await?
            .status(),
        StatusCode::SEE_OTHER,
    );
    assert_preferences(pool, account, other).await?;
    assert_checked(&settings_page(&restarted, &settings, &cookie).await?, false);

    let worker = Notifications {
        pool: pool.clone(),
        accounts: Arc::new(AccountState(pool.clone())),
        unsubscribe: tokens,
    };
    let jobs = oteryn_db::outbox::claim(pool, 2, 120).await?;
    assert_eq!(jobs.len(), 2);
    let sender = CaptureSender::default();
    for job in jobs {
        worker.deliver(&job, &sender).await?;
    }
    assert!(
        sender
            .emails
            .lock()
            .map_err(|_| "capture lock poisoned")?
            .is_empty()
    );
    assert_export(pool, &session).await?;
    Ok(())
}

async fn assert_export(pool: &PgPool, session: &str) -> TestResult {
    use oteryn_identity::export::{ExportConfig, stream_download};
    let export = stream_download(pool, &ExportConfig { enabled: true }, session)
        .await
        .map_err(|status| status.to_string())?;
    let export: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(export, 100_000).await?)?;
    let preferences = export["notification_preferences"]
        .as_array()
        .ok_or("missing exported preferences")?;
    for category in ["news", "support", "operational"] {
        assert!(preferences.iter().any(
            |row| row["category"] == category && row["email_enabled"].as_bool() == Some(false)
        ));
    }
    Ok(())
}

async fn assert_preferences(pool: &PgPool, account: Uuid, language: &str) -> TestResult {
    let prefs = notification_preferences::current(pool, account)
        .await?
        .ok_or("missing preferences")?;
    assert_eq!(prefs.choices.news, (false, true));
    assert_eq!(prefs.choices.support, (false, true));
    assert_eq!(prefs.choices.operational, Some(false));
    assert_eq!(prefs.language, language);
    Ok(())
}

fn assert_checked(body: &str, checked: bool) {
    for name in ["news_email", "support_email", "operational_email"] {
        assert_eq!(email_checked(body, name), checked, "{name}");
    }
}

fn email_checked(body: &str, name: &str) -> bool {
    body.contains(&format!("name=\"{name}\" value=\"true\" checked>"))
}

fn hidden<'a>(body: &'a str, name: &str) -> Option<&'a str> {
    body.split_once(&format!("name=\"{name}\" value=\""))?
        .1
        .split_once('"')
        .map(|(value, _)| value)
}

async fn response_body(response: Response) -> TestResult<String> {
    Ok(String::from_utf8(
        axum::body::to_bytes(response.into_body(), 100_000)
            .await?
            .to_vec(),
    )?)
}

async fn settings_page(app: &Router, path: &str, cookie: &str) -> TestResult<String> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("cookie", cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    response_body(response).await
}

async fn save_form(
    app: &Router,
    path: &str,
    cookie: &str,
    page: &str,
    language: &str,
    enable_all: bool,
) -> TestResult<Response> {
    let mut fields = vec![
        (
            "_csrf",
            hidden(page, "_csrf").ok_or("missing settings CSRF")?,
        ),
        ("mail_locale", language),
        ("news_portal", "true"),
        ("support_portal", "true"),
        ("operational_present", "true"),
    ];
    if let Some(revision) = hidden(page, "revision") {
        fields.push(("revision", revision));
    }
    for name in ["news_email", "support_email", "operational_email"] {
        if enable_all || email_checked(page, name) {
            fields.push((name, "true"));
        }
    }
    post(app, path, Some(cookie), &fields).await
}

async fn post(
    app: &Router,
    path: &str,
    cookie: Option<&str>,
    fields: &[(&str, &str)],
) -> TestResult<Response> {
    let mut request =
        Request::post(path).header("content-type", "application/x-www-form-urlencoded");
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    Ok(app
        .clone()
        .oneshot(request.body(Body::from(serde_urlencoded::to_string(fields)?))?)
        .await?)
}
