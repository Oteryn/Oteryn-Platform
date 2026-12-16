use super::*;
use axum::{body::Body, http::Request};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

fn rendered_alert_submission(
    html: &str,
) -> std::result::Result<String, Box<dyn std::error::Error>> {
    let (_, form) = html
        .split_once("method=\"post\" action=\"/console/integrity\">")
        .ok_or("missing open-case form")?;
    let (form, _) = form
        .split_once("</form>")
        .ok_or("unclosed open-case form")?;
    let mut fields = Vec::new();
    for control in form
        .split('<')
        .filter(|control| control.starts_with("input ") || control.starts_with("textarea "))
    {
        let (attributes, _) = control.split_once('>').ok_or("unclosed form control")?;
        let (_, name) = attributes
            .split_once(" name=\"")
            .ok_or("unnamed form control")?;
        let (name, _) = name.split_once('"').ok_or("unclosed field name")?;
        let value = match name {
            "subject" => "character:42",
            "summary" => "Escalation",
            _ => {
                attributes
                    .split_once(" value=\"")
                    .and_then(|(_, value)| value.split_once('"'))
                    .ok_or("missing field value")?
                    .0
            }
        };
        fields.push((name, value));
    }
    Ok(serde_urlencoded::to_string(fields)?)
}

#[test]
fn adm2_integrity_rendered_alert_case_form_decodes()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let id = Uuid::now_v7();
    let html = crate::console::integrity_rules::render_test_alert(id, "test")?;
    let body = rendered_alert_submission(&html)?;
    let form: Open = serde_urlencoded::from_str(&body)?;
    assert_eq!(form._csrf, "test");
    assert_eq!(form.alert_id, Some(id));
    assert_eq!(form.lang.as_deref(), Some("en"));
    assert_eq!(form.subject, "character:42");
    assert_eq!(form.summary, "Escalation");
    assert_eq!(form.submission.get_version_num(), 7);
    Ok(())
}

#[tokio::test]
async fn adm2_integrity_either_flag_off_returns_404()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let id = Uuid::now_v7();
    for (console, control) in [(false, false), (true, false), (false, true)] {
        let app = Integrity {
            pool: pool.clone(),
            console,
            control,
            flags: true,
        }
        .router();
        for (method, path) in [
            ("GET", ROOT.to_owned()),
            ("POST", ROOT.to_owned()),
            ("GET", format!("{ROOT}/cases/{id}")),
            ("POST", format!("{ROOT}/cases/{id}")),
            ("GET", format!("{ROOT}/watchlist")),
            ("POST", format!("{ROOT}/watchlist")),
            ("POST", format!("{ROOT}/watchlist/{id}")),
            ("GET", format!("{ROOT}/accounts/{id}")),
            ("GET", format!("{ROOT}/flags")),
            ("POST", format!("{ROOT}/flags/{id}")),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), MISSING);
        }
    }
    Ok(())
}

