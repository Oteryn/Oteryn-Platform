#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use tower::ServiceExt;
#[derive(Clone)]
struct Identity(Option<StaffIdentity>);
impl StaffSession for Identity {
    async fn resolve(&self, _: &BrowserSession) -> Option<StaffIdentity> {
        self.0
    }
}
impl AccountStateReader for Identity {
    // Synthetic session authority for this fixture; production denies missing proofs.
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: oteryn_admin::rbac::CheckContext,
    ) -> std::result::Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        if let Some(proof) = context.session_proof {
            oteryn_admin::rbac::durable_session_in(connection, context.account, proof).await
        } else {
            Ok(!context.require_staff_mfa || context.mfa_verified)
        }
    }

    async fn state(&self, _: Uuid) -> Result<AccountState, AccountStateUnavailable> {
        Ok(AccountState::Active)
    }
}
fn app(pool: PgPool, identity: Option<StaffIdentity>, enabled: bool) -> Router {
    router(
        pool,
        PanelConfig {
            admin_panel: enabled,
            host: "Staff.Test".into(),
        },
        Identity(identity),
        Identity(identity),
    )
}
/// A feature route wrapped in the panel guard, requiring `ManageRoles`.
fn feature(pool: PgPool, identity: Option<StaffIdentity>, enabled: bool) -> Router {
    guarded(
        Router::new().route(
            "/admin/feature",
            get(|| async { "feature" }).post(|| async { "feature" }),
        ),
        pool,
        PanelConfig {
            admin_panel: enabled,
            host: "Staff.Test".into(),
        },
        Identity(identity),
        Identity(identity),
        Permission::ManageRoles,
    )
}
async fn request(app: Router, path: &str, host: &str) -> Response {
    app.oneshot(
        Request::get(path)
            .header("host", host)
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn legacy_invitation_redemption_requires_panel_and_csrf() {
    use axum::extract::ConnectInfo;
    use oteryn_identity::verify::token_hash;
    use oteryn_web::{ratelimit::RateLimiter, session::COOKIE_NAME};
    use std::net::SocketAddr;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = crate::rbac::tests::Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let pool = &db.pool;
    let inviter: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
         VALUES ('inviter@example.test','fixture','en','active',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let recipient: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
         VALUES ('recipient@example.test','fixture','en','active',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='platform_admin'",
    )
    .bind(inviter)
    .execute(pool)
    .await
    .unwrap();
    crate::test_staff::proof(pool, recipient).await.unwrap();
    let bearer = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                  user_agent_summary,csrf_token,authorization_generation)
         SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour','invite-fixture',$2,
                native_security_generation FROM accounts WHERE id=$3",
    )
    .bind(token_hash(&bearer))
    .bind(&csrf)
    .bind(recipient)
    .execute(pool)
    .await
    .unwrap();
    let token = "c".repeat(86);
    let invitation: Uuid = sqlx::query_scalar(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,expires_at)
         SELECT $1,'recipient@example.test',id,'en',$2,now()+interval '1 hour'
           FROM roles WHERE key='support' RETURNING id",
    )
    .bind(inviter)
    .bind(token_hash(&token))
    .fetch_one(pool)
    .await
    .unwrap();

    for (enabled, method, lang, csrf_header, expected) in [
        (false, "GET", "en", true, StatusCode::NOT_FOUND),
        (false, "POST", "pl", true, StatusCode::NOT_FOUND),
        (true, "GET", "pl", true, StatusCode::OK),
        (true, "POST", "en", false, StatusCode::FORBIDDEN),
        (true, "POST", "en", true, StatusCode::OK),
    ] {
        let app = invitations::acceptance_router(pool.clone(), enabled)
            .layer(Extension(RateLimiter::new(pool.clone())));
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/{lang}/staff-invitation?token={token}"))
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 9000))))
            .header(header::COOKIE, format!("{COOKIE_NAME}={bearer}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if csrf_header {
            request = request.header("x-csrf-token", &csrf);
        }
        let response = app
            .oneshot(request.body(Body::from(format!("token={token}"))).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{enabled} {method} {lang}");
        let accepted: bool =
            sqlx::query_scalar("SELECT accepted_at IS NOT NULL FROM staff_invitations WHERE id=$1")
                .bind(invitation)
                .fetch_one(pool)
                .await
                .unwrap();
        let granted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM account_roles ar JOIN roles r ON r.id=ar.role_id
                           WHERE ar.account_id=$1 AND r.key='support')",
        )
        .bind(recipient)
        .fetch_one(pool)
        .await
        .unwrap();
        let should_grant = enabled && method == "POST" && csrf_header;
        assert_eq!((accepted, granted), (should_grant, should_grant));
    }
    db.close().await;
}

