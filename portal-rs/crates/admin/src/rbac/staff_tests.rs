use super::{Database, verified};
use crate::{
    rbac::{
        Error, MutationAuthorization,
        staff::{self, InvitationKey, InvitationMailError, InviteError, NewInvitation},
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
    for (role, permission) in [
        ("custom_role_manager", "admin.roles.manage"),
        ("custom_role_granter", "admin.roles.grant"),
    ] {
        sqlx::query(
            "WITH new_role AS (INSERT INTO roles(key) VALUES ($1) RETURNING id)
             INSERT INTO role_permissions(role_id, permission) SELECT id,$2 FROM new_role",
        )
        .bind(role)
        .bind(permission)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    for role in [
        "platform_admin",
        "custom_role_manager",
        "custom_role_granter",
    ] {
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
async fn postgres_legacy_issuance_replays_completed_submissions() {
    use crate::rbac::Authorizer;
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let pool = &db.pool;
    let issuer = account(pool, "issuer@example.invalid", "active", true).await;
    let recipient = account(pool, "recipient@example.invalid", "active", true).await;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(issuer)
        .bind(db.role("platform_admin").await)
        .execute(pool)
        .await
        .unwrap();
    let auth = MutationAuthorization::new(Arc::new(Authorizer::new(
        pool.clone(),
        PortalIdentity::configured(pool.clone()),
    )));
    let mut actor = verified(issuer);
    actor.session_proof = Some(crate::test_staff::proof(pool, issuer).await.unwrap());
    let mut other = verified(recipient);
    other.session_proof = Some(crate::test_staff::proof(pool, recipient).await.unwrap());
    let key = InvitationKey::from_secret(&"12".repeat(32)).unwrap();
    let role = db.role("support").await;
    let request_key = Uuid::now_v7();
    let input = |locale| NewInvitation {
        request_key: Some(request_key),
        email: "recipient@example.invalid",
        role,
        days: 7,
        locale,
    };

    let id = staff::create(pool, &auth, actor, &key, input("en"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        staff::create(pool, &auth, actor, &key, input("en"))
            .await
            .unwrap(),
        Some(id)
    );
    assert!(matches!(
        staff::create(pool, &auth, other, &key, input("en")).await,
        Err(InviteError::Rbac(Error::Denied))
    ));
    staff::revoke(pool, &auth, actor, id).await.unwrap();
    assert_eq!(
        staff::create(pool, &auth, actor, &key, input("pl"))
            .await
            .unwrap(),
        Some(id)
    );
    assert!(matches!(
        staff::create(
            pool,
            &auth,
            actor,
            &key,
            NewInvitation {
                days: 1,
                ..input("pl")
            },
        )
        .await,
        Err(InviteError::Duplicate)
    ));
    assert!(matches!(
        staff::create(
            pool,
            &auth,
            actor,
            &key,
            NewInvitation {
                request_key: Some(Uuid::nil()),
                ..input("en")
            },
        )
        .await,
        Err(InviteError::Rbac(Error::InvalidInput))
    ));

    let dispose = |account_id| async move {
        sqlx::query("UPDATE accounts SET email=$2,status='closed' WHERE id=$1")
            .bind(account_id)
            .bind(format!("{account_id}@closed.invalid"))
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at)
             VALUES($1,now()-interval '60 days',now()-interval '32 days',now()-interval '31 days')",
        )
        .bind(account_id)
        .execute(pool)
        .await
        .unwrap();
        oteryn_identity::termination::retention::Retention(pool.clone())
            .run(10)
            .await
            .unwrap();
    };
    // The invitation predates the finalized closure used by the disposal sweep.
    sqlx::query(
        "UPDATE staff_invitations SET created_at=created_at-interval '1000 hours',
                                      expires_at=expires_at-interval '1000 hours' WHERE id=$1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    dispose(recipient).await;
    assert_eq!(
        staff::create(pool, &auth, actor, &key, input("pl"))
            .await
            .unwrap(),
        None
    );
    let state: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM staff_invitations WHERE inviter=$1),
                (SELECT count(*) FROM outbox WHERE kind='email.staff_invitation'),
                (SELECT count(*) FROM audit_log WHERE actor=$1 AND action='rbac.invitation.created')",
    )
    .bind(issuer)
    .fetch_one(pool)
    .await
    .unwrap();
    // Disposal also erases the legacy invitation's mail job (migration
    // 20261220160000), and the replay enqueues no new one.
    assert_eq!(state, (0, 0, 1));
    assert!(
        staff::mail(pool, &key, id, "https://portal.example.invalid")
            .await
            .unwrap()
            .is_none()
    );
    dispose(issuer).await;
    let receipts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM staff_create_receipts WHERE operation='staff_invitation' AND actor=$1",
    )
    .bind(issuer)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(receipts, 0);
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
        request_key: None,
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
    let replay = staff::create(
        pool,
        &auth,
        actor,
        &key,
        input("recipient@example.invalid", support, 7),
    )
    .await
    .unwrap();
    assert_eq!(replay, Some(id));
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
    let origin = "https://portal.example.invalid";
    let worker_key = InvitationKey::from_secret(&"34".repeat(32)).unwrap();
    assert!(
        matches!(
            staff::mail(pool, &worker_key, id, origin).await,
            Err(InvitationMailError::KeyMismatch)
        ),
        "a live invitation with a mismatched worker key must fail delivery"
    );
    let message = staff::mail(pool, &key, id, origin).await.unwrap().unwrap();
    assert_eq!(message.recipient, "recipient@example.invalid");
    assert!(message.body.ends_with(&token));
    let wrong_key = InvitationKey::from_secret(&"34".repeat(32)).unwrap();
    assert!(matches!(
        staff::mail(pool, &wrong_key, id, "https://portal.example.invalid").await,
        Err(staff::InvitationMailError::KeyMismatch)
    ));
    assert!(
        staff::mail(pool, &worker_key, Uuid::now_v7(), origin)
            .await
            .unwrap()
            .is_none()
    );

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

    // An outstanding invitation cannot grant a role that became protected.
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.grant')")
        .bind(support)
        .execute(pool)
        .await
        .unwrap();
    assert!(
        !staff::delegable_roles(pool, admin)
            .await
            .unwrap()
            .iter()
            .any(|(role, _)| *role == support)
    );
    assert!(matches!(
        staff::create(
            pool,
            &auth,
            actor,
            &key,
            input("foreign@example.invalid", support, 1)
        )
        .await,
        Err(InviteError::Rbac(Error::Denied))
    ));
    assert!(matches!(
        staff::accept(pool, recipient, &proof.session_hash, &token).await,
        Err(InviteError::Unavailable)
    ));
    let (consumed, assigned): (bool, bool) = sqlx::query_as(
        "SELECT accepted_at IS NOT NULL,
                 EXISTS(SELECT FROM account_roles WHERE account_id=$2 AND role_id=$3)
         FROM staff_invitations WHERE id=$1",
    )
    .bind(id)
    .bind(recipient)
    .bind(support)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((consumed, assigned), (false, false));
    sqlx::query("DELETE FROM role_permissions WHERE role_id=$1 AND permission='admin.roles.grant'")
        .bind(support)
        .execute(pool)
        .await
        .unwrap();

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
        staff::mail(pool, &wrong_key, revoked, "https://portal.example.invalid")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        staff::mail(pool, &key, revoked, "https://portal.example.invalid")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        staff::mail(pool, &worker_key, revoked, origin)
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
    assert!(
        staff::mail(pool, &worker_key, expired, origin)
            .await
            .unwrap()
            .is_none()
    );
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
    let foreign_invites = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM staff_invitations WHERE email='foreign@example.invalid'",
        )
        .fetch_one(pool)
    };
    let foreign_before = foreign_invites().await.unwrap();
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
    // The rolling issuance denial reaches the rate-limit inventory once per hour.
    let denials: Vec<(i64, Option<i64>, bool)> = sqlx::query_as(
        "SELECT count, limit_threshold, denied FROM web_rate_limits
         WHERE limiter_name='staff-invitation-issuance' AND key_hash=sha256(uuid_send($1))",
    )
    .bind(admin)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(denials, [(51, Some(50), true)]);
    // The denied request leaves no invitation behind.
    assert_eq!(foreign_invites().await.unwrap(), foreign_before);

    let (first, second) = tokio::join!(
        staff::accept(pool, recipient, &proof.session_hash, &token),
        staff::accept(pool, recipient, &proof.session_hash, &token),
    );
    assert!(matches!(
        (first, second),
        (Ok(()), Err(InviteError::Unavailable)) | (Err(InviteError::Unavailable), Ok(()))
    ));
    assert!(
        staff::mail(pool, &worker_key, id, origin)
            .await
            .unwrap()
            .is_none()
    );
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
async fn staff_invitation_respects_login_for_anonymous_mfa_and_accepted_views()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        Extension,
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use oteryn_web::{
        ratelimit::RateLimiter, register::OnboardingAvailability, session::COOKIE_NAME,
    };
    use tower::ServiceExt;

    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let inviter = account(pool, "staff-inviter@example.invalid", "active", true).await;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(inviter).execute(pool).await?;
    let app = |login, signup| {
        Ok::<_, Box<dyn std::error::Error>>(
            crate::web::invitation_acceptance_router(
                pool.clone(),
                crate::web::PanelConfig {
                    admin_panel: true,
                    host: "staff.example.test".into(),
                },
            )
            .layer(Extension(RateLimiter::new(pool.clone())))
            .layer(Extension(ConnectInfo(std::net::SocketAddr::from((
                [192, 0, 2, 57],
                1234,
            )))))
            .layer(Extension(OnboardingAvailability {
                login,
                verification_delivery: signup,
            })),
        )
    };
    for (lang, login) in [("en", true), ("pl", false)] {
        let email = format!("staff-{lang}@example.invalid");
        let recipient = account(pool, &email, "active", true).await;
        let bearer = format!("{:064x}", recipient.as_u128());
        let cookie = format!("{COOKIE_NAME}={bearer}");
        let csrf = "a".repeat(64);
        let token = InvitationKey::from_secret(&"12".repeat(32))
            .unwrap()
            .token(Uuid::now_v7());
        sqlx::query(
            "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,expires_at)
             SELECT $1,$2,id,$3,sha256(convert_to($4,'UTF8')),now()+interval '1 day'
             FROM roles WHERE key='support'",
        )
        .bind(inviter)
        .bind(&email)
        .bind(lang)
        .bind(&token)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                      user_agent_summary,csrf_token,authorization_generation)
             SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour','fixture',$2,
                    native_security_generation FROM accounts WHERE id=$3",
        )
        .bind(oteryn_identity::verify::token_hash(&bearer))
        .bind(&csrf)
        .bind(recipient)
        .execute(pool)
        .await?;
        let path = format!("/{lang}/staff-invitation");
        let link = format!("{path}?token={token}");
        for (login, signup) in [(false, false), (true, false), (true, true)] {
            let response = app(login, signup)?
                .oneshot(Request::get(&link).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
            assert_eq!(html.contains(&format!("href=\"/{lang}/login\"")), login);
            assert_eq!(html.contains(&format!("href=\"/{lang}/register\"")), signup);
            assert_eq!(
                html.contains(&crate::web::text(lang, "invite-login-paused")),
                !login
            );
        }
        let app = app(login, login)?;
        let invalid = app
            .clone()
            .oneshot(Request::get(format!("{path}?token=bad")).body(Body::empty())?)
            .await?;
        assert_eq!(invalid.status(), StatusCode::NOT_FOUND);
        let response = app
            .clone()
            .oneshot(
                Request::get(&link)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let html = String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
        assert_eq!(html.contains(&format!("href=\"/{lang}/mfa\"")), login);
        assert_eq!(
            html.contains(&crate::web::text(lang, "invite-mfa-paused")),
            !login
        );
        crate::test_staff::proof(pool, recipient).await?;
        // Enrollment advances the generation. The browser signs in again
        // before submitting the acceptance form.
        let bearer = format!("{:064x}", Uuid::now_v7().as_u128());
        let cookie = format!("{COOKIE_NAME}={bearer}");
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                      user_agent_summary,csrf_token,authorization_generation)
             SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour','fixture',$2,
                    native_security_generation FROM accounts WHERE id=$3",
        )
        .bind(oteryn_identity::verify::token_hash(&bearer))
        .bind(&csrf)
        .bind(recipient)
        .execute(pool)
        .await?;

        let post = |csrf| {
            Request::post(&path)
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&token={token}")))
        };
        let rejected = app.clone().oneshot(post("bad")?).await?;
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
        let assigned = || {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM account_roles WHERE account_id=$1)",
            )
            .bind(recipient)
            .fetch_one(pool)
        };
        assert!(!assigned().await?);

        let accepted = app.clone().oneshot(post(&csrf)?).await?;
        assert_eq!(accepted.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(accepted.into_body(), 32768).await?.to_vec())?;
        assert_eq!(html.contains(&format!("/{lang}/login\"")), login);
        assert_eq!(
            html.contains(&crate::web::text(lang, "invite-accepted-paused")),
            !login
        );
        assert!(assigned().await?);
        assert_ne!(app.oneshot(post(&csrf)?).await?.status(), StatusCode::OK);
        let accepts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='rbac.invitation.accepted'",
        )
        .bind(recipient)
        .fetch_one(pool)
        .await?;
        assert_eq!(accepts, 1);
    }
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn staff_disposal_and_legacy_erasure_follow_the_accepting_account() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let pool = &db.pool;
    let issuer = account(pool, "disposal-issuer@example.invalid", "active", true).await;
    let mailbox = "reassigned-staff@example.invalid";
    let previous = account(pool, mailbox, "active", true).await;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(issuer)
        .bind(db.role("platform_admin").await)
        .execute(pool)
        .await
        .unwrap();
    let auth = MutationAuthorization::new(Arc::new(crate::rbac::Authorizer::new(
        pool.clone(),
        PortalIdentity::configured(pool.clone()),
    )));
    let mut actor = verified(issuer);
    actor.session_proof = Some(crate::test_staff::proof(pool, issuer).await.unwrap());
    let key = InvitationKey::from_secret(&"12".repeat(32)).unwrap();
    let support = db.role("support").await;
    let issue = |locale, role| {
        staff::create(
            pool,
            &auth,
            actor,
            &key,
            NewInvitation {
                request_key: None,
                email: mailbox,
                role,
                days: 1,
                locale,
            },
        )
    };
    let old = issue("pl", support).await.unwrap().unwrap();
    let previous_proof = crate::test_staff::proof(pool, previous).await.unwrap();
    staff::accept(
        pool,
        previous,
        &previous_proof.session_hash,
        &key.token(old),
    )
    .await
    .unwrap();
    assert!(matches!(
        staff::accept(
            pool,
            previous,
            &previous_proof.session_hash,
            &key.token(old)
        )
        .await,
        Err(InviteError::Unavailable)
    ));
    let shared = issue("en", support).await.unwrap().unwrap();
    sqlx::query("UPDATE accounts SET email='previous-staff@example.invalid' WHERE id=$1")
        .bind(previous)
        .execute(pool)
        .await
        .unwrap();
    let current = account(pool, mailbox, "active", true).await;
    let current_proof = crate::test_staff::proof(pool, current).await.unwrap();
    assert!(matches!(
        staff::accept(pool, current, &current_proof.session_hash, &key.token(old)).await,
        Err(InviteError::Unavailable)
    ));
    staff::accept(
        pool,
        current,
        &current_proof.session_hash,
        &key.token(shared),
    )
    .await
    .unwrap();
    let current_proof = crate::test_staff::proof(pool, current).await.unwrap();
    let bound = issue("en", support).await.unwrap().unwrap();
    staff::accept(
        pool,
        current,
        &current_proof.session_hash,
        &key.token(bound),
    )
    .await
    .unwrap();
    let pending = issue("pl", db.role("content_editor").await)
        .await
        .unwrap()
        .unwrap();

    sqlx::query("UPDATE staff_invitations SET created_at=now()-interval '32 days',expires_at=now()-interval '31 days' WHERE id=ANY($1)")
        .bind(vec![old, shared, bound, pending]).execute(pool).await.unwrap();
    let close = |account| {
        sqlx::query_scalar::<_, Uuid>(
            "WITH closed AS (
                 UPDATE accounts SET status='closed',password_hash='!closed',
                     email='terminated+' || id::text,email_verified_at=NULL
                 WHERE id=$1 RETURNING id
             )
             INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at,disposal_addresses)
             SELECT id,now()-interval '60 days',now()-interval '31 days',now()-interval '31 days',
                    ARRAY[sha256(convert_to($2,'UTF8'))] FROM closed RETURNING id",
        )
        .bind(account)
        .bind(mailbox)
    };
    let closure = close(current).fetch_one(pool).await.unwrap();
    use oteryn_db::outbox::Cleanup;
    oteryn_identity::termination::retention::Retention(pool.clone())
        .clean()
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT platform_erase_legacy_invitations($1,$2,$3)")
        .bind(closure)
        .bind(Vec::<Uuid>::new())
        .bind(vec![old, shared])
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let rows: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM staff_invitations ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(rows, [old, shared]);
    let closure = close(previous).fetch_one(pool).await.unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)")
            .bind(closure)
            .fetch_one(pool)
            .await
            .unwrap()
    );
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)")
            .bind(closure)
            .fetch_one(pool)
            .await
            .unwrap()
    );
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT NOT EXISTS(SELECT FROM staff_invitations)
           AND (SELECT count(*) FROM audit_log WHERE action='rbac.invitation.accepted') = 3",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_role_invitation_recovers_only_live_unwitnessed_mail()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_db::outbox;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let issuer = account(pool, "issuer@example.invalid", "active", true).await;
    let role = db.role("support").await;
    let key = InvitationKey::from_secret(&"12".repeat(32)).ok_or("test signing key")?;
    let wrong = InvitationKey::from_secret(&"34".repeat(32)).ok_or("test signing key")?;
    let mut jobs = Vec::new();
    for (email, closed, bad_payload, sent) in [
        ("live@example.invalid", false, false, false),
        ("closed@example.invalid", true, false, false),
        ("bad-payload@example.invalid", false, true, false),
        ("sent@example.invalid", false, false, true),
    ] {
        let id = Uuid::now_v7();
        let mut tx = pool.begin().await?;
        sqlx::query(
            "INSERT INTO staff_invitations(id,inviter,email,role_id,locale,token_hash,expires_at,revoked_at)
             VALUES($1,$2,$3,$4,'en',$5,now()+interval '1 day',CASE WHEN $6 THEN now() END)",
        )
        .bind(id)
        .bind(issuer)
        .bind(email)
        .bind(role)
        .bind(oteryn_identity::verify::token_hash(&key.token(id)))
        .bind(closed)
        .execute(&mut *tx)
        .await?;
        let payload_id = if bad_payload { Uuid::now_v7() } else { id };
        let job = outbox::enqueue(
            &mut tx,
            staff::MAIL_JOB,
            &serde_json::json!({"invitation": payload_id}).to_string(),
            &id.to_string(),
            time::OffsetDateTime::now_utc(),
            1,
        )
        .await?;
        sqlx::query(
            "UPDATE outbox SET state='done',attempts=1,
                mail_delivery_attempt=CASE WHEN $2 THEN 1 END
             WHERE id=$1",
        )
        .bind(job)
        .bind(sent)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        jobs.push(job);
    }

    assert_eq!(staff::recover_mail(pool, &wrong).await?, 0);
    assert_eq!(staff::recover_mail(pool, &key).await?, 1);
    assert_eq!(staff::recover_mail(pool, &key).await?, 0);
    let claims = outbox::claim(pool, 4, 60).await?;
    assert_eq!(claims.len(), 1);
    assert_eq!((claims[0].id, claims[0].attempts), (jobs[0], 2));
    assert!(outbox::start_invitation_delivery(pool, &claims[0]).await?);
    assert!(outbox::finish(pool, &claims[0], None, false).await?);
    assert_eq!(staff::recover_mail(pool, &key).await?, 0);
    db.close().await;
    Ok(())
}
