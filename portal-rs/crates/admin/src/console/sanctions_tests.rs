use super::*;

#[test]
fn validates_typed_review_inputs() {
    let now = OffsetDateTime::UNIX_EPOCH + time::Duration::hours(1);
    assert!(expiry(Kind::Mute, "1970-01-01T02:00", now).is_ok());
    assert!(expiry(Kind::Jail, "1970-01-01T01:00", now).is_err());
    assert!(expiry(Kind::Mute, "", now).is_err());
    assert!(expiry(Kind::Ban, "", now).is_ok());
    assert!(expiry(Kind::Ban, "1970-03-01T01:00", now).is_err());
    assert!(expiry(Kind::Ban, "1970-01-01T02:00+01:00", now).is_err());
    let target = Uuid::now_v7();
    let report = Uuid::now_v7();
    let form = format!(
        "_csrf=test&lang=en&target={target}&report={report}&kind=mute&expires=1970-01-01T02%3A00"
    );
    assert!(serde_urlencoded::from_str::<Apply>(&format!("{form}&reason=conduct")).is_ok());
    assert!(serde_urlencoded::from_str::<Apply>(&format!("{form}&reason=arbitrary")).is_err());
}

#[test]
fn review_lifecycle_requires_current_revision_and_independent_approval() {
    let requester = Uuid::now_v7();
    let reviewer = Uuid::now_v7();
    let advance = |stage, revision, action, actor, eligible| {
        transition(stage, revision, action, requester, actor, eligible)
    };
    assert_eq!(advance(1, 1, Action::Approve, reviewer, true), Ok(2));
    assert_eq!(advance(2, 2, Action::Lift, requester, true), Ok(3));
    assert_eq!(advance(3, 3, Action::Approve, reviewer, true), Ok(4));
    assert_eq!(
        advance(1, 1, Action::Approve, requester, true),
        Err(Error::Denied)
    );
    assert_eq!(
        advance(3, 3, Action::Approve, requester, true),
        Err(Error::Denied)
    );
    assert_eq!(
        advance(3, 2, Action::Approve, reviewer, true),
        Err(Error::Conflict)
    );
    assert_eq!(
        advance(4, 4, Action::Lift, requester, true),
        Err(Error::Conflict)
    );
    assert_eq!(
        advance(1, 1, Action::Approve, reviewer, false),
        Err(Error::Conflict)
    );
}

#[tokio::test]
async fn persists_scoped_reviews_and_audits() -> Result<(), Box<dyn std::error::Error>> {
    with_review_db(exercise_review).await
}

async fn with_review_db(
    test: impl AsyncFnOnce(&PgPool) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("sanction_review_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result = test(&pool).await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

async fn account(pool: &PgPool) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES($1,'test-only','active',clock_timestamp(),'en') RETURNING id",
    )
    .bind(format!("{}@example.invalid", Uuid::now_v7()))
    .fetch_one(pool)
    .await
}

async fn staff(pool: &PgPool, seed: u8) -> Result<CheckContext, sqlx::Error> {
    let actor = account(pool).await?;
    let session_hash = [seed; 32];
    let grant = format!("grant-{seed}");
    use sha2::{Digest, Sha256};
    let grant_hash: [u8; 32] = Sha256::digest(grant.as_bytes()).into();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'",
    ).bind(actor).execute(pool).await?;
    sqlx::query(
        "WITH m AS (INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true) RETURNING generation)
         INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
         SELECT $3,$1,generation,sha256(convert_to('test-only','UTF8')),'grant',clock_timestamp()+interval '1 hour' FROM m",
    ).bind(actor).bind([0u8; 32].as_slice()).bind(grant_hash.as_slice()).execute(pool).await?;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,sudo_until,data,authorization_generation)
         SELECT $2,id,'review-test',repeat('a',64),clock_timestamp()+interval '1 hour',clock_timestamp()+interval '1 hour',
                clock_timestamp()+interval '14 minutes',jsonb_build_object('mfa_grant',$3::text),native_security_generation
         FROM accounts WHERE id=$1",
    ).bind(actor).bind(session_hash.as_slice()).bind(grant).execute(pool).await?;
    Ok(CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(rbac::SessionProof {
            session_hash,
            grant_hash,
        }),
    })
}

async fn review_case(pool: &PgPool) -> Result<(Uuid, Uuid), sqlx::Error> {
    let subject = account(pool).await?;
    let target: Uuid = sqlx::query_scalar(
        "WITH w AS (INSERT INTO world_status(id,name) VALUES(uuidv7(),'Review world') RETURNING id)
         INSERT INTO admin_sanction_review_targets(world_id,account_id,character_id)
         SELECT id,$1,uuidv7() FROM w RETURNING admin_sanction_review_targets.id",
    )
    .bind(subject)
    .fetch_one(pool)
    .await?;
    let report = sqlx::query_scalar(
        "INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
         VALUES($1,uuidv7(),'player','conduct',($1::uuid)::text) RETURNING id",
    ).bind(subject).fetch_one(pool).await?;
    Ok((target, report))
}