#[tokio::test]
async fn panel_role_revocation_invalidates_earlier_staff_invitations() {
    use crate::rbac::{MutationAuthorization, staff};
    use axum::{Extension, extract::ConnectInfo};
    use oteryn_identity::{export, verify::token_hash};
    use oteryn_web::{ratelimit::RateLimiter, session::COOKIE_NAME};
    use std::net::SocketAddr;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = crate::rbac::tests::Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let pool = &db.pool;
    let email = "recipient@example.test";
    let manager: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
         VALUES ('manager@example.test','fixture','en','active',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let recipient: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
         VALUES ($1,'fixture','pl','active',now()) RETURNING id",
    )
    .bind(email)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(manager)
        .execute(pool)
        .await
        .unwrap();
    let support: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='support'")
        .fetch_one(pool)
        .await
        .unwrap();
    let moderator: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='moderator'")
        .fetch_one(pool)
        .await
        .unwrap();

    let secret = "12".repeat(32);
    let key = crate::rbac::tests::invitation_key(&secret);
    let identity = PortalIdentity::configured_from(pool.clone(), &|setting| {
        (setting == "OTERYN_MFA_KEY").then(|| secret.clone())
    });
    let authorizer = Arc::new(Authorizer::new(pool.clone(), identity.clone()));
    let auth = MutationAuthorization::new(authorizer.clone());
    let mut actor = CheckContext::new(manager);
    actor.mfa_verified = true;
    actor.session_proof = Some(crate::test_staff::proof(pool, manager).await.unwrap());
    let issue = |email, role| {
        staff::create(
            pool,
            &auth,
            actor,
            &key,
            staff::NewInvitation {
                email,
                role,
                days: 7,
                locale: "en",
            },
        )
    };
    let old = issue(email, support).await.unwrap();
    let other_role = issue(email, moderator).await.unwrap();
    let other_email = issue("other@example.test", support).await.unwrap();
    sqlx::query("UPDATE staff_invitations SET created_at=created_at-interval '2 days', expires_at=expires_at-interval '2 days' WHERE id=$1")
        .bind(old).execute(pool).await.unwrap();

    let origin = "https://portal.example.test";
    let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(pool)
        .await
        .unwrap();
    let worker_options = pool
        .connect_options()
        .as_ref()
        .clone()
        .options([("search_path", schema)]);
    let worker_pool = PgPoolOptions::new()
        .connect_with(worker_options.clone())
        .await
        .unwrap();
    let worker_key = crate::rbac::tests::invitation_key(&secret);
    let mail = staff::mail(&worker_pool, &worker_key, old, origin)
        .await
        .unwrap()
        .unwrap();
    let old_token = mail.body.rsplit_once("?token=").unwrap().1;
    worker_pool.close().await;
    let staff_app = |enabled| {
        router(
            pool.clone(),
            PanelConfig {
                admin_panel: enabled,
                host: "staff.test".into(),
            },
            identity.clone(),
            identity.clone(),
        )
    };
    let csrf = "b".repeat(64);
    let manager_bearer = "a".repeat(64);
    let recipient_bearer = "c".repeat(64);
    invitation_browser_fixture(pool, manager, &manager_bearer, &csrf).await;
    let roles = |enabled, action, with_csrf| {
        staff_app(enabled).oneshot(
            Request::post("/admin/roles")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header(header::COOKIE, format!("{COOKIE_NAME}={manager_bearer}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(
                    "x-csrf-token",
                    if with_csrf { csrf.as_str() } else { "bad" },
                )
                .body(Body::from(format!(
                    "action={action}&account={recipient}&role={support}"
                )))
                .unwrap(),
        )
    };
    let pending_html = |lang| {
        staff_app(true).oneshot(
            Request::get(invitations::PATH)
                .header("host", "staff.test")
                .header(header::ACCEPT_LANGUAGE, lang)
                .header(header::COOKIE, format!("{COOKIE_NAME}={manager_bearer}"))
                .body(Body::empty())
                .unwrap(),
        )
    };
    let redemption = |lang, method, token: &str| {
        invitations::acceptance_router(pool.clone(), true)
            .layer(Extension(RateLimiter::new(pool.clone())))
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("/{lang}/staff-invitation?token={token}"))
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 9000))))
                    .header(header::COOKIE, format!("{COOKIE_NAME}={recipient_bearer}"))
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header("x-csrf-token", &csrf)
                    .body(Body::from(format!("token={token}")))
                    .unwrap(),
            )
    };

    assert_eq!(
        roles(true, "grant", true).await.unwrap().status(),
        StatusCode::SEE_OTHER
    );
    invitation_browser_fixture(pool, recipient, &recipient_bearer, &csrf).await;
    for path in ["/admin/roles", invitations::PATH] {
        let disabled = request(staff_app(false), path, "staff.test").await;
        assert_eq!(disabled.status(), StatusCode::NOT_FOUND);
        let body = to_bytes(disabled.into_body(), 1024).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains(invitations::PATH));
    }
    assert_eq!(
        roles(false, "revoke", true).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        roles(true, "revoke", false).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        redemption("pl", "GET", old_token).await.unwrap().status(),
        StatusCode::OK
    );
    let before = pending_html("pl").await.unwrap();
    assert_eq!(before.status(), StatusCode::OK);
    let body = to_bytes(before.into_body(), 16384).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains(&format!("/{old}/revoke")));

    assert_eq!(
        roles(true, "revoke", true).await.unwrap().status(),
        StatusCode::SEE_OTHER
    );
    let (assigned, revoked, accepted, sessions): (bool, bool, bool, i64) = sqlx::query_as(
        "SELECT EXISTS (SELECT FROM account_roles WHERE account_id=$1 AND role_id=$2),
                revoked_at IS NOT NULL, accepted_at IS NOT NULL,
                (SELECT count(*) FROM web_sessions WHERE account_id=$1)
         FROM staff_invitations WHERE id=$3",
    )
    .bind(recipient)
    .bind(support)
    .bind(old)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        (assigned, revoked, accepted, sessions),
        (false, true, false, 0)
    );

    // Each request builds a new router. The worker reconstructs its key from
    // configuration and resolves delivery from the persisted invitation state.
    invitation_browser_fixture(pool, recipient, &recipient_bearer, &csrf).await;
    let worker_pool = PgPoolOptions::new()
        .connect_with(worker_options)
        .await
        .unwrap();
    let worker_key = crate::rbac::tests::invitation_key(&secret);
    for lang in ["pl", "en"] {
        let list = pending_html(lang).await.unwrap();
        assert_eq!(list.status(), StatusCode::OK);
        let body = to_bytes(list.into_body(), 16384).await.unwrap();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains(&format!("<html lang=\"{lang}\">")));
        assert!(!html.contains(&format!("/{old}/revoke")));
        for id in [other_role, other_email] {
            assert!(html.contains(&format!("/{id}/revoke")));
        }
        for method in ["GET", "POST"] {
            let result = redemption(lang, method, old_token).await.unwrap();
            assert_eq!(result.status(), StatusCode::NOT_FOUND);
            let body = to_bytes(result.into_body(), 16384).await.unwrap();
            let html = String::from_utf8_lossy(&body);
            assert!(html.contains(&text(lang, "invite-unavailable")));
            assert!(!html.contains("<form"));
        }
        assert!(
            staff::mail(&worker_pool, &worker_key, old, origin)
                .await
                .unwrap()
                .is_none()
        );
    }
    let (memberships, revocations, old_acceptances): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM account_roles WHERE account_id=$1 AND role_id=$2),
                count(*) FILTER (WHERE action='rbac.role.revoked' AND target=$1::uuid::text),
                count(*) FILTER (WHERE action='rbac.invitation.accepted' AND target=$3)
         FROM audit_log",
    )
    .bind(recipient)
    .bind(support)
    .bind(old.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((memberships, revocations, old_acceptances), (0, 1, 0));

    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE id_hash=$1")
        .bind(token_hash(&manager_bearer))
        .execute(pool)
        .await
        .unwrap();
    let body = export::stream_download(
        pool,
        &export::ExportConfig { enabled: true },
        &manager_bearer,
    )
    .await
    .unwrap();
    let document: serde_json::Value =
        serde_json::from_slice(&to_bytes(body, 256 * 1024).await.unwrap()).unwrap();
    let exported = document["staff_invitations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == old.to_string())
        .unwrap();
    assert!(exported["revoked_at"].is_string());
    assert!(exported["accepted_at"].is_null());

    let fresh = issue(email, support).await.unwrap();
    assert_eq!(
        roles(true, "revoke", true).await.unwrap().status(),
        StatusCode::SEE_OTHER
    );
    let mail = staff::mail(&worker_pool, &worker_key, fresh, origin)
        .await
        .unwrap()
        .unwrap();
    let fresh_token = mail.body.rsplit_once("?token=").unwrap().1;
    assert_eq!(
        redemption("en", "POST", fresh_token)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let granted: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM account_roles WHERE account_id=$1 AND role_id=$2)",
    )
    .bind(recipient)
    .bind(support)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(granted);

    let pending = issue(email, support).await.unwrap();
    authorizer
        .change(
            actor,
            Uuid::now_v7(),
            Change::Revoke {
                account: recipient,
                role: support,
            },
        )
        .await
        .unwrap();
    assert!(
        staff::mail(&worker_pool, &worker_key, pending, origin)
            .await
            .unwrap()
            .is_none()
    );
    let accepted: bool = sqlx::query_scalar(
        "SELECT accepted_at IS NOT NULL AND revoked_at IS NULL FROM staff_invitations WHERE id=$1",
    )
    .bind(fresh)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(accepted);
    worker_pool.close().await;
    db.close().await;
}