#[test]
fn adm2_integrity_masks_both_values_until_a_case_is_open() -> std::result::Result<(), askama::Error>
{
    let mut view = Sensitive {
        lang: "en",
        account: Uuid::now_v7(),
        case_id: None,
        rows: vec![Login {
            created_at: OffsetDateTime::UNIX_EPOCH,
            ip: Some("192.0.2.1".into()),
            device: Some("<device>".into()),
        }],
    };
    let masked = view.render()?;
    assert_eq!(masked.matches("Masked").count(), 2);
    assert!(!masked.contains("192.0.2.1"));
    assert!(!masked.contains("device&#62;"));
    view.lang = "pl";
    let masked_pl = view.render()?;
    assert!(masked_pl.contains(r#"<html lang="pl">"#));
    assert_eq!(masked_pl.matches("Ukryte").count(), 2);
    view.case_id = Some(Uuid::now_v7());
    let unmasked = view.render()?;
    assert!(unmasked.contains("192.0.2.1"));
    assert!(unmasked.contains("&#60;device&#62;"));
    Ok(())
}

#[test]
fn adm2_integrity_watch_requires_reason_and_expiry_and_stops_matching() {
    let payload = "_csrf=test&submission=01999999-9999-7999-8999-999999999999&subject=character:42";
    assert!(serde_urlencoded::from_str::<AddWatch>(&format!("{payload}&reason=Review")).is_err());
    assert!(serde_urlencoded::from_str::<AddWatch>(&format!("{payload}&days=1")).is_err());
    assert_eq!(watch_term(" Review ", "90"), Ok(("Review".into(), 90)));
    for (reason, days) in [
        ("", "1"),
        (" \n", "1"),
        ("review", ""),
        ("review", "0"),
        ("review", "91"),
    ] {
        assert_eq!(watch_term(reason, days), Err(INVALID));
    }
    let now = OffsetDateTime::UNIX_EPOCH;
    let expiry = now + time::Duration::seconds(1);
    assert!(active(expiry, false, now));
    assert!(!active(expiry, true, now));
    assert!(!active(expiry, false, expiry));
    assert!(!active(expiry, false, expiry + time::Duration::seconds(1)));
}

#[test]
fn adm2_integrity_case_and_watch_mutation_forms_are_closed()
-> std::result::Result<(), serde_urlencoded::de::Error> {
    let id = Uuid::now_v7();
    let form: Open = serde_urlencoded::from_str(
        "_csrf=test&submission=01999999-9999-7999-8999-999999999999&subject=character%3A42&summary=Review",
    )?;
    assert_eq!(subject(&form.subject), Ok("character:42".into()));
    assert_eq!(bounded(&form.summary), Ok("Review"));
    assert!(
        serde_urlencoded::from_str::<Open>(
            "_csrf=test&submission=01999999-9999-7999-8999-999999999999&summary=Review"
        )
        .is_err()
    );
    assert_eq!(subject("world:42"), Err(INVALID));
    assert_eq!(subject("account:42"), Err(INVALID));
    assert!(matches!(
        serde_urlencoded::from_str::<CaseChange>(&format!("_csrf=test&submission=01999999-9999-7999-8999-999999999999&action=assign&assignee={id}"))?,
        CaseChange::Assign { assignee, .. } if assignee == id
    ));
    assert!(
        serde_urlencoded::from_str::<CaseChange>(
            "_csrf=test&submission=01999999-9999-7999-8999-999999999999&action=assign&assignee=no"
        )
        .is_err()
    );
    assert!(matches!(
        serde_urlencoded::from_str::<CaseChange>("_csrf=test&submission=01999999-9999-7999-8999-999999999999&action=entry&kind=note&value=Review")?,
        CaseChange::Entry { kind, value, .. } if evidence(&kind, &value) == Ok("Review".into())
    ));
    assert_eq!(
        evidence("analytics", "https://example.invalid"),
        Err(INVALID)
    );
    assert_eq!(evidence("character", "<img>"), Err(INVALID));
    assert_eq!(evidence("receipt", &id.to_string()), Ok(id.to_string()));
    assert!(matches!(
        serde_urlencoded::from_str::<CaseChange>("_csrf=test&submission=01999999-9999-7999-8999-999999999999&action=close&outcome=Resolved")?,
        CaseChange::Close { outcome, .. } if bounded(&outcome) == Ok("Resolved")
    ));
    assert_eq!(bounded(" "), Err(INVALID));
    assert_eq!(require_open(false), Ok(()));
    assert_eq!(require_open(true), Err(CONFLICT));
    assert!(matches!(
        serde_urlencoded::from_str::<WatchChange>("_csrf=test&submission=01999999-9999-7999-8999-999999999999&action=renew&reason=Review&days=30")?,
        WatchChange::Renew { reason, days, .. } if watch_term(&reason, &days) == Ok(("Review".into(), 30))
    ));
    assert!(
        serde_urlencoded::from_str::<WatchChange>(
            "_csrf=test&submission=01999999-9999-7999-8999-999999999999&action=renew&reason=Review"
        )
        .is_err()
    );
    assert!(matches!(
        serde_urlencoded::from_str::<WatchChange>("_csrf=test&submission=01999999-9999-7999-8999-999999999999&action=end&reason=Resolved")?,
        WatchChange::End { reason, .. } if bounded(&reason) == Ok("Resolved")
    ));
    assert!(
        serde_urlencoded::from_str::<WatchChange>(
            "_csrf=test&submission=01999999-9999-7999-8999-999999999999&action=end"
        )
        .is_err()
    );
    Ok(())
}

// Requires the repository's isolated test database. The light filter runs the
// request, validation and rendering tests above without a database.
#[tokio::test]
async fn postgres_integrity_permissions_views_and_mutations_are_audited()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("integrity_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result = exercise_sensitive(&pool).await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    result
}

async fn exercise_sensitive(pool: &PgPool) -> std::result::Result<(), Box<dyn std::error::Error>> {
    use sha2::{Digest, Sha256};

    oteryn_db::migrate(pool).await?;
    let actor = Uuid::now_v7();
    let account = Uuid::now_v7();
    for id in [actor, account] {
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
            VALUES($1,$2,'test-only','active',clock_timestamp(),'en')",
        )
        .bind(id)
        .bind(format!("{id}@example.invalid"))
        .execute(pool)
        .await?;
    }
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('integrity_test') RETURNING id")
            .fetch_one(pool)
            .await?;
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.access'),($1,$2)",
    )
    .bind(role)
    .bind(MANAGE.as_str())
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(actor)
        .bind(role)
        .execute(pool)
        .await?;

    let session_id = "b".repeat(64);
    let session_hash: [u8; 32] = Sha256::digest(session_id.as_bytes()).into();
    let grant = "integrity-test-grant";
    let grant_hash: [u8; 32] = Sha256::digest(grant.as_bytes()).into();
    sqlx::query("WITH m AS (INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true) RETURNING generation)
         INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
         SELECT $3,$1,generation,sha256(convert_to('test-only','UTF8')),'grant',clock_timestamp()+interval '1 hour' FROM m")
        .bind(actor).bind([0u8; 32].as_slice()).bind(grant_hash.as_slice()).execute(pool).await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,data,authorization_generation)
         SELECT $2,id,'integrity-test',repeat('a',64),clock_timestamp()+interval '1 hour',clock_timestamp()+interval '1 hour',
          jsonb_build_object('mfa_grant',$3::text),native_security_generation FROM accounts WHERE id=$1")
        .bind(actor).bind(session_hash.as_slice()).bind(grant).execute(pool).await?;
    sqlx::query("INSERT INTO security_events(account_id,kind,ip,device) VALUES($1,'login_succeeded','192.0.2.1','sample browser')")
        .bind(account).execute(pool).await?;
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(rbac::SessionProof {
            session_hash,
            grant_hash,
        }),
    };
    let mut session_layer = oteryn_web::session::SessionLayer::new(pool.clone());
    session_layer.csrf.trusted_origins = vec!["https://staff.example.invalid".into()];
    let state = Integrity {
        pool: pool.clone(),
        console: true,
        control: true,
        flags: false,
    };
    let access_flags = super::super::access::Flags { console: true };
    let access = Router::new()
        .route(
            "/access",
            get(super::super::access::page::<
                super::super::access::StoredMetadata<web::PortalIdentity>,
            >),
        )
        .with_state(std::sync::Arc::new(super::super::access::Console {
            pool: pool.clone(),
            flags: access_flags,
            backend: super::super::access::StoredMetadata::new(
                pool.clone(),
                access_flags,
                web::PortalIdentity::configured(pool.clone()),
                crate::control::Config { enabled: false },
            ),
        }));
    let app = state
        .clone()
        .router()
        .merge(access)
        .merge(crate::console::integrity_rules::enabled_test_router(
            pool.clone(),
        ))
        .layer(axum::middleware::from_fn_with_state(
            session_layer,
            oteryn_web::session::middleware,
        ))
        .layer(Extension(context));
    let cookie = format!("{}={session_id}", oteryn_web::session::COOKIE_NAME);
    exercise_mutations(pool, &app, &cookie, actor, account).await?;
    postgres_active_alert_can_open_audited_case(pool, &app, &cookie, role).await?;
    let request = || {
        Request::builder()
            .uri(format!("{ROOT}/accounts/{account}"))
            .body(Body::empty())
    };
    assert_eq!(
        app.clone().oneshot(request()?).await?.status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,$2)")
        .bind(role)
        .bind(SENSITIVE.as_str())
        .execute(pool)
        .await?;
    let target = format!("account:{account}");
    for open in [false, true] {
        let case_id: Option<Uuid> = if open {
            Some(sqlx::query_scalar("INSERT INTO admin_integrity_cases(subject,summary) VALUES($1,'Review') RETURNING id")
                .bind(&target).fetch_one(pool).await?)
        } else {
            None
        };
        let response = app.clone().oneshot(request()?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let body = axum::body::to_bytes(response.into_body(), 50_000).await?;
        let body = std::str::from_utf8(&body)?;
        assert_eq!(body.contains("192.0.2.1"), open);
        assert_eq!(body.contains("sample browser"), open);
        let audit_rows: Vec<(Uuid, Value)> = sqlx::query_as(
            "SELECT actor,after FROM audit_log
            WHERE target=$1 AND action='console.integrity.sensitive.viewed' ORDER BY id",
        )
        .bind(&target)
        .fetch_all(pool)
        .await?;
        assert_eq!(audit_rows.len(), if open { 2 } else { 1 });
        assert_eq!(
            audit_rows.last(),
            Some(&(actor, json!({"case_id":case_id,"unmasked":open})))
        );
    }
    // The watch history already contains an ended entry for this account.
    assert_eq!(read_watch_badge(&state, context, &target).await, Ok(false));
    sqlx::query("INSERT INTO admin_integrity_watchlist(subject,reason,started_at,expires_at)
        VALUES($1,'Expired review',clock_timestamp()-interval '2 days',clock_timestamp()-interval '1 day')")
        .bind(&target).execute(pool).await?;
    assert_eq!(read_watch_badge(&state, context, &target).await, Ok(false));
    sqlx::query(
        "INSERT INTO admin_integrity_watchlist(subject,reason,expires_at)
        VALUES($1,'Current review',clock_timestamp()+interval '1 day')",
    )
    .bind(&target)
    .execute(pool)
    .await?;
    assert_eq!(read_watch_badge(&state, context, &target).await, Ok(true));

    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.manage')")
        .bind(role)
        .execute(pool)
        .await?;
    let access_request = || {
        Request::get("/access?lang=en")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
    };
    for _ in 0..2 {
        assert_eq!(
            app.clone().oneshot(access_request()?).await?.status(),
            StatusCode::OK
        );
    }
    let access_views: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log
        WHERE actor=$1 AND action='console.viewed' AND target='access'",
    )
    .bind(actor)
    .fetch_one(pool)
    .await?;
    assert_eq!(access_views, 2);

    sqlx::query(
        "ALTER TABLE audit_log ADD CONSTRAINT test_reject_view_audit
        CHECK (NOT (action='console.viewed' AND target='access')
            AND action NOT IN ('console.integrity.sensitive.viewed',
                'console.integrity.watch.badge_viewed')) NOT VALID",
    )
    .execute(pool)
    .await?;
    assert_eq!(
        app.clone().oneshot(access_request()?).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        read_watch_badge(&state, context, &target).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    );
    let denied = app.clone().oneshot(request()?).await?;
    assert_eq!(denied.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(denied.into_body(), 50_000).await?;
    assert!(!std::str::from_utf8(&body)?.contains("192.0.2.1"));

    sqlx::query("DELETE FROM role_permissions WHERE role_id=$1 AND permission=$2")
        .bind(role)
        .bind(MANAGE.as_str())
        .execute(pool)
        .await?;
    assert_eq!(
        read_watch_badge(&state, context, &target).await,
        Err(StatusCode::FORBIDDEN)
    );
    let id = Uuid::now_v7();
    let case_path = format!("{ROOT}/cases/{id}");
    let watch_list = format!("{ROOT}/watchlist");
    let watch_path = format!("{watch_list}/{id}");
    for (path, form) in [
        (ROOT, "subject=character:42&summary=Review".to_owned()),
        (&case_path, format!("action=assign&assignee={actor}")),
        (&case_path, "action=entry&kind=note&value=Review".into()),
        (&case_path, "action=close&outcome=Resolved".into()),
        (
            &watch_list,
            "subject=character:42&reason=Review&days=1".into(),
        ),
        (&watch_path, "action=renew&reason=Review&days=1".into()),
        (&watch_path, "action=end&reason=Resolved".into()),
    ] {
        assert_eq!(
            submit(&app, &cookie, path, &form).await?.status(),
            StatusCode::FORBIDDEN
        );
    }
    Ok(())
}

async fn postgres_active_alert_can_open_audited_case(
    pool: &PgPool,
    app: &Router,
    cookie: &str,
    role: Uuid,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let rule: Uuid = sqlx::query_scalar("SELECT id FROM admin_integrity_rules ORDER BY id LIMIT 1")
        .fetch_one(pool)
        .await?;
    let mut ids = Vec::new();
    for mode in ["shadow", "active"] {
        let alert: Uuid = sqlx::query_scalar(
            "INSERT INTO admin_integrity_evaluations(rule_id,version,window_start,mode,status,hit_count)
             VALUES($1,1,clock_timestamp(),$2,'hit',1) RETURNING id",
        ).bind(rule).bind(mode).fetch_one(pool).await?;
        ids.push(alert);
    }
    let [shadow, active] = <[Uuid; 2]>::try_from(ids).map_err(|_| "two evaluations required")?;
    let form = |id| format!("subject=character%3A42&summary=Escalation&alert_id={id}");
    assert_eq!(
        submit(app, cookie, ROOT, &form(active)).await?.status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission) VALUES($1,'game.analytics.player')",
    )
    .bind(role)
    .execute(pool)
    .await?;
    assert_eq!(
        submit(app, cookie, ROOT, &form(shadow)).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        submit(app, cookie, ROOT, &form(Uuid::now_v7()))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    sqlx::query(
        "INSERT INTO admin_integrity_evaluations
         (rule_id,version,window_start,mode,status,hit_count,acknowledged_at)
         SELECT $1,1,now() + n * interval '1 hour','active','hit',1,now()
         FROM generate_series(1,100) n",
    )
    .bind(rule)
    .execute(pool)
    .await?;
    let alerts = app
        .clone()
        .oneshot(
            Request::get("/console/integrity/alerts?lang=en")
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(alerts.status(), StatusCode::OK);
    let html = axum::body::to_bytes(alerts.into_body(), 256 * 1024).await?;
    assert!(std::str::from_utf8(&html)?.contains(&active.to_string()));
    let body = rendered_alert_submission(std::str::from_utf8(&html)?)?;
    let result = app
        .clone()
        .oneshot(
            Request::post(ROOT)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::ORIGIN, "https://staff.example.invalid")
                .header("sec-fetch-site", "same-origin")
                .body(Body::from(body))?,
        )
        .await?;
    assert_eq!(result.status(), StatusCode::SEE_OTHER);
    let case: Uuid = sqlx::query_scalar("SELECT id FROM admin_integrity_cases WHERE alert_id=$1")
        .bind(active)
        .fetch_one(pool)
        .await?;
    let location = format!("{ROOT}/cases/{case}?lang=en");
    assert_eq!(result.headers()[header::LOCATION], location);
    let detail = app
        .clone()
        .oneshot(
            Request::get(location)
                .header(header::COOKIE, cookie)
                .header(header::ACCEPT_LANGUAGE, "pl")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let html = axum::body::to_bytes(detail.into_body(), 256 * 1024).await?;
    assert!(std::str::from_utf8(&html)?.contains("Originating integrity alert"));
    let audited: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log WHERE action='console.integrity.case.opened'
         AND after->>'case_id'=$1 AND after->>'alert_id'=$2)",
    )
    .bind(case.to_string())
    .bind(active.to_string())
    .fetch_one(pool)
    .await?;
    assert!(audited);
    Ok(())
}

