use super::{Database, verified};
use crate::{
    rbac::{
        Error, MutationAuthorization,
        staff::{self, InvitationKey, InviteError, NewInvitation},
    },
    web::PortalIdentity,
};
use sqlx::PgPool;
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

async fn account(pool: &PgPool, email: &str, status: &str, verified: bool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO accounts(email,status,email_verified_at,password_hash,locale)
        VALUES($1,$2,CASE WHEN $3 THEN now() END,'fixture','en') RETURNING id",
    )
    .bind(email)
    .bind(status)
    .bind(verified)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn operator_grant_checks_account_and_role_and_audits_once() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let active = account(&db.pool, "active@example.invalid", "active", true).await;
    account(
        &db.pool,
        "pending@example.invalid",
        "pending_verification",
        false,
    )
    .await;
    account(&db.pool, "closed@example.invalid", "closed", true).await;
    for email in [
        "pending@example.invalid",
        "closed@example.invalid",
        "missing@example.invalid",
    ] {
        assert!(matches!(
            staff::operator_grant(&db.pool, email, "support").await,
            Err(Error::Denied)
        ));
    }
    assert!(matches!(
        staff::operator_grant(&db.pool, "invalid", "support").await,
        Err(Error::InvalidInput)
    ));
    assert!(matches!(
        staff::operator_grant(&db.pool, "active@example.invalid", "unknown_role").await,
        Err(Error::RoleNotFound)
    ));
    assert!(matches!(
        staff::operator_grant(&db.pool, "active@example.invalid", "bad role").await,
        Err(Error::InvalidInput)
    ));
    let custom_role: Uuid =
        sqlx::query_scalar("INSERT INTO roles (key) VALUES ('custom_role_manager') RETURNING id")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_permissions (role_id,permission) VALUES ($1,'admin.roles.manage')",
    )
    .bind(custom_role)
    .execute(&db.pool)
    .await
    .unwrap();
    for role in ["platform_admin", "custom_role_manager"] {
        assert!(
            matches!(
                staff::operator_grant(&db.pool, "active@example.invalid", role).await,
                Err(Error::Denied)
            ),
            "protected role {role}"
        );
    }
    assert!(
        staff::operator_grant(&db.pool, " ACTIVE@example.invalid ", "support")
            .await
            .unwrap()
    );
    assert!(
        !staff::operator_grant(&db.pool, "active@example.invalid", "support")
            .await
            .unwrap()
    );
    let roles: Vec<String> = sqlx::query_scalar(
        "SELECT r.key FROM account_roles ar JOIN roles r ON r.id=ar.role_id WHERE ar.account_id=$1",
    )
    .bind(active)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(roles, vec!["support"]);
    let audits: Vec<(Option<Uuid>, String)> = sqlx::query_as(
        "SELECT actor,actor_source FROM audit_log WHERE action='rbac.role.granted' AND target=$1",
    )
    .bind(active.to_string())
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(audits, vec![(None, "operator-cli".to_owned())]);
    db.close().await;
}