async fn invitation_browser_fixture(pool: &PgPool, account: Uuid, bearer: &str, csrf: &str) {
    use oteryn_identity::verify::token_hash;
    use oteryn_web::session::COOKIE_NAME;

    sqlx::query(
        "INSERT INTO web_sessions(id_hash,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token)
         VALUES ($1,now()+interval '1 hour',now()+interval '1 hour','invite-fixture',$2)",
    )
    .bind(token_hash(bearer))
    .bind(csrf)
    .execute(pool)
    .await
    .unwrap();
    crate::test_staff::browser(pool, account, &format!("{COOKIE_NAME}={bearer}"))
        .await
        .unwrap();
}

#[tokio::test]
async fn native_login_status_requires_staff_sign_in() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost:1/unreachable")
        .unwrap();
    let response = request(app(pool, None, true), "/admin/native-login", "staff.test").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/login?next=%2Fadmin%2Fnative-login"
    );
}
#[tokio::test]
async fn host_flag_session_and_mfa_boundaries() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    assert_eq!(
        request(app(pool.clone(), None, true), "/admin", "wrong.test")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        request(app(pool.clone(), None, false), "/admin", "staff.test")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    for (host, enabled) in [("wrong.test", true), ("staff.test", false)] {
        assert_eq!(
            request(feature(pool.clone(), None, enabled), "/admin/feature", host)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let response = request(
        feature(pool.clone(), None, true),
        "/admin/feature",
        "staff.test",
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let response = request(
        app(pool.clone(), None, true).layer(Extension(AccountReadStatus { configured: true })),
        "/admin",
        "staff.test",
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/login?next=%2Fadmin");
    let response = request(
        app(
            pool,
            Some(StaffIdentity {
                account: Uuid::now_v7(),
                mfa_satisfied: false,
            }),
            true,
        ),
        "/admin",
        "staff.test",
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = String::from_utf8(
        to_bytes(response.into_body(), 10000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("wieloskładnikowe"));
}
#[tokio::test]
async fn client_build_qualification_uses_the_staff_session() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    let response = request(app(pool, None, true), "/admin/client-build", "staff.test").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/login?next=%2Fadmin%2Fclient-build"
    );
}

#[test]
fn staff_return_path_stays_inside_admin_after_url_normalization() {
    for target in [
        "/admin",
        "/admin/roles?view=active",
        "/admin/items/caf%C3%A9",
    ] {
        assert_eq!(admin_return_path(target), Some(target));
    }
    for target in [
        "/en/",
        "/administrator",
        "admin",
        "https://staff.example.test/admin",
        "//outside.example.test/admin",
        "/admin/../en/",
        "/admin/.%2e/en/",
        "/admin/%252e%252e/en/",
        "/admin/..%2fen/",
        "/admin/%5c/en/",
        r"/admin/..\en/",
        "/admin#fragment",
        "/admin/ bad",
    ] {
        assert_eq!(admin_return_path(target), None, "{target}");
    }
}

#[test]
fn localized_responsive_labelled_template() {
    for lang in ["pl", "en"] {
        let mut page = Page {
            lang,
            title: text(lang, "title"),
            roles_label: text(lang, "roles"),
            reports_label: text(lang, "reports"),
            world_catalog_link: Some((
                text(lang, "downloads-catalog"),
                text(lang, "world-catalog"),
            )),
            moderate_reports: true,
            mail_link: None,
            client_build_link: Some(text(lang, "build-title")),
            world_daily_link: Some(text(lang, "world-daily")),
            character_cases_link: Some(text(lang, "character-case-title")),
            projections_link: None,
            operations_link: Some(text(lang, "ops-title")),
            native_login_link: None,
            pages_link: Some(text(lang, "pages-link")),
            account_reads: Some(AccountReadStatus {
                configured: lang == "en",
            }),
            optional_consents: lang == "pl",
            closure_link: Some(text(lang, "account-closure-status")),
            incidents_link: Some(text(lang, "incident-title")),
            operational_mail_link: Some(text(lang, "operational-mail-title")),
            players_label: text(lang, "players"),
            players: true,
            registration_policy_label: Some(text(lang, "registration-title")),
            errors_label: None,
            system_label: None,
            db_console_link: Some((
                "https://db.example.test/".into(),
                text(lang, "db-console-link"),
            )),
            status_label: Some(crate::status::text(lang, "staff-title")),
            charts_label: crate::charts::nav_label(lang),
            can_view_charts: true,
            newsletter_label: None,
            forum_label: Some(text(lang, "forum")),
            editorial_links: vec![("/admin/news", text(lang, "cms-news"))],
            section_links: Vec::new(),
            privileged_grants: None,
            grant_viewer: Uuid::nil(),
            next_grant: None,
            enforcement_link: Some("Enforcement".into()),
            audit_link: Some(text(lang, "audit-link")),
            downloads_link: None,
            audit_evidence_link: Some(text(lang, "audit-evidence-title")),
            account_label: text(lang, "account"),
            role_label: text(lang, "role"),
            grant: text(lang, "grant"),
            revoke: text(lang, "revoke"),
            csrf: "token".into(),
            roles: vec![(Uuid::now_v7(), "<unsafe>".into())],
            manage: true,
            next: None,
            invitations_label: None,
            hireling_status: None,
            translations: messages(lang).unwrap(),
        };
        let html = page.render().unwrap();
        assert!(html.contains("width=device-width"));
        assert!(html.contains("op-input"));
        assert!(html.contains("href=\"/admin/operational-mail\""));
        assert!(html.contains("href=\"/admin/moderation/reports\""));
        assert!(html.contains(&format!("href=\"/admin/console/audit?lang={lang}\"")));
        assert!(html.contains(if lang == "pl" {
            "Moderacja zgłoszeń"
        } else {
            "Report moderation"
        }));
        assert!(html.contains("href=\"/admin/players\""));
        assert!(html.contains(&format!(r#"href="/admin/status?lang={lang}""#)));
        assert!(html.contains(&format!("href=\"/admin/today?lang={lang}\"")));
        assert!(html.contains(&text(lang, "world-daily")));
        assert!(html.contains("href=\"/admin/character-cases\""));
        assert!(html.contains(&text(lang, "character-case-title")));
        assert!(html.contains("href=\"/admin/world-operations\""));
        assert!(html.contains("href=\"/admin/world\""));
        assert_eq!(html.matches("href=\"/admin/world\"").count(), 1);
        assert!(html.contains(&text(lang, "downloads-catalog")));
        assert!(html.contains(if lang == "pl" {
            "Katalog świata"
        } else {
            "World catalog"
        }));
        assert!(html.contains("href=\"/admin/audit-evidence\""));
        assert!(html.contains(
            r#"href="https://db.example.test/" target="_blank" rel="noopener noreferrer""#
        ));
        assert!(html.contains(if lang == "pl" {
            "Baza danych"
        } else {
            "Database"
        }));
        assert!(html.contains(if lang == "pl" {
            "href=\"/admin/pages\">Strony"
        } else {
            "href=\"/admin/pages\">Pages"
        }));
        for key in [
            "account-read-status-heading",
            "account-read-journal-pending",
            "account-read-coins-off",
            if lang == "en" {
                "account-read-configured"
            } else {
                "account-read-unconfigured"
            },
            if lang == "pl" {
                "account-read-consents-enabled"
            } else {
                "account-read-consents-disabled"
            },
        ] {
            let value = text(lang, key);
            assert!(!value.is_empty());
            assert!(html.contains(&value));
        }
        assert!(html.contains("href=\"/admin/account-closure\""));
        assert!(html.contains(if lang == "pl" {
            "Stan zamknięcia konta"
        } else {
            "Account closure status"
        }));
        assert!(html.contains("for=\"account\""));
        assert!(html.contains("for=\"role\""));
        assert!(html.contains(&format!("/admin/forum?lang={lang}")));
        assert!(html.contains(&format!(r#"href="/admin/referrals?lang={lang}""#)));
        assert!(html.contains(&format!(
            "href=\"/admin/news\">{}</a>",
            text(lang, "cms-news")
        )));
        assert!(!html.contains("<unsafe>"));
        assert!(html.contains("href=\"/admin/news\""));
        page.pages_link = None;
        let html = page.render().unwrap();
        assert!(!html.contains("href=\"/admin/pages\""));
        std::fs::write(format!("/tmp/t10b-{lang}.html"), &html).unwrap();
        assert!(!text(lang, "mfa").is_empty());
    }
}
async fn exercise_client_build(pool: &PgPool, identity: Option<StaffIdentity>, role: Uuid) {
    let path = "/admin/client-build";
    assert_eq!(
        request(app(pool.clone(), identity, true), path, "staff.test")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'downloads.manage')")
        .bind(role)
        .execute(pool)
        .await
        .unwrap();

    let channel = Uuid::now_v7();
    let publication = Uuid::now_v7();
    sqlx::query("INSERT INTO client_channels(id,name) VALUES ($1,'stable')")
        .bind(channel)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO client_releases(
            id,channel_id,policy_revision,release_id,release_sequence,version_display,
            policy,policy_file,metadata,versions,artifacts,expires_at,published_by)
         VALUES ($1,$2,1,'rel-a',1,'1.0.0',$3,'policy-v1.json',
                 '{}','{}','{}',now()+interval '1 day',$4)",
    )
    .bind(publication)
    .bind(channel)
    .bind(
        include_bytes!("../../downloads/tests/fixtures/origin-v1/stable/policy-v1.json").as_slice(),
    )
    .bind(identity.unwrap().account)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE client_channels SET active_publication_id=$1 WHERE id=$2")
        .bind(publication)
        .bind(channel)
        .execute(pool)
        .await
        .unwrap();

    for (query, status, result) in [
        ("lang=en", StatusCode::OK, "<html lang=\"en\">"),
        (
            "channel=stable&release=rel-a&sequence=1",
            StatusCode::OK,
            "data-preview-result=\"build-eligible\"",
        ),
        (
            "channel=stable&release=rel-a&sequence=1&minimum=2",
            StatusCode::OK,
            "NATIVE_LOGIN_CLIENT_UPDATE_REQUIRED",
        ),
        (
            "channel=stable&release=rel-a&sequence=2",
            StatusCode::OK,
            "data-preview-result=\"build-unverified\"",
        ),
        (
            "channel=beta&release=rel-a&sequence=1",
            StatusCode::OK,
            "data-preview-result=\"build-unavailable\"",
        ),
        (
            "channel=stable&release=rel-a&sequence=0",
            StatusCode::BAD_REQUEST,
            "Sprawdź kanał",
        ),
    ] {
        let response = request(
            app(pool.clone(), identity, true),
            &format!("{path}?{query}"),
            "staff.test",
        )
        .await;
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = to_bytes(response.into_body(), 100_000).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains(result));
    }
}

#[tokio::test]
async fn database_navigation_authorization_csrf_and_owner() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return;
    };
    let root = PgPool::connect(&url).await.unwrap();
    let schema = format!("t10b_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await
        .unwrap();
    let path = format!("SET search_path TO {schema}");
    let pool = PgPoolOptions::new()
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(AssertSqlSafe(path)).execute(c).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    portal_identity_lifecycle(&pool).await;
    let actor = Uuid::now_v7();
    let identity = Some(StaffIdentity {
        account: actor,
        mfa_satisfied: true,
    });
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='support'",
    )
    .bind(actor)
    .execute(&pool)
    .await
    .unwrap();
    // Use an explicit minimal staff role independent of catalog defaults.
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES ('panel_test') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'admin.access')")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(actor)
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    let response = request(app(pool.clone(), identity, true), "/admin", "staff.test").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!body.contains("href=\"/admin/roles\""));
    assert!(!body.contains("href=\"/admin/client-build\""));
    assert!(!body.contains("href=\"/admin/account-closure\""));
    let status_path = "/admin/native-login";
    assert!(!body.contains(status_path));
    assert_eq!(
        request(app(pool.clone(), identity, true), status_path, "staff.test")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'audit.view')")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    let response = request(app(pool.clone(), identity, true), "/admin", "staff.test").await;
    let body = to_bytes(response.into_body(), 100_000).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains(status_path));
    let response = request(app(pool.clone(), identity, true), status_path, "staff.test").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body = to_bytes(response.into_body(), 100_000).await.unwrap();
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("data-state=\"blocked\""));
    assert!(body.contains("data-state=\"unavailable\""));
    assert!(!body.contains("id=\"hireling-status\""));
    assert_eq!(
        request(
            app(pool.clone(), identity, true),
            "/admin/roles",
            "staff.test"
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='admin.access.denied' AND actor=$1",
    )
    .bind(actor)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 2);
    let review = guarded_with_permissions(
        Router::new().route("/admin/feature", get(|| async { "feature" })),
        pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Identity(identity),
        Identity(identity),
        &[
            Permission::ViewPortalErrors,
            Permission::ResolvePortalErrors,
        ],
    );
    for (permission, expected) in [
        (Permission::ResolvePortalErrors, StatusCode::FORBIDDEN),
        (Permission::ViewPortalErrors, StatusCode::OK),
    ] {
        sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,$2)")
            .bind(role)
            .bind(permission.as_str())
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            request(review.clone(), "/admin/feature", "staff.test")
                .await
                .status(),
            expected
        );
    }
    for path in ["/admin/system", "/admin/system/data"] {
        assert_eq!(
            request(app(pool.clone(), identity, true), path, "staff.test")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'admin.system.view')")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    for path in ["/admin/system", "/admin/system/data"] {
        assert_eq!(
            request(app(pool.clone(), identity, true), path, "public.test")
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        let response = request(app(pool.clone(), identity, true), path, "staff.test").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
    assert!(!body.contains("href=\"/admin/charts"));
    let charts_actor = Uuid::now_v7();
    let charts_identity = Some(StaffIdentity {
        account: charts_actor,
        mfa_satisfied: true,
    });
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(charts_actor)
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    let panel = app(pool.clone(), charts_identity, true);
    assert_eq!(
        request(panel.clone(), "/admin/charts", "wrong.test")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    for path in ["/admin/charts", "/admin/charts/tickets-opened.csv"] {
        assert_eq!(
            request(panel.clone(), path, "staff.test").await.status(),
            StatusCode::FORBIDDEN
        );
    }
    let platform_role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(charts_actor)
        .bind(platform_role)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        request(
            panel.clone(),
            "/admin/charts/tickets-opened.csv",
            "staff.test"
        )
        .await
        .status(),
        StatusCode::OK
    );
    sqlx::query(
        "DELETE FROM role_permissions WHERE role_id=$1 AND permission='admin.analytics.export'",
    )
    .bind(platform_role)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        request(
            panel.clone(),
            "/admin/charts/tickets-opened.csv",
            "staff.test"
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    let css = request(panel.clone(), crate::charts::STYLESHEET, "staff.test").await;
    assert_eq!(css.status(), StatusCode::OK);
    assert_eq!(
        css.headers()[header::CONTENT_TYPE],
        "text/css; charset=utf-8"
    );
    assert_eq!(css.headers()[header::CACHE_CONTROL], "no-store");
    let page = request(panel, "/admin/charts", "staff.test").await;
    assert_eq!(page.status(), StatusCode::OK);
    let html = to_bytes(page.into_body(), 100_000).await.unwrap();
    let html = std::str::from_utf8(&html).unwrap();
    assert!(!html.contains(" download href="));
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission) VALUES ($1,'admin.analytics.export')",
    )
    .bind(platform_role)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(charts_actor)
        .execute(&pool)
        .await
        .unwrap();
    let navigation_actor = Uuid::now_v7();
    let navigation_identity = Some(StaffIdentity {
        account: navigation_actor,
        mfa_satisfied: true,
    });
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(navigation_actor)
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    let navigation =
        app(pool.clone(), navigation_identity, true).layer(Extension(PortalNavigation {
            reports_enabled: false,
            console_enabled: true,
            tickets_enabled: true,
            commerce_enabled: true,
        }));
    let links = [
        ("/console/dashboard", Permission::GameOpsRead),
        ("/admin/support/tickets", Permission::ManageSupportTickets),
        ("/admin/commerce", Permission::ReconcilePayments),
    ];
    let html = |response: Response| async {
        let bytes = to_bytes(response.into_body(), 100_000).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    };
    let body = html(request(navigation.clone(), "/admin?lang=en", "staff.test").await).await;
    for (href, _) in links {
        assert!(!body.contains(&format!("href=\"{href}\"")));
    }
    for (_, permission) in links {
        sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,$2)")
            .bind(role)
            .bind(permission.as_str())
            .execute(&pool)
            .await
            .unwrap();
    }
    let body = html(
        request(
            app(pool.clone(), navigation_identity, true),
            "/admin?lang=en",
            "staff.test",
        )
        .await,
    )
    .await;
    for (href, _) in links {
        assert!(!body.contains(&format!("href=\"{href}\"")));
    }
    let body = html(request(navigation, "/admin?lang=en", "staff.test").await).await;
    for (href, _) in links {
        assert!(body.contains(&format!("href=\"{href}\"")), "missing {href}");
    }
    for (_, permission) in links {
        sqlx::query("DELETE FROM role_permissions WHERE role_id=$1 AND permission=$2")
            .bind(role)
            .bind(permission.as_str())
            .execute(&pool)
            .await
            .unwrap();
    }
    exercise_client_build(&pool, identity, role).await;
    // Feature routes require their own permission on top of panel access.
    assert_eq!(
        request(
            feature(pool.clone(), identity, true),
            "/admin/feature",
            "staff.test"
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission) VALUES ($1,'admin.roles.manage')",
    )
    .bind(role)
    .execute(&pool)
    .await
    .unwrap();
    let response = request(
        app(pool.clone(), identity, true),
        "/admin/roles",
        "staff.test",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        request(
            feature(pool.clone(), identity, true),
            "/admin/feature",
            "staff.test"
        )
        .await
        .status(),
        StatusCode::OK
    );
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let body = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("href=\"/admin/roles\""));
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    // Match register::configured's outer public-origin extension without changing
    // process environment shared by concurrent tests.
    for (routes, path, accepted) in [
        (
            app(pool.clone(), identity, true),
            "/admin/roles",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            feature(pool.clone(), identity, true),
            "/admin/feature",
            StatusCode::OK,
        ),
    ] {
        for (origin, expected) in [
            ("https://staff.test", accepted),
            ("https://pub.test", StatusCode::FORBIDDEN),
        ] {
            let public_csrf = oteryn_web::csrf::CsrfConfig {
                trusted_origins: vec!["https://pub.test".into()],
                ..Default::default()
            };
            let response = routes
                .clone()
                .layer(Extension(public_csrf))
                .oneshot(
                    Request::post(path)
                        .header("host", "staff.test")
                        .header("origin", origin)
                        .header("cookie", &cookie)
                        .header("x-csrf-token", csrf)
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from("account=invalid&action=grant"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                expected,
                "admin CSRF {path} origin {origin}"
            );
        }
    }
    let target = Uuid::now_v7();
    let ordinary: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='panel_test'")
        .fetch_one(&pool)
        .await
        .unwrap();
    // A grant to a role manager is refused pending four-eyes approval.
    let denied = app(pool.clone(), identity, true)
        .oneshot(
            Request::post("/admin/roles")
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .header("x-csrf-token", csrf)
                .header("origin", "https://staff.test")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "account={target}&role={ordinary}&action=grant"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let ordinary: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES ('ordinary_staff') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    for (account, action, status) in [
        (target.to_string(), "grant", StatusCode::SEE_OTHER),
        (target.to_string(), "revoke", StatusCode::SEE_OTHER),
        ("invalid".into(), "grant", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let response = app(pool.clone(), identity, true)
            .oneshot(
                Request::post("/admin/roles")
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .header("x-csrf-token", csrf)
                    .header("origin", "https://staff.test")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "account={account}&role={ordinary}&action={action}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }

    let response = app(pool.clone(), identity, true)
        .oneshot(
            Request::post("/admin/roles")
                .header("host", "staff.test")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("account=bad&action=grant"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(actor)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let auth = Authorizer::new(pool.clone(), Identity(identity));
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    let panel = Panel {
        config: PanelConfig::default(),
        required: Vec::new(),
        players_enabled: false,
        identity: Identity(identity),
        auth: Arc::new(Authorizer::new(pool.clone(), Identity(identity))),
        pool: pool.clone(),
    };
    assert!(matches!(
        revoke(&panel, context, actor, owner).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        auth.change(
            context,
            Uuid::now_v7(),
            Change::Grant {
                account: Uuid::nil(),
                role
            }
        )
        .await,
        Err(Error::InvalidInput)
    ));
    let other = Uuid::now_v7();
    auth.change(
        context,
        Uuid::now_v7(),
        Change::Grant {
            account: other,
            role,
        },
    )
    .await
    .unwrap();
    auth.change(
        context,
        Uuid::now_v7(),
        Change::Revoke {
            account: other,
            role,
        },
    )
    .await
    .unwrap();
    // Two competing removals cannot both discard the last full-access holder.
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
        SELECT id,id::text||'@example.test','unused','active',now(),'en' FROM unnest($1::uuid[]) AS candidates(id)")
        .bind(vec![actor, other])
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(other)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let (first, second) = tokio::join!(
        revoke(&panel, context, actor, owner),
        revoke(&panel, context, other, owner)
    );
    assert_ne!(first.is_ok(), second.is_ok());
    let holders: i64 = sqlx::query_scalar("SELECT count(*) FROM account_roles WHERE role_id=$1")
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(holders, 1);
    let explicit_owner: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES ('owner') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(actor)
        .bind(explicit_owner)
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        revoke(&panel, context, actor, explicit_owner).await,
        Err(Error::Denied)
    ));
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await
        .unwrap();
    root.close().await;
}

async fn portal_identity_session(pool: &PgPool, account: Uuid, grant: Option<String>) -> bool {
    let identity = PortalIdentity {
        pool: pool.clone(),
        mfa: Some(oteryn_identity::mfa::Mfa::new(pool.clone(), [19; 32])),
    };
    let routes = Router::new()
        .route(
            "/fixture",
            get(move |Extension(session): Extension<BrowserSession>| {
                let identity = identity.clone();
                let grant = grant.clone();
                async move {
                    oteryn_web::session::rotate(
                        &session,
                        oteryn_web::session::PrivilegeChange::Login(account),
                    )
                    .await
                    .unwrap();
                    if let Some(grant) = grant {
                        session
                            .set(
                                oteryn_web::session::SessionKey::new(
                                    oteryn_identity::mfa::SESSION_GRANT_KEY,
                                ),
                                &grant,
                            )
                            .await
                            .unwrap();
                    }
                    let staff = identity.resolve(&session).await.unwrap();
                    assert_eq!(staff.account, account);
                    if staff.mfa_satisfied {
                        StatusCode::OK
                    } else {
                        StatusCode::FORBIDDEN
                    }
                }
            }),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            oteryn_web::session::middleware,
        ));
    routes
        .oneshot(Request::get("/fixture").body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
        == StatusCode::OK
}

async fn portal_identity_lifecycle(pool: &PgPool) {
    let identity = PortalIdentity {
        pool: pool.clone(),
        mfa: Some(oteryn_identity::mfa::Mfa::new(pool.clone(), [19; 32])),
    };
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('staff-fixture@local.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("local staff test passphrase").unwrap())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(identity.state(account).await.unwrap(), AccountState::Active);
    assert_eq!(
        identity.state(Uuid::now_v7()).await.unwrap(),
        AccountState::Unknown
    );
    assert!(!portal_identity_session(pool, account, None).await);
    assert!(!portal_identity_session(pool, account, Some("00".repeat(32))).await);
    let mfa = identity.mfa.as_ref().unwrap();
    let enrollment = mfa
        .enroll(account, "local staff test passphrase")
        .await
        .unwrap()
        .unwrap();
    let totp = totp_rs::TOTP::new(
        totp_rs::Algorithm::SHA1,
        6,
        1,
        30,
        totp_rs::Secret::Encoded(enrollment.secret)
            .to_bytes()
            .unwrap(),
    )
    .unwrap();
    let codes = mfa
        .confirm(
            account,
            "local staff test passphrase",
            &totp.generate_current().unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    let challenge = mfa
        .begin_login(&oteryn_identity::login::Credentials {
            email: "staff-fixture@local.test".into(),
            password: "local staff test passphrase".into(),
        })
        .await
        .unwrap()
        .unwrap();
    let authenticated = mfa
        .complete(&challenge.token, &codes[0], false)
        .await
        .unwrap()
        .unwrap();
    assert!(portal_identity_session(pool, account, Some(authenticated.grant.clone())).await);
    assert!(
        !portal_identity_session(pool, Uuid::now_v7(), Some(authenticated.grant.clone())).await
    );
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(account)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        identity.state(account).await.unwrap(),
        AccountState::Disabled
    );
    assert!(!portal_identity_session(pool, account, Some(authenticated.grant.clone())).await);
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(account)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM account_mfa_tokens WHERE account_id=$1")
        .bind(account)
        .execute(pool)
        .await
        .unwrap();
    assert!(!portal_identity_session(pool, account, Some(authenticated.grant)).await);
    sqlx::query("UPDATE accounts SET email_verified_at=NULL WHERE id=$1")
        .bind(account)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        identity.state(account).await.unwrap(),
        AccountState::Disabled
    );
}

#[test]
fn db_console_url_accepts_only_absolute_https() {
    use super::db_console_url;
    assert_eq!(
        db_console_url(Some(" https://db.example.test/browser/ ".into())).as_deref(),
        Some("https://db.example.test/browser/")
    );
    for bad in [
        "",
        "http://db.example.test/",
        "https://",
        "https:///path",
        "javascript:alert(1)",
        "//db.example.test/",
        "https://db.example.test/\"onmouseover=x",
        "https://db.example.test/<x>",
        "https://db example.test/",
    ] {
        assert_eq!(db_console_url(Some(bad.into())), None, "{bad}");
    }
    assert_eq!(db_console_url(None), None);
}