async fn submit(
    app: &Router,
    cookie: &str,
    path: &str,
    form: &str,
) -> std::result::Result<Response, Box<dyn std::error::Error>> {
    post_form(app, cookie, path, form, Uuid::now_v7()).await
}

async fn post_form(
    app: &Router,
    cookie: &str,
    path: &str,
    form: &str,
    submission: Uuid,
) -> std::result::Result<Response, Box<dyn std::error::Error>> {
    Ok(app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::ORIGIN, "https://staff.example.invalid")
                .header("sec-fetch-site", "same-origin")
                .body(Body::from(format!(
                    "_csrf={}&submission={submission}&{form}",
                    "a".repeat(64)
                )))?,
        )
        .await?)
}

async fn assert_mutation_replays(
    app: &Router,
    cookie: &str,
    path: &str,
    form: &str,
) -> std::result::Result<Response, Box<dyn std::error::Error>> {
    let submission = Uuid::now_v7();
    let first = post_form(app, cookie, path, form, submission).await?;
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    let replay = post_form(app, cookie, path, form, submission).await?;
    assert_eq!(replay.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        first.headers()[header::LOCATION],
        replay.headers()[header::LOCATION]
    );
    let changed = post_form(app, cookie, path, &format!("{form}x"), submission).await?;
    // Changing the last character of an assignee UUID also fails form decoding.
    assert!(matches!(
        changed.status(),
        CONFLICT | StatusCode::UNPROCESSABLE_ENTITY
    ));
    Ok(first)
}

