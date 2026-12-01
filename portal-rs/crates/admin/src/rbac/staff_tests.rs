use super::{Database, verified};
use crate::{
    rbac::{
        Error, MutationAuthorization,
        staff::{self, InvitationKey, InviteError, NewInvitation},
    },
    web::PortalIdentity,
};
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
    middleware,
};
use oteryn_web::ratelimit::RateLimiter;
use sqlx::PgPool;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tower::ServiceExt;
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

#[tokio::test]
async fn postgres_staff_invitation_accepts_shared_public_origin_in_en_and_pl() {
    const TEST_MODE: &str = "OTERYN_STAFF_INVITATION_ORIGIN_TEST";
    const HOST: &str = "portal.example.invalid";
    const CONFIGURED_ORIGIN: &str = "https://portal.example.invalid:443/";
    const BROWSER_ORIGIN: &str = "https://portal.example.invalid";
    let secret = "12".repeat(32);
    let Ok(panel) = std::env::var(TEST_MODE) else {
        // Router configuration reads process-wide settings. Give each case its own process.
        for panel in ["true", "false"] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "rbac::tests::staff_tests::postgres_staff_invitation_accepts_shared_public_origin_in_en_and_pl",
                    "--exact",
                    "--nocapture",
                ])
                .env(TEST_MODE, panel)
                .env("OTERYN_ADMIN_PANEL", panel)
                .env("OTERYN_ADMIN_HOST", HOST)
                .env("OTERYN_PUBLIC_ORIGIN", CONFIGURED_ORIGIN)
                .env("OTERYN_MFA_KEY", &secret)
                .status()
                .unwrap();
            assert!(status.success(), "admin panel {panel}");
        }
        return;
    };
    let panel_enabled = panel == "true";

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let pool = &db.pool;
    let inviter = account(pool, "inviter@example.invalid", "active", true).await;
    let support = db.role("support").await;
    sqlx::query("INSERT INTO account_roles (account_id,role_id) VALUES ($1,$2)")
        .bind(inviter)
        .bind(db.role("platform_admin").await)
        .execute(pool)
        .await
        .unwrap();
    let auth = MutationAuthorization::new(Arc::new(crate::rbac::Authorizer::new(
        pool.clone(),
        PortalIdentity::configured(pool.clone()),
    )));
    let mut actor = verified(inviter);
    let (proof, inviter_cookie) = crate::test_staff::proof_with_cookie(pool, inviter)
        .await
        .unwrap();
    actor.session_proof = Some(proof);
    let key = InvitationKey::from_secret(&secret).unwrap();
    let router = || {
        oteryn_web::register::configured(crate::web::configured_router(pool.clone()).unwrap())
            .layer(middleware::from_fn_with_state(
                RateLimiter::new(pool.clone()),
                oteryn_web::ratelimit::supply,
            ))
            .layer(Extension(ConnectInfo(SocketAddr::from((
                [192, 0, 2, 1],
                443,
            )))))
    };
    let get = |path: &str, cookie: &str| {
        Request::get(path)
            .header(header::HOST, HOST)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap()
    };
    async fn html(app: Router, request: Request<Body>, status: StatusCode) -> String {
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), status);
        String::from_utf8(
            to_bytes(response.into_body(), 128 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }
    let panel_status = if panel_enabled {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };
    let invitations = "/admin/roles/invitations";
    let roles_page = html(router(), get("/admin/roles", &inviter_cookie), panel_status).await;
    assert_eq!(
        roles_page.contains(&format!("href=\"{invitations}\"")),
        panel_enabled
    );

    for (lang, accept_label, accepted_label) in [
        ("en", "Accept invitation", "Invitation accepted."),
        ("pl", "Przyjmij zaproszenie", "Przyjęto zaproszenie."),
    ] {
        let email = format!("recipient-{lang}@example.invalid");
        let id = staff::create(
            pool,
            &auth,
            actor,
            &key,
            NewInvitation {
                email: &email,
                role: support,
                days: 7,
                locale: lang,
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE staff_invitations
             SET created_at=created_at-interval '1 day', expires_at=expires_at-interval '1 day'
             WHERE id=$1",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(staff::pending(pool, inviter).await.unwrap()[0].0, id);

        let mail = staff::mail(pool, &key, id, CONFIGURED_ORIGIN.trim_end_matches('/'))
            .await
            .unwrap()
            .unwrap();
        let link = mail.body.lines().last().unwrap();
        let path = link
            .strip_prefix(CONFIGURED_ORIGIN.trim_end_matches('/'))
            .unwrap();
        let recipient = account(pool, &email, "active", true).await;
        let (_, cookie) = crate::test_staff::proof_with_cookie(pool, recipient)
            .await
            .unwrap();
        let app = router();
        let pending = html(app.clone(), get(invitations, &inviter_cookie), panel_status).await;
        assert_eq!(pending.contains(&email), panel_enabled);
        let confirmation = html(app.clone(), get(path, &cookie), StatusCode::OK).await;
        let field = |name| {
            confirmation
                .split_once(&format!("name=\"{name}\" value=\""))
                .unwrap()
                .1
                .split_once('"')
                .unwrap()
                .0
        };
        let action = format!("/{lang}/staff-invitation");
        assert!(confirmation.contains(&format!("method=\"post\" action=\"{action}\"")));
        assert!(confirmation.contains(accept_label));
        let csrf = field("_csrf");
        let token = field("token");
        assert_eq!(token, key.token(id));

        let post = |origin: &str, csrf: &str, token: &str, cookie: &str| {
            Request::post(&action)
                .header(header::HOST, HOST)
                .header(header::ORIGIN, origin)
                .header("sec-fetch-site", "same-origin")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&token={token}")))
                .unwrap()
        };
        for (origin, csrf) in [
            ("https://other.example.invalid", csrf),
            (BROWSER_ORIGIN, "invalid-csrf"),
        ] {
            let response = app
                .clone()
                .oneshot(post(origin, csrf, token, &cookie))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{lang} CSRF refusal for {origin}"
            );
        }
        assert_eq!(staff::pending(pool, inviter).await.unwrap()[0].0, id);

        // A rebuilt router uses the same persisted invitation and browser session.
        let app = router();
        let response = app
            .clone()
            .oneshot(post(BROWSER_ORIGIN, csrf, token, &cookie))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{lang} acceptance");
        let success =
            String::from_utf8(to_bytes(response.into_body(), 8192).await.unwrap().to_vec())
                .unwrap();
        assert!(success.contains(accepted_label));
        let login_origin = if panel_enabled { BROWSER_ORIGIN } else { "" };
        assert!(success.contains(&format!("href=\"{login_origin}/{lang}/login\"")));
        let pending = html(app.clone(), get(invitations, &inviter_cookie), panel_status).await;
        assert!(!pending.contains(&email));
        assert!(staff::pending(pool, inviter).await.unwrap().is_empty());
        assert!(
            staff::mail(pool, &key, id, BROWSER_ORIGIN)
                .await
                .unwrap()
                .is_none()
        );

        // Acceptance revokes the old session. Replay with a fresh valid session
        // to check the consumed invitation independently of session revocation.
        let (proof, cookie) = crate::test_staff::proof_with_cookie(pool, recipient)
            .await
            .unwrap();
        let csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(proof.session_hash.as_slice())
                .fetch_one(pool)
                .await
                .unwrap();
        for (token, scenario) in [("malformed", "malformed token"), (token, "replay")] {
            let response = app
                .clone()
                .oneshot(post(BROWSER_ORIGIN, &csrf, token, &cookie))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{lang} {scenario}"
            );
        }
        let accepted: bool =
            sqlx::query_scalar("SELECT accepted_at IS NOT NULL FROM staff_invitations WHERE id=$1")
                .bind(id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(accepted);
        let roles: Vec<Uuid> =
            sqlx::query_scalar("SELECT role_id FROM account_roles WHERE account_id=$1")
                .bind(recipient)
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(roles, [support]);
        let audits: Vec<Uuid> = sqlx::query_scalar(
            "SELECT actor FROM audit_log WHERE target=$1 AND action='rbac.invitation.accepted'",
        )
        .bind(id.to_string())
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(audits, [recipient]);
    }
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