async fn exercise_review(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    oteryn_db::migrate(pool).await?;
    let service = Service {
        pool: pool.clone(),
        auth: Authorizer::new(
            pool.clone(),
            crate::web::PortalIdentity::configured(pool.clone()),
        )
        .with_game_flags(rbac::GamePermissionFlags {
            enabled: true,
            deploy: false,
        }),
    };
    let proposer = staff(pool, 1).await?;
    let reviewer = staff(pool, 2).await?;
    let (target, report) = review_case(pool).await?;
    let grant = |staff: CheckContext| async move {
        sqlx::query("INSERT INTO admin_sanction_review_grants(staff_id,target_id) VALUES($1,$2)")
            .bind(staff.account)
            .bind(target)
            .execute(pool)
            .await
    };
    grant(proposer).await?;
    let apply = || Apply {
        _csrf: String::new(),
        lang: "en".into(),
        target,
        report,
        kind: Kind::Ban,
        reason: Reason::Conduct,
        expires: String::new(),
    };
    let advance = |revision, action, reason| Advance {
        _csrf: String::new(),
        lang: "en".into(),
        revision,
        action,
        reason,
    };
    assert_eq!(service.propose(reviewer, apply()).await, Err(Error::Denied));
    let id = service.propose(proposer, apply()).await?;
    assert_eq!(
        service.propose(proposer, apply()).await,
        Err(Error::Conflict)
    );
    assert_eq!(
        service
            .advance(proposer, id, advance(1, Action::Approve, None))
            .await,
        Err(Error::Denied)
    );
    assert_eq!(
        service
            .advance(reviewer, id, advance(1, Action::Approve, None))
            .await,
        Err(Error::Denied)
    );
    grant(reviewer).await?;
    service
        .advance(reviewer, id, advance(1, Action::Approve, None))
        .await?;
    service
        .advance(
            proposer,
            id,
            advance(2, Action::Lift, Some(LiftReason::Review)),
        )
        .await?;
    service
        .advance(reviewer, id, advance(3, Action::Approve, None))
        .await?;
    let row: Review = sqlx::query_as("SELECT * FROM admin_sanction_reviews WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    assert_eq!(row.stage(), 4);
    let revisions: Vec<String> = sqlx::query_scalar(
        "SELECT after->>'revision' FROM audit_log WHERE target=$1 ORDER BY after->>'revision'",
    )
    .bind(id.to_string())
    .fetch_all(pool)
    .await?;
    assert_eq!(revisions, ["1", "2", "3", "4"]);
    let game_commands: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM support_enforcement_commands) + (SELECT count(*) FROM admin_control_requests)",
    ).fetch_one(pool).await?;
    assert_eq!(game_commands, 0);
    Ok(())
}

#[tokio::test]
async fn postgres_staff_review_password_confirmation() -> Result<(), Box<dyn std::error::Error>> {
    with_review_db(exercise_staff_confirmation).await
}