async fn exercise_mutations(
    pool: &PgPool,
    app: &Router,
    cookie: &str,
    actor: Uuid,
    account: Uuid,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let subject = format!("account:{account}");
    let watchlist_path = format!("{ROOT}/watchlist");
    assert_eq!(
        submit(app, cookie, ROOT, "subject=note%3A42&summary=Review")
            .await?
            .status(),
        INVALID
    );
    let response = assert_mutation_replays(
        app,
        cookie,
        ROOT,
        &format!("subject=account%3A{account}&summary=Review"),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let case: Uuid = sqlx::query_scalar("SELECT id FROM admin_integrity_cases WHERE subject=$1")
        .bind(&subject)
        .fetch_one(pool)
        .await?;
    let case_path = format!("{ROOT}/cases/{case}");
    for (form, expected) in [
        (format!("action=assign&assignee={account}"), INVALID),
        (
            format!("action=assign&assignee={actor}"),
            StatusCode::SEE_OTHER,
        ),
        ("action=entry&kind=note&value=".into(), INVALID),
        (
            "action=entry&kind=note&value=Checked+history".into(),
            StatusCode::SEE_OTHER,
        ),
        ("action=close&outcome=".into(), INVALID),
        (
            "action=close&outcome=Resolved".into(),
            StatusCode::SEE_OTHER,
        ),
        ("action=close&outcome=Again".into(), CONFLICT),
    ] {
        let response = if expected == StatusCode::SEE_OTHER {
            assert_mutation_replays(app, cookie, &case_path, &form).await?
        } else {
            submit(app, cookie, &case_path, &form).await?
        };
        assert_eq!(response.status(), expected);
    }
    for (form, expected) in [
        (
            format!("subject=account%3A{account}&days=1&reason="),
            INVALID,
        ),
        (
            format!("subject=account%3A{account}&reason=Review"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("subject=account%3A{account}&days=1&reason=Review"),
            StatusCode::SEE_OTHER,
        ),
    ] {
        let response = if expected == StatusCode::SEE_OTHER {
            assert_mutation_replays(app, cookie, &watchlist_path, &form).await?
        } else {
            submit(app, cookie, &watchlist_path, &form).await?
        };
        assert_eq!(response.status(), expected);
    }
    let watch: Uuid =
        sqlx::query_scalar("SELECT id FROM admin_integrity_watchlist WHERE subject=$1")
            .bind(&subject)
            .fetch_one(pool)
            .await?;
    let watch_path = format!("{watchlist_path}/{watch}");
    assert_eq!(
        submit(
            app,
            cookie,
            &watch_path,
            "action=renew&days=90&reason=Review"
        )
        .await?
        .status(),
        CONFLICT
    );
    assert_eq!(
        assert_mutation_replays(
            app,
            cookie,
            &watch_path,
            "action=renew&days=90&reason=New+evidence"
        )
        .await?
        .status(),
        StatusCode::SEE_OTHER
    );
    let renewed: Uuid =
        sqlx::query_scalar("SELECT id FROM admin_integrity_watchlist WHERE renewed_from=$1")
            .bind(watch)
            .fetch_one(pool)
            .await?;
    let renewed_path = format!("{watchlist_path}/{renewed}");
    assert_eq!(
        submit(app, cookie, &renewed_path, "action=end&reason=")
            .await?
            .status(),
        INVALID
    );
    assert_eq!(
        assert_mutation_replays(app, cookie, &renewed_path, "action=end&reason=Resolved")
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        submit(app, cookie, &renewed_path, "action=end&reason=Resolved")
            .await?
            .status(),
        CONFLICT
    );

    for path in [ROOT, &case_path, &watchlist_path] {
        let response = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let actions: Vec<String> = sqlx::query_scalar("SELECT action FROM audit_log WHERE actor=$1 AND action LIKE 'console.integrity.%' ORDER BY id")
        .bind(actor).fetch_all(pool).await?;
    assert_eq!(
        actions,
        [
            "console.integrity.case.opened",
            "console.integrity.case.assigned",
            "console.integrity.case.entry_added",
            "console.integrity.case.closed",
            "console.integrity.watch.added",
            "console.integrity.watch.renewed",
            "console.integrity.watch.ended",
            "console.integrity.cases.viewed",
            "console.integrity.case.viewed",
            "console.integrity.watchlist.viewed",
        ]
    );
    Ok(())
}

#[test]
fn adm2_integrity_native_forms_send_same_origin() -> std::result::Result<(), askama::Error> {
    let list = Cases {
        lang: "en",
        rows: Vec::new(),
        csrf: "test".into(),
        filters: Filters::default(),
        next: None,
    };
    let detail = CaseDetail {
        lang: "en",
        case: Case {
            alert_id: None,
            id: Uuid::now_v7(),
            subject: "character:42".into(),
            summary: "Review".into(),
            assignee: None,
            outcome: None,
        },
        entries: Vec::new(),
        next: None,
        csrf: "test".into(),
    };
    let watchlist = Watchlist {
        lang: "en",
        rows: vec![Watch {
            id: Uuid::now_v7(),
            subject: "character:42".into(),
            reason: "Review".into(),
            expires_at: OffsetDateTime::UNIX_EPOCH,
            ended_reason: None,
            renewed: false,
            active: true,
        }],
        csrf: "test".into(),
        next: None,
    };
    for (html, forms) in [
        (list.render()?, 1),
        (detail.render()?, 3),
        (watchlist.render()?, 3),
    ] {
        assert!(html.contains(r#"<meta name="referrer" content="same-origin">"#));
        assert_eq!(html.matches(r#"method="post""#).count(), forms);
        assert_eq!(html.matches(r#"name="_csrf""#).count(), forms);
        let submissions: std::collections::HashSet<Uuid> = html
            .split(r#"name="submission" value=""#)
            .skip(1)
            .filter_map(|value| value.get(..36)?.parse().ok())
            .collect();
        assert_eq!(submissions.len(), forms);
    }
    Ok(())
}

#[test]
fn adm2_integrity_case_character_references_match_the_dossier() {
    for id in ["42", "character_1-2", "a.b", "abc/", "", &"a".repeat(81)] {
        let valid = super::super::players::valid_character_id(id);
        assert_eq!(subject(&format!("character:{id}")).is_ok(), valid);
        assert_eq!(evidence("character", id).is_ok(), valid);
    }
}