#[tokio::test]
async fn invites_validate_scope_lifetime_and_recipient() {
    use crate::rbac::Authorizer;
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let pool = &db.pool;
    let admin = account(pool, "admin@example.invalid", "active", true).await;
    let foreign = account(pool, "foreign@example.invalid", "active", true).await;
    let restricted = account(pool, "restricted@example.invalid", "active", true).await;
    let admin_role = db.role("platform_admin").await;
    let support = db.role("support").await;
    let key = InvitationKey::from_secret(&"12".repeat(32)).unwrap();
    assert_eq!(
        sqlx::query("INSERT INTO account_roles (account_id,role_id) VALUES ($1,$2)")
            .bind(admin)
            .bind(admin_role)
            .execute(pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert!(
        staff::operator_grant(pool, "restricted@example.invalid", "support")
            .await
            .unwrap()
    );
    let auth = MutationAuthorization::new(Arc::new(Authorizer::new(
        pool.clone(),
        PortalIdentity::configured(pool.clone()),
    )));
    let mut actor = verified(admin);
    actor.session_proof = Some(crate::test_staff::proof(pool, admin).await.unwrap());
    let mut lower_actor = verified(restricted);
    lower_actor.session_proof = Some(crate::test_staff::proof(pool, restricted).await.unwrap());
    let input = |email, role, days| NewInvitation {
        request_key: Uuid::now_v7(),
        email,
        role,
        days,
        locale: "en",
    };

    for (email, days) in [
        ("invalid", 1),
        ("recipient@example.invalid", 0),
        ("recipient@example.invalid", 8),
    ] {
        assert!(matches!(
            staff::create(pool, &auth, actor, &key, input(email, support, days)).await,
            Err(InviteError::Rbac(Error::InvalidInput))
        ));
    }
    for (context, email, role) in [
        (actor, "recipient@example.invalid", admin_role),
        (actor, "admin@example.invalid", support),
        (lower_actor, "recipient@example.invalid", support),
    ] {
        assert!(matches!(
            staff::create(pool, &auth, context, &key, input(email, role, 1)).await,
            Err(InviteError::Rbac(Error::Denied))
        ));
    }

    // A role that can create invitations is still limited by its other grants.
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.staff_invites.create')",
    )
    .bind(support)
    .execute(pool)
    .await
    .unwrap();
    assert!(matches!(
        staff::create(
            pool,
            &auth,
            lower_actor,
            &key,
            input(
                "recipient@example.invalid",
                db.role("content_editor").await,
                1
            )
        )
        .await,
        Err(InviteError::Rbac(Error::Denied))
    ));

    let id = staff::create(
        pool,
        &auth,
        actor,
        &key,
        input("recipient@example.invalid", support, 7),
    )
    .await
    .unwrap()
    .unwrap();
    let token = key.token(id);
    assert!(staff::valid_token(&token));
    assert_ne!(key.token(Uuid::now_v7()), token);
    assert_eq!(staff::pending(pool, admin).await.unwrap().len(), 1);
    assert!(staff::pending(pool, foreign).await.unwrap().is_empty());
    assert!(matches!(
        staff::create(
            pool,
            &auth,
            actor,
            &key,
            input("recipient@example.invalid", support, 1)
        )
        .await,
        Err(InviteError::Duplicate)
    ));
    let payload: serde_json::Value = sqlx::query_scalar("SELECT payload FROM outbox WHERE kind=$1")
        .bind(staff::MAIL_JOB)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(payload, serde_json::json!({"invitation": id}));
    let message = staff::mail(pool, &key, id, "https://portal.example.invalid")
        .await
        .unwrap()
        .unwrap();
    assert!(message.body.ends_with(&token));

    let foreign_proof = crate::test_staff::proof(pool, foreign).await.unwrap();
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(admin)
        .execute(&mut *writer)
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(1),
            staff::accept(pool, foreign, &foreign_proof.session_hash, &token),
        )
        .await,
        Ok(Err(InviteError::Unavailable))
    ));
    writer.rollback().await.unwrap();
    let recipient = account(pool, "recipient@example.invalid", "active", true).await;
    let session_hash = oteryn_identity::verify::token_hash(&Uuid::now_v7().to_string());
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                  user_agent_summary,csrf_token,authorization_generation)
         SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour','invite-fixture',$2,
                native_security_generation FROM accounts WHERE id=$3",
    )
    .bind(&session_hash)
    .bind("b".repeat(64))
    .bind(recipient)
    .execute(pool)
    .await
    .unwrap();
    assert!(matches!(
        staff::accept(pool, recipient, &session_hash, &token).await,
        Err(InviteError::Mfa)
    ));
    let expiring_proof = crate::test_staff::proof(pool, recipient).await.unwrap();

    sqlx::raw_sql(
        "CREATE SEQUENCE staff_acceptance_fixture;
         CREATE FUNCTION staff_acceptance_fixture() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM nextval('staff_acceptance_fixture');
             PERFORM pg_sleep(2);
             RETURN NEW;
         END $$;
         CREATE TRIGGER staff_acceptance_fixture BEFORE INSERT ON audit_log
         FOR EACH ROW WHEN (NEW.action='rbac.invitation.accepted')
         EXECUTE FUNCTION staff_acceptance_fixture();",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE web_sessions SET idle_expires_at=clock_timestamp()+interval '1.5 seconds'
         WHERE id_hash=$1",
    )
    .bind(expiring_proof.session_hash.as_slice())
    .execute(pool)
    .await
    .unwrap();
    let result = staff::accept(pool, recipient, &expiring_proof.session_hash, &token).await;
    let reached_audit: bool = sqlx::query_scalar("SELECT is_called FROM staff_acceptance_fixture")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(reached_audit, "{result:?}");
    assert!(
        matches!(result, Err(InviteError::Unavailable)),
        "{result:?}"
    );
    sqlx::query("DROP TRIGGER staff_acceptance_fixture ON audit_log")
        .execute(pool)
        .await
        .unwrap();
    let proof = crate::test_staff::proof(pool, recipient).await.unwrap();

    let revoked = staff::create(
        pool,
        &auth,
        actor,
        &key,
        input("foreign@example.invalid", support, 1),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        staff::revoke(pool, &auth, lower_actor, revoked).await,
        Err(InviteError::Rbac(Error::Denied))
    ));
    staff::revoke(pool, &auth, actor, revoked).await.unwrap();
    assert!(
        staff::mail(pool, &key, revoked, "https://portal.example.invalid")
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        staff::accept(
            pool,
            foreign,
            &foreign_proof.session_hash,
            &key.token(revoked)
        )
        .await,
        Err(InviteError::Unavailable)
    ));

    let expired = staff::create(
        pool,
        &auth,
        actor,
        &key,
        input("foreign@example.invalid", support, 1),
    )
    .await
    .unwrap()
    .unwrap();
    sqlx::query("UPDATE staff_invitations SET created_at=now()-interval '2 days',expires_at=now()-interval '1 day' WHERE id=$1")
        .bind(expired).execute(pool).await.unwrap();
    assert!(matches!(
        staff::accept(
            pool,
            foreign,
            &foreign_proof.session_hash,
            &key.token(expired)
        )
        .await,
        Err(InviteError::Unavailable)
    ));
    sqlx::query(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,expires_at)
        SELECT $1,'other@example.invalid',$2,'en',sha256(i::text::bytea),now()+interval '1 hour'
        FROM generate_series(1,50) i",
    )
    .bind(admin)
    .bind(support)
    .execute(pool)
    .await
    .unwrap();
    assert!(matches!(
        staff::create(
            pool,
            &auth,
            actor,
            &key,
            input("foreign@example.invalid", support, 1)
        )
        .await,
        Err(InviteError::Limit)
    ));

    let (first, second) = tokio::join!(
        staff::accept(pool, recipient, &proof.session_hash, &token),
        staff::accept(pool, recipient, &proof.session_hash, &token),
    );
    assert!(matches!(
        (first, second),
        (Ok(()), Err(InviteError::Unavailable)) | (Err(InviteError::Unavailable), Ok(()))
    ));
    let roles: Vec<Uuid> =
        sqlx::query_scalar("SELECT role_id FROM account_roles WHERE account_id=$1")
            .bind(recipient)
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(roles, vec![support]);
    let accepted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE target=$1 AND action='rbac.invitation.accepted'",
    )
    .bind(id.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(accepted, 1);
    db.close().await;
}