async fn exercise_staff_confirmation(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    use crate::{console::access, web};
    use oteryn_web::session::COOKIE_NAME;
    use sha2::{Digest, Sha256};

    oteryn_db::migrate(pool).await?;
    let identity = web::PortalIdentity::configured_from(pool.clone(), &|key| {
        (key == "OTERYN_MFA_KEY").then(|| "12".repeat(32))
    });
    let router = |console| {
        let flags = access::Flags { console };
        let panel = web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        };
        access::router(
            pool.clone(),
            flags,
            panel.clone(),
            identity.clone(),
            identity.clone(),
            access::StoredMetadata::new(
                pool.clone(),
                flags,
                identity.clone(),
                crate::control::Config::default(),
            ),
        )
        .merge(web::router(
            pool.clone(),
            panel,
            identity.clone(),
            identity.clone(),
        ))
    };
    let proposer = staff(pool, 1).await?;
    let password = oteryn_identity::password::hash("staff password")?;
    for lang in ["en", "pl"] {
        let (target, report) = review_case(pool).await?;
        sqlx::query("INSERT INTO admin_sanction_review_grants(staff_id,target_id) VALUES($1,$2)")
            .bind(proposer.account)
            .bind(target)
            .execute(pool)
            .await?;
        let actor = account(pool).await?;
        sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
            .bind(actor)
            .bind(&password)
            .execute(pool)
            .await?;
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id)
             SELECT $1,id FROM roles WHERE key='game_master_senior'",
        )
        .bind(actor)
        .execute(pool)
        .await?;
        let bearer = format!("{:x}", Sha256::digest(actor.as_bytes()));
        let cookie = format!("{COOKIE_NAME}={bearer}");
        let old_csrf = "a".repeat(64);
        let cookie_hash: [u8; 32] = Sha256::digest(bearer.as_bytes()).into();
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES($1,$2,'staff review browser',now()+interval '1 hour',now()+interval '1 day')",
        )
        .bind(cookie_hash.as_slice())
        .bind(&old_csrf)
        .execute(pool)
        .await?;
        crate::test_staff::browser(pool, actor, &cookie).await?;
        let list = format!("{PATH}?lang={lang}&before=ffffffff-ffff-7fff-bfff-ffffffffffff");
        let panel = format!("/admin/console/players?lang={lang}");
        let off = router(false);
        let admin_off = review_request(&off, "staff.test", "/admin", &cookie, None).await?;
        assert_eq!(admin_off.0, StatusCode::OK);
        assert!(!admin_off.1.contains("/admin/console/sanctions"));
        let panel_off = review_request(&off, "staff.test", &panel, &cookie, None).await?;
        assert!(!panel_off.1.contains("/admin/console/sanctions"));
        assert_eq!(
            review_request(&off, "staff.test", &list, &cookie, None)
                .await?
                .0,
            StatusCode::NOT_FOUND
        );

        let app = router(true);
        let panel_on = review_request(&app, "staff.test", &panel, &cookie, None).await?;
        assert_eq!(panel_on.0, StatusCode::OK);
        assert!(panel_on.1.contains("/admin/console/sanctions"));
        let service = Service {
            pool: pool.clone(),
            auth: Authorizer::new(pool.clone(), identity.clone()).with_game_flags(
                rbac::GamePermissionFlags {
                    enabled: true,
                    deploy: false,
                },
            ),
        };
        let id = service
            .propose(
                proposer,
                Apply {
                    _csrf: String::new(),
                    lang: lang.into(),
                    target,
                    report,
                    kind: Kind::Ban,
                    reason: Reason::Conduct,
                    expires: String::new(),
                },
            )
            .await?;
        let detail = review_url(lang, id);
        let action = format!("{PATH}/{id}");
        let approve = |csrf: &str| format!("_csrf={csrf}&lang={lang}&revision=1&action=approve");
        assert_eq!(
            review_request(&app, "staff.test", &detail, &cookie, None)
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
        sqlx::query("INSERT INTO admin_sanction_review_grants(staff_id,target_id) VALUES($1,$2)")
            .bind(actor)
            .bind(target)
            .execute(pool)
            .await?;
        assert_eq!(
            review_request(
                &app,
                "staff.test",
                &action,
                &cookie,
                Some(&approve(&old_csrf))
            )
            .await?
            .0,
            StatusCode::FORBIDDEN
        );

        let list_page = review_request(&app, "staff.test", &list, &cookie, None).await?;
        let detail_page = review_request(&app, "staff.test", &detail, &cookie, None).await?;
        assert_eq!(list_page.0, StatusCode::OK);
        assert_eq!(detail_page.0, StatusCode::OK);
        let confirm_href = |body: &str| -> Result<String, &'static str> {
            let (prefix, _) = body
                .split_once(&format!(">{}</a>", tr(lang, "sanctions-confirm")))
                .ok_or("missing confirmation link")?;
            let (_, href) = prefix.rsplit_once("href=\"").ok_or("missing link href")?;
            Ok(href.trim_end_matches('"').replace("&#38;", "&"))
        };
        let list_confirm = confirm_href(&list_page.1)?;
        let detail_confirm = confirm_href(&detail_page.1)?;
        let (confirm, back) = if lang == "en" {
            (&detail_confirm, &detail)
        } else {
            (&list_confirm, &list)
        };
        for (href, destination) in [(&list_confirm, &list), (&detail_confirm, &detail)] {
            let form = review_request(&app, "staff.test", href, &cookie, None).await?;
            assert_eq!(form.0, StatusCode::OK, "staff confirmation link {href}");
            assert!(form.1.contains(&format!("<html lang=\"{lang}\">")));
            assert!(
                form.1
                    .contains(&format!("href=\"{}\"", destination.replace('&', "&#38;")))
            );
        }
        let password_form =
            |csrf: &str, password| format!("_csrf={csrf}&current_password={password}");
        let good = password_form(&old_csrf, "staff+password");
        let missing_scope = detail_confirm.replace(&id.to_string(), &Uuid::now_v7().to_string());
        let malformed = format!("{confirm}&return_to=https://example.invalid");
        let wrong_csrf = password_form("wrong", "staff+password");
        for (router, host, path, body, expected) in [
            (
                &off,
                "staff.test",
                confirm.as_str(),
                None,
                StatusCode::NOT_FOUND,
            ),
            (
                &off,
                "staff.test",
                confirm,
                Some(good.as_str()),
                StatusCode::NOT_FOUND,
            ),
            (
                &app,
                "public.test",
                confirm,
                Some(&good),
                StatusCode::NOT_FOUND,
            ),
            (
                &app,
                "staff.test",
                &missing_scope,
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                &app,
                "staff.test",
                &missing_scope,
                Some(&good),
                StatusCode::FORBIDDEN,
            ),
            (
                &app,
                "staff.test",
                confirm,
                Some(&wrong_csrf),
                StatusCode::FORBIDDEN,
            ),
            (
                &app,
                "staff.test",
                &malformed,
                Some(&good),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            assert_eq!(
                review_request(router, host, path, &cookie, body).await?.0,
                expected,
                "{path}"
            );
        }
        let wrong = password_form(&old_csrf, "wrong");
        let refused = review_request(&app, "staff.test", confirm, &cookie, Some(&wrong)).await?;
        assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(refused.2.get(header::SET_COOKIE).is_none());
        assert_eq!(confirmation_events(pool, actor).await?, 0);
        let confirmed = review_request(&app, "staff.test", confirm, &cookie, Some(&good)).await?;
        assert_eq!(confirmed.0, StatusCode::SEE_OTHER);
        assert_eq!(confirmed.2[header::LOCATION], back.as_str());
        let new_cookie = confirmed.2[header::SET_COOKIE]
            .to_str()?
            .split_once(';')
            .ok_or("missing rotated session cookie attributes")?
            .0;
        assert_ne!(new_cookie, cookie);
        assert_eq!(confirmation_events(pool, actor).await?, 1);
        assert_ne!(
            review_request(&app, "staff.test", confirm, &cookie, Some(&good))
                .await?
                .0,
            StatusCode::SEE_OTHER
        );
        assert_eq!(confirmation_events(pool, actor).await?, 1);

        // A new router uses PostgreSQL state and the rotated cookie to resolve sudo and MFA.
        let restarted = router(true);
        let result = review_request(&restarted, "staff.test", back, new_cookie, None).await?;
        assert_eq!(result.0, StatusCode::OK);
        assert!(!result.1.contains(&tr(lang, "sanctions-confirm")));
        let review = review_request(&restarted, "staff.test", &detail, new_cookie, None).await?;
        assert_eq!(review.0, StatusCode::OK);
        assert!(!review.1.contains(&tr(lang, "sanctions-confirm")));
        let new_csrf = review
            .1
            .split_once("name=\"_csrf\" value=\"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .ok_or("missing review CSRF token")?
            .0;
        assert_ne!(new_csrf, old_csrf);
        assert_eq!(
            review_request(
                &restarted,
                "staff.test",
                &action,
                new_cookie,
                Some(&approve(&old_csrf))
            )
            .await?
            .0,
            StatusCode::FORBIDDEN
        );
        let approved = review_request(
            &restarted,
            "staff.test",
            &action,
            new_cookie,
            Some(&approve(new_csrf)),
        )
        .await?;
        assert_eq!(approved.0, StatusCode::SEE_OTHER);
        assert_eq!(approved.2[header::LOCATION], detail);
        let updated = review_request(&restarted, "staff.test", &detail, new_cookie, None).await?;
        assert_eq!(updated.0, StatusCode::OK);
        assert!(updated.1.contains(&tr(lang, "sanctions-apply-approved")));
        let approved_by: Option<Uuid> =
            sqlx::query_scalar("SELECT apply_approved_by FROM admin_sanction_reviews WHERE id=$1")
                .bind(id)
                .fetch_one(pool)
                .await?;
        assert_eq!(approved_by, Some(actor));
        let audit_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE target=$1 AND action='sanctions.apply_review_approved'",
        ).bind(id.to_string()).fetch_one(pool).await?;
        assert_eq!(audit_count, 1);
    }
    Ok(())
}

async fn confirmation_events(pool: &PgPool, actor: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed'",
    )
    .bind(actor)
    .fetch_one(pool)
    .await
}

async fn review_request(
    app: &Router,
    host: &str,
    path: &str,
    cookie: &str,
    form: Option<&str>,
) -> Result<(StatusCode, String, axum::http::HeaderMap), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::Request,
    };
    use tower::ServiceExt;
    let mut request = Request::builder()
        .uri(path)
        .header(header::HOST, host)
        .header(header::COOKIE, cookie)
        .extension(ConnectInfo(
            "192.0.2.40:4000".parse::<std::net::SocketAddr>()?,
        ));
    if form.is_some() {
        request = request
            .method("POST")
            .header(header::ORIGIN, format!("https://{host}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(form.unwrap_or_default().to_owned()))?)
        .await?;
    let (parts, body) = response.into_parts();
    let html = String::from_utf8(to_bytes(body, 100_000).await?.to_vec())?;
    Ok((parts.status, html, parts.headers))
}