#[test]
fn i18n_parity_includes_each_invitation_message() {
    let sources = [
        ("pl", include_str!("../../../../templates/admin/pl.ftl")),
        ("en", include_str!("../../../../templates/admin/en.ftl")),
    ];
    let keys = |source: &'static str| {
        source
            .lines()
            .filter_map(|line| line.split_once(" = "))
            .map(|(key, _)| key)
            .filter(|key| key.starts_with("invite-"))
            .collect::<Vec<_>>()
    };
    let labels = keys(sources[0].1);
    assert_eq!(labels, keys(sources[1].1));
    assert!(labels.len() >= 20);
    for (lang, _) in sources {
        for key in &labels {
            assert!(!crate::web::text(lang, key).is_empty(), "{lang}/{key}");
        }
    }
}

#[tokio::test]
async fn postgres_legacy_issuance_replays_completed_submissions() {
    use axum::{
        Extension,
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Method, Request, StatusCode, header},
    };
    use oteryn_db::outbox;
    use oteryn_identity::{export, termination::retention::Retention};
    use oteryn_web::ratelimit::RateLimiter;
    use std::{net::SocketAddr, process::Command};
    use tower::ServiceExt;

    // The production router reads mail and MFA settings from the environment.
    // Give this test a dedicated process so no other test inherits its settings.
    const CHILD: &str = "OTERYN_LEGACY_INVITE_TEST_CHILD";
    const STAFF: &str = "staff.example.invalid";
    const PUBLIC: &str = "https://portal.example.invalid";
    const EMAIL: &str = "recipient@example.invalid";
    const PATH: &str = "/admin/roles/invitations";
    if std::env::var_os(CHILD).is_none() {
        let (_, module) = module_path!().split_once("::").unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::postgres_legacy_issuance_replays_completed_submissions"),
                "--nocapture",
            ])
            .envs([
                (CHILD, "1"),
                ("OTERYN_ADMIN_PANEL", "true"),
                ("OTERYN_ADMIN_CONSOLE", "true"),
                ("OTERYN_ADMIN_HOST", STAFF),
                ("OTERYN_MFA_KEY", &"12".repeat(32)),
                ("OTERYN_PUBLIC_ORIGIN", PUBLIC),
                ("OTERYN_SMTP_HOST", "mail.example.invalid"),
                ("OTERYN_SMTP_USERNAME", "test"),
                ("OTERYN_SMTP_PASSWORD", "test"),
                ("OTERYN_MAIL_FROM", "mail@example.invalid"),
            ])
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open_at(Some(20261208100340))
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let pool = &db.pool;
    let inviter = account(pool, "admin@example.invalid", "active", true).await;
    let recipient = account(pool, EMAIL, "active", true).await;
    let support = db.role("support").await;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(inviter)
        .bind(db.role("platform_admin").await)
        .execute(pool)
        .await
        .unwrap();
    let old_email = "old-pending@example.invalid";
    let old_invite: Uuid = sqlx::query_scalar(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,expires_at)
         VALUES($1,$2,$3,'en',sha256('old'::bytea),now()+interval '1 hour') RETURNING id",
    )
    .bind(inviter)
    .bind(old_email)
    .bind(support)
    .fetch_one(pool)
    .await
    .unwrap();
    oteryn_db::migrate(pool).await.unwrap();

    let session = |actor| async move {
        let (proof, cookie) = crate::test_staff::proof_with_cookie(pool, actor)
            .await
            .unwrap();
        let csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(proof.session_hash.as_slice())
                .fetch_one(pool)
                .await
                .unwrap();
        (cookie, csrf)
    };
    let (issuer_cookie, issuer_csrf) = session(inviter).await;
    let (recipient_cookie, recipient_csrf) = session(recipient).await;
    let browser =
        |method: Method, path: &str, lang: &str, cookie: &str, csrf: &str, body: String| {
            let (host, origin) = if path.starts_with("/admin") {
                (STAFF, "https://staff.example.invalid")
            } else {
                ("portal.example.invalid", PUBLIC)
            };
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, host)
                .header(header::ORIGIN, origin)
                .header(header::ACCEPT_LANGUAGE, lang)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("x-csrf-token", csrf)
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 8080))))
                .body(Body::from(body))
                .unwrap()
        };
    let admin =
        |method, path, lang, csrf, body| browser(method, path, lang, &issuer_cookie, csrf, body);
    let router = |pool: &PgPool| {
        crate::web::configured_router(pool.clone())
            .unwrap()
            .merge(crate::console::access::configured_router(pool.clone()).unwrap())
            .layer(Extension(RateLimiter::new(pool.clone())))
    };
    let send = |app: &axum::Router, request| {
        let app = app.clone();
        async move { app.oneshot(request).await.unwrap() }
    };
    let text = |response: axum::response::Response| async {
        String::from_utf8(
            to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    };
    let request_key = |html: &str| {
        let (_, tail) = html.split_once("name=\"request_key\" value=\"").unwrap();
        let (key, _) = tail.split_once('"').unwrap();
        key.parse::<Uuid>().unwrap()
    };
    let form_body = |email: &str, key: Uuid| {
        serde_urlencoded::to_string([
            ("email", email),
            ("role", &support.to_string()),
            ("days", "7"),
            ("request_key", &key.to_string()),
        ])
        .unwrap()
    };
    let get = |path, lang| admin(Method::GET, path, lang, &issuer_csrf, String::new());
    let submit = |lang, csrf, body| admin(Method::POST, PATH, lang, csrf, body);
    let create = |lang, key| submit(lang, &issuer_csrf, form_body(EMAIL, key));
    let check_created = |response: axum::response::Response| {
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/admin/roles/invitations?result=created"
        );
    };

    let identity = PortalIdentity::configured(pool.clone());
    let off = crate::web::router(
        pool.clone(),
        crate::web::config_from(&|_| None).unwrap(),
        identity.clone(),
        identity,
    );
    for lang in ["en", "pl"] {
        for request in [
            get(PATH, lang),
            get("/admin/roles", lang),
            create(lang, Uuid::now_v7()),
        ] {
            let response = send(&off, request).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(!text(response).await.contains(PATH));
        }
    }

    let app = router(pool);
    for panel in ["/admin/roles", "/admin/console/access"] {
        let response = send(&app, get(panel, "en")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(text(response).await.contains(&format!("href=\"{PATH}\"")));
    }
    let en = send(&app, get(PATH, "en")).await;
    assert_eq!(en.status(), StatusCode::OK);
    let en = text(en).await;
    assert!(en.contains("<html lang=\"en\">"));
    assert!(en.contains(old_email));
    let accepted_key = request_key(&en);
    let pl = send(&app, get(PATH, "pl")).await;
    assert_eq!(pl.status(), StatusCode::OK);
    let pl = text(pl).await;
    assert!(pl.contains("<html lang=\"pl\">"));
    let revocation_key = request_key(&pl);
    assert_ne!(accepted_key, revocation_key);

    let duplicate = send(
        &app,
        submit("pl", &issuer_csrf, form_body(old_email, Uuid::now_v7())),
    )
    .await;
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
    assert!(
        text(duplicate)
            .await
            .contains(&crate::web::text("pl", "invite-duplicate"))
    );

    // The issuer loses the response. The separate worker sees exactly one job.
    check_created(send(&app, create("en", accepted_key)).await);
    check_created(send(&app, create("en", accepted_key)).await);
    let worker_pool = PgPool::connect_with(
        pool.connect_options()
            .as_ref()
            .clone()
            .options([("search_path", db.schema.as_str())]),
    )
    .await
    .unwrap();
    let jobs = outbox::claim(&worker_pool, 10, 60).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].kind, staff::MAIL_JOB);
    let payload: serde_json::Value = serde_json::from_str(&jobs[0].payload).unwrap();
    let id: Uuid = serde_json::from_value(payload["invitation"].clone()).unwrap();
    let signing_key = InvitationKey::configured().unwrap();
    let message = staff::mail(&worker_pool, &signing_key, id, PUBLIC)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message.recipient, EMAIL);
    let token = signing_key.token(id);
    assert!(
        message
            .body
            .ends_with(&format!("{PUBLIC}/en/staff-invitation?token={token}"))
    );
    assert!(
        outbox::finish(&worker_pool, &jobs[0], None, false)
            .await
            .unwrap()
    );

    let link = |lang: &str, token: &str| format!("/{lang}/staff-invitation?token={token}");
    let accept = |lang: &str| {
        browser(
            Method::POST,
            &format!("/{lang}/staff-invitation"),
            lang,
            &recipient_cookie,
            &recipient_csrf,
            serde_urlencoded::to_string([("token", &token)]).unwrap(),
        )
    };
    let accepted = send(&app, accept("en")).await;
    assert_eq!(accepted.status(), StatusCode::OK);
    assert!(
        text(accepted)
            .await
            .contains(&crate::web::text("en", "invite-accepted"))
    );
    let accepted_role: Uuid =
        sqlx::query_scalar("SELECT role_id FROM account_roles WHERE account_id=$1")
            .bind(recipient)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(accepted_role, support);
    let (recipient_cookie, recipient_csrf) = session(recipient).await;

    // Rebuild the web router on an independent pool after acceptance.
    drop(app);
    let app = router(&worker_pool);
    check_created(send(&app, create("pl", accepted_key)).await);
    let effects = || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM staff_invitations WHERE id<>$1),
                (SELECT count(*) FROM outbox WHERE kind='email.staff_invitation'),
                (SELECT count(*) FROM audit_log WHERE action='rbac.invitation.created')",
        )
        .bind(old_invite)
        .fetch_one(pool)
    };
    assert_eq!(effects().await.unwrap(), (1, 1, 1));
    for (body, csrf, status) in [
        (
            form_body(EMAIL, accepted_key),
            "bad-csrf",
            StatusCode::FORBIDDEN,
        ),
        (
            form_body(EMAIL, Uuid::nil()),
            &issuer_csrf,
            StatusCode::BAD_REQUEST,
        ),
        (
            form_body("changed@example.invalid", accepted_key),
            &issuer_csrf,
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("email={EMAIL}&role={support}&days=7"),
            &issuer_csrf,
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = send(&app, submit("en", csrf, body)).await;
        assert_eq!(response.status(), status);
    }
    let forbidden = send(
        &app,
        browser(
            Method::POST,
            PATH,
            "en",
            &recipient_cookie,
            &recipient_csrf,
            form_body(EMAIL, accepted_key),
        ),
    )
    .await;
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    assert_eq!(effects().await.unwrap(), (1, 1, 1));

    // A fresh form can issue to the same address after acceptance.
    check_created(send(&app, create("pl", revocation_key)).await);
    let pending_id = || {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM staff_invitations WHERE email=$1 AND accepted_at IS NULL
            AND revoked_at IS NULL AND expires_at>clock_timestamp()",
        )
        .bind(EMAIL)
        .fetch_one(pool)
    };
    let revoked = pending_id().await.unwrap();
    let revoke = format!("{PATH}/{revoked}/revoke");
    let response = send(
        &app,
        admin(Method::POST, &revoke, "pl", &issuer_csrf, String::new()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/admin/roles/invitations?result=revoked"
    );
    check_created(send(&app, create("pl", revocation_key)).await);
    assert_eq!(effects().await.unwrap(), (2, 2, 2));

    let listing = text(send(&app, get(PATH, "pl")).await).await;
    assert!(!listing.contains(EMAIL));
    let expiry_key = request_key(&listing);
    check_created(send(&app, create("pl", expiry_key)).await);
    let expired = pending_id().await.unwrap();
    sqlx::query(
        "UPDATE staff_invitations
        SET created_at=created_at-interval '1000 hours',expires_at=expires_at-interval '1000 hours'
        WHERE email=$1",
    )
    .bind(EMAIL)
    .execute(pool)
    .await
    .unwrap();
    check_created(send(&app, create("pl", expiry_key)).await);
    assert_eq!(effects().await.unwrap(), (3, 3, 3));

    for (lang, terminal_id) in [("en", id), ("pl", revoked), ("pl", expired)] {
        let link = link(lang, &signing_key.token(terminal_id));
        let response = send(
            &app,
            browser(
                Method::GET,
                &link,
                lang,
                &recipient_cookie,
                &recipient_csrf,
                String::new(),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(
            staff::mail(&worker_pool, &signing_key, terminal_id, PUBLIC)
                .await
                .unwrap()
                .is_none()
        );
    }

    // Start from a finalized closure and run the real disposal worker.
    sqlx::query("UPDATE accounts SET email='closed@account.invalid',status='closed' WHERE id=$1")
        .bind(recipient)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at,disposal_addresses)
         VALUES($1,now()-interval '60 days',now()-interval '32 days',now()-interval '31 days',
                ARRAY[sha256(convert_to($2,'UTF8'))])",
    ).bind(recipient).bind(EMAIL).execute(pool).await.unwrap();
    Retention(worker_pool.clone()).run(10).await.unwrap();
    assert_eq!(effects().await.unwrap().0, 0);
    let erased_references: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM staff_invitation_receipts WHERE inviter=$1 AND invitation_id IS NULL",
    )
    .bind(inviter)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(erased_references, 3);
    let before_replay = effects().await.unwrap();
    for key in [accepted_key, revocation_key, expiry_key] {
        check_created(send(&app, create("pl", key)).await);
    }
    assert_eq!(effects().await.unwrap(), before_replay);
    assert!(
        staff::mail(&worker_pool, &signing_key, id, PUBLIC)
            .await
            .unwrap()
            .is_none()
    );
    crate::test_staff::recent_password(pool, &issuer_cookie)
        .await
        .unwrap();
    let (_, session) = issuer_cookie.split_once('=').unwrap();
    let download = export::stream_download(
        &worker_pool,
        &export::ExportConfig { enabled: true },
        session,
    )
    .await
    .unwrap();
    let document: serde_json::Value =
        serde_json::from_slice(&to_bytes(download, 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(document["staff_invitations"].as_array().unwrap().len(), 1);
    assert_eq!(
        document["staff_invitations"][0]["id"],
        old_invite.to_string()
    );
    assert!(document.get("staff_invitation_receipts").is_none());

    drop(app);
    worker_pool.close().await;
    db.close().await;
}
