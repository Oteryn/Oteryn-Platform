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
#[test]
fn panel_config_accepts_only_host_and_optional_port() {
    let configured = |host: &str, enabled: bool| {
        config_from(&|key| match key {
            "OTERYN_ADMIN_HOST" => Some(host.into()),
            "OTERYN_ADMIN_PANEL" => Some(enabled.to_string()),
            _ => None,
        })
    };
    for (input, host) in [
        ("staff.example", "staff.example"),
        ("Staff.Example:443", "staff.example"),
        ("admin-panel.example:8443", "admin-panel.example:8443"),
        ("localhost:18443", "localhost:18443"),
        ("127.0.0.1:18443", "127.0.0.1:18443"),
        ("[::1]:18443", "[::1]:18443"),
        ("[0:0:0:0:0:0:0:1]:443", "[::1]"),
    ] {
        let panel = configured(input, true).unwrap();
        assert_eq!(panel.host, host);
        assert_eq!(panel.csrf_origin(), format!("https://{host}"));
    }
    for invalid in [
        "",
        "fixture-user:fixture-value@staff.example",
        "fixture-user@staff.example",
        "https://staff.example",
        "staff.example/",
        "staff.example:",
        "staff.example:invalid",
        "staff.example:65536",
        "staff.example:+443",
        "-staff.example",
        "staff..example",
        "staff_%40.example",
        "[not-ip]:443",
    ] {
        let error = configured(invalid, true).unwrap_err();
        assert_eq!(error.to_string(), "invalid admin host");
    }
    for host in ["", "https://staff.example", "fixture-user@staff.example"] {
        let panel = configured(host, false).unwrap();
        assert!(!panel.admin_panel);
        assert!(panel.host.is_empty());
    }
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
        "/pl/admin/roles/confirm",
        "/en/admin/roles/confirm?view=active",
    ] {
        assert_eq!(admin_return_path(target), Some(target), "{target}");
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
        "/en/admin/roles",
        "/fr/admin/roles/confirm",
        "/pl/admin/roles/confirm/",
        "https://staff.example.test/en/admin/roles/confirm",
        "//outside.example.test/pl/admin/roles/confirm",
        "/en/admin/roles/../roles/confirm",
        "/pl/admin/roles/%2e%2e/roles/confirm",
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
            can_grant: true,
            reason_label: "Reason".into(),
            reason_assignment: "Role assignment".into(),
            step_up_label: "Confirm password".into(),
            navigation: Vec::new(),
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
    let confirmation = configured_guard_from(
        Router::new().route(
            "/{locale}/admin/roles/confirm",
            get(|| async { StatusCode::OK }),
        ),
        pool.clone(),
        Permission::GrantRoles,
        &|key| match key {
            "OTERYN_ADMIN_PANEL" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            _ => None,
        },
    )
    .unwrap();
    let stale_cookie = format!("{}={}", oteryn_web::session::COOKIE_NAME, "0".repeat(64));
    for locale in ["pl", "en"] {
        let response = confirmation
            .clone()
            .oneshot(
                Request::get(format!("/{locale}/admin/roles/confirm"))
                    .header(header::HOST, "staff.test")
                    .header(header::COOKIE, &stale_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/login?next=%2F{locale}%2Fadmin%2Froles%2Fconfirm"),
        );
    }
    let actor = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'synthetic','active','en',now())")
        .bind(actor).bind(format!("{actor}@example.test")).execute(&pool).await.unwrap();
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
    let operations_links = [
        ("statistics", "Platform statistics", "Statystyki platformy"),
        ("rate-limits", "Rate limits", "Limity żądań"),
        (
            "flags",
            "Effective feature flags",
            "Aktywne ustawienia funkcji",
        ),
        ("health", "System health", "Stan systemu"),
    ];
    for (path, ..) in operations_links {
        assert!(!body.contains(&format!("href=\"/admin/operations/{path}")));
    }
    let platform_admin: Uuid = sqlx::query_scalar(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles
         WHERE key='platform_admin' RETURNING role_id",
    )
    .bind(actor)
    .fetch_one(&pool)
    .await
    .unwrap();
    for lang in ["en", "pl"] {
        let response = app(pool.clone(), identity, true)
            .oneshot(
                Request::get(format!("/admin?lang={lang}"))
                    .header("host", "staff.test")
                    .header(header::ACCEPT_LANGUAGE, lang)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let html = to_bytes(response.into_body(), 100_000).await.unwrap();
        let html = String::from_utf8_lossy(&html);
        for (path, english, polish) in operations_links {
            let label = if lang == "en" { english } else { polish };
            assert!(html.contains(&format!("/admin/operations/{path}")));
            assert!(html.contains(&format!(">{label}</a>")), "{lang}: {label}");
        }
    }
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
        .bind(actor)
        .bind(platform_admin)
        .execute(&pool)
        .await
        .unwrap();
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
        "INSERT INTO role_permissions(role_id,permission) VALUES ($1,'admin.roles.manage'),($1,'admin.roles.grant')",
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
    assert!(body.contains("href=\"/admin/roles?lang=pl\""));
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    crate::test_staff::browser(&pool, actor, &cookie)
        .await
        .unwrap();
    crate::test_staff::recent_password(&pool, &cookie)
        .await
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
    for (lang, input, status, message) in [
        (
            "en",
            "action=create&key=&permissions=admin.access",
            StatusCode::BAD_REQUEST,
            "Check the request and try again.",
        ),
        (
            "pl",
            "action=grant&account=invalid",
            StatusCode::UNPROCESSABLE_ENTITY,
            "Niektóre informacje nie zostały zaakceptowane. Sprawdź dane i spróbuj ponownie.",
        ),
    ] {
        let response = app(pool.clone(), identity, true)
            .oneshot(
                Request::post("/admin/roles")
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("x-csrf-token", csrf)
                    .header("accept-language", lang)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(input))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            to_bytes(response.into_body(), 1024).await.unwrap().as_ref(),
            message.as_bytes()
        );
    }
    let target = Uuid::now_v7();
    let protected_role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='panel_test'")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$2,'test-only','active',now(),'en')")
        .bind(target).bind(format!("{target}@example.test")).execute(&pool).await.unwrap();
    let ordinary: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES ('ordinary_staff') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let disabled = panel_router_with_confirmation(
        pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Identity(identity),
        Identity(identity),
        false,
        false,
    );
    let page = disabled
        .clone()
        .oneshot(
            Request::get("/admin/roles")
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let page = to_bytes(page.into_body(), 100_000).await.unwrap();
    let page = std::str::from_utf8(&page).unwrap();
    assert!(page.contains("value=\"revoke\""));
    assert!(!page.contains("/admin/roles/confirm"));
    assert!(!page.contains("return_to=roles"));
    assert!(!page.contains("value=\"grant\""));
    let disabled_grant = disabled
        .oneshot(
            Request::post("/admin/roles")
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .header("x-csrf-token", csrf)
                .header("origin", "https://staff.test")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "account={target}&role={ordinary}&action=grant&reason=role_assignment"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(disabled_grant.status(), StatusCode::FORBIDDEN);
    // Granting a role that manages roles requires four-eyes approval.
    let denied = app(pool.clone(), identity, true)
        .oneshot(
            Request::post("/admin/roles")
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .header("x-csrf-token", csrf)
                .header("origin", "https://staff.test")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "account={target}&role={protected_role}&action=grant&reason=role_assignment"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let grants = panel_router_with_confirmation(
        pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Identity(identity),
        Identity(identity),
        false,
        true,
    );
    for (account, action, status) in [
        (target.to_string(), "grant", StatusCode::SEE_OTHER),
        (target.to_string(), "revoke", StatusCode::SEE_OTHER),
        ("invalid".into(), "grant", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let response = grants
            .clone()
            .oneshot(
                Request::post("/admin/roles")
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .header("x-csrf-token", csrf)
                    .header("origin", "https://staff.test")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "account={account}&role={ordinary}&action={action}&reason=role_assignment"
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
        grant_confirmation: false,
        use_any_permission: false,
        players_enabled: false,
        identity: Identity(identity),
        auth: Arc::new(Authorizer::new(pool.clone(), Identity(identity))),
        pool: pool.clone(),
    };
    assert!(matches!(
        revoke(&panel, context, actor, owner, staff_actions::ROLE_REASON).await,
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
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
        VALUES($1,$1::uuid::text||'@example.test','unused','active',now(),'en')",
    )
    .bind(other)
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
        revoke(&panel, context, actor, owner, staff_actions::ROLE_REASON),
        revoke(&panel, context, other, owner, staff_actions::ROLE_REASON)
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
        revoke(
            &panel,
            context,
            actor,
            explicit_owner,
            staff_actions::ROLE_REASON
        )
        .await,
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

const CHARACTER_SERVICES_STAFF: &str = "staff.example.test";
const CHARACTER_SERVICES_PUBLIC: &str = "portal.example.test";

#[tokio::test]
async fn postgres_character_services_status_requires_staff_host_panel_and_mfa() {
    let Some(db) = CharacterServicesBrowser::open(
        "web::web_tests::postgres_character_services_status_requires_staff_host_panel_and_mfa",
    )
    .await
    else {
        return;
    };

    // A previously queued order must remain visible while submissions are off.
    sqlx::query(
        "WITH pending AS (
             INSERT INTO character_commands
                 (id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json,updated_at)
             VALUES (uuidv7(),uuidv7(),'older-operation','RenameCharacter',$1,'{}','{}',
                     now()-interval '10 minutes')
             RETURNING id
         )
         INSERT INTO character_service_orders
             (operation_id,account_id,character_id,request_id,action_json,settlement_id,financial_state,intent_digest)
         SELECT id,$1,uuidv7(),uuidv7(),'{}',uuidv7(),'FREE',decode(repeat('00',32),'hex')
         FROM pending",
    )
    .bind(db.actor)
    .execute(&db.pool)
    .await
    .unwrap();

    let off = db.router(false);
    let on = db.router(true);
    for (lang, title) in [
        ("en", "Character service operations"),
        ("pl", "Operacje usług postaci"),
    ] {
        let path = format!("/{lang}/admin/character-services");
        for (app, host) in [
            (&off, CHARACTER_SERVICES_PUBLIC),
            (&off, CHARACTER_SERVICES_STAFF),
            (&on, CHARACTER_SERVICES_PUBLIC),
        ] {
            let refused = db.get(app, host, &path, lang).await;
            assert_eq!(refused.status(), StatusCode::NOT_FOUND, "{host} {path}");
            assert!(!browser_body(refused).await.contains("data-counter"));
        }
        let status = db.get(&on, CHARACTER_SERVICES_STAFF, &path, lang).await;
        assert_eq!(status.status(), StatusCode::OK);
        assert!(
            status.headers()[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("no-store")
        );
        let html = browser_body(status).await;
        assert!(html.contains(&format!("<h1>{title}</h1>")));
        for (counter, value) in [
            ("pending", 1),
            ("overdue", 1),
            ("reopened", 0),
            ("review", 0),
            ("credits", 0),
        ] {
            assert!(html.contains(&format!("data-counter=\"operator-{counter}\">{value}</dd>")));
        }
        assert!(!html.contains(&db.actor.to_string()));
    }

    let path = "/en/admin/character-services";
    assert_eq!(
        db.get(
            &on,
            CHARACTER_SERVICES_STAFF,
            "/de/admin/character-services",
            "en"
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let ambiguous = on
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::HOST, CHARACTER_SERVICES_STAFF)
                .header(header::HOST, CHARACTER_SERVICES_PUBLIC)
                .header(header::COOKIE, &db.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ambiguous.status(), StatusCode::NOT_FOUND);

    for permissions in [Some("admin.access"), Some("game.player.manage"), None] {
        sqlx::query("DELETE FROM role_permissions WHERE role_id=$1")
            .bind(db.role)
            .execute(&db.pool)
            .await
            .unwrap();
        if let Some(permission) = permissions {
            sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,$2)")
                .bind(db.role)
                .bind(permission)
                .execute(&db.pool)
                .await
                .unwrap();
        }
        assert_eq!(
            db.get(&on, CHARACTER_SERVICES_STAFF, path, "en")
                .await
                .status(),
            StatusCode::FORBIDDEN,
            "{permissions:?}"
        );
    }
    db.grant_permissions().await;
    sqlx::query(
        "UPDATE account_mfa_tokens SET expires_at=now()-interval '1 second' WHERE account_id=$1",
    )
    .bind(db.actor)
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        db.get(&on, CHARACTER_SERVICES_STAFF, path, "en")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE web_sessions SET data='{}' WHERE account_id=$1")
        .bind(db.actor)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        db.get(&on, CHARACTER_SERVICES_STAFF, path, "en")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let persisted: (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE c.state='PENDING' AND o.financial_state='FREE')
         FROM character_service_orders o JOIN character_commands c ON c.id=o.operation_id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(persisted, (1, 1));
    db.close().await;
}

#[tokio::test]
async fn postgres_character_services_navigation_stays_on_staff_panel() {
    let Some(db) = CharacterServicesBrowser::open(
        "web::web_tests::postgres_character_services_navigation_stays_on_staff_panel",
    )
    .await
    else {
        return;
    };

    let off = db.router(false);
    let on = db.router(true);
    for (lang, label) in [
        ("en", "Character service operations"),
        ("pl", "Operacje usług postaci"),
    ] {
        for app in [&off, &on] {
            let overview = db
                .get(app, CHARACTER_SERVICES_PUBLIC, "/account", lang)
                .await;
            assert_eq!(overview.status(), StatusCode::OK);
            assert!(
                !browser_body(overview)
                    .await
                    .contains("/admin/character-services")
            );
        }
        let panel_path = format!("/admin?lang={lang}");
        let disabled = db
            .get(&off, CHARACTER_SERVICES_STAFF, &panel_path, lang)
            .await;
        assert_eq!(disabled.status(), StatusCode::NOT_FOUND);
        assert!(
            !browser_body(disabled)
                .await
                .contains("/admin/character-services")
        );

        let panel = db
            .get(&on, CHARACTER_SERVICES_STAFF, &panel_path, lang)
            .await;
        assert_eq!(panel.status(), StatusCode::OK);
        let status_path = format!("/{lang}/admin/character-services");
        let html = browser_body(panel).await;
        assert!(html.contains(&format!("href=\"{status_path}\">{label}</a>")));
    }

    sqlx::query(
        "DELETE FROM role_permissions WHERE role_id=$1 AND permission='game.player.manage'",
    )
    .bind(db.role)
    .execute(&db.pool)
    .await
    .unwrap();
    let panel = db.get(&on, CHARACTER_SERVICES_STAFF, "/admin", "en").await;
    assert_eq!(panel.status(), StatusCode::OK);
    assert!(
        !browser_body(panel)
            .await
            .contains("/admin/character-services")
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_character_services_status_links_back_to_staff_panel() {
    let Some(db) = CharacterServicesBrowser::open(
        "web::web_tests::postgres_character_services_status_links_back_to_staff_panel",
    )
    .await
    else {
        return;
    };

    let on = db.router(true);
    for (lang, label) in [
        ("en", "Back to staff panel"),
        ("pl", "Wróć do panelu administracyjnego"),
    ] {
        let status_path = format!("/{lang}/admin/character-services");
        let status = db
            .get(&on, CHARACTER_SERVICES_STAFF, &status_path, lang)
            .await;
        assert_eq!(status.status(), StatusCode::OK);
        let panel_path = format!("/admin?lang={lang}");
        assert!(
            browser_body(status)
                .await
                .contains(&format!("href=\"{panel_path}\">{label}</a>"))
        );
        let panel = db
            .get(&on, CHARACTER_SERVICES_STAFF, &panel_path, lang)
            .await;
        assert_eq!(panel.status(), StatusCode::OK);
        assert!(
            browser_body(panel)
                .await
                .contains(&format!("href=\"{status_path}\""))
        );
    }
    db.close().await;
}

async fn browser_body(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

struct CharacterServicesBrowser {
    _guard: Option<oteryn_db::test_support::GlobalLockGuard>,
    root: PgPool,
    pool: PgPool,
    schema: String,
    actor: Uuid,
    role: Uuid,
    cookie: String,
}

impl CharacterServicesBrowser {
    async fn open(test: &str) -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("Skipping PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        const CHILD: &str = "CHARACTER_SERVICES_BROWSER_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env(CHILD, "1")
                .env("OTERYN_MFA_KEY", "19".repeat(32))
                .env("OTERYN_ACCOUNT_OVERVIEW_ENABLED", "true")
                .env("OTERYN_CHARACTER_SERVICES_ENABLED", "false")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{stderr}"
            );
            return None;
        }

        let guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
        let root = PgPool::connect(&url).await.unwrap();
        let schema = format!("char_status_{}", Uuid::now_v7().simple());
        oteryn_db::test_support::create_fixture_schema(&root, &schema)
            .await
            .unwrap();
        let options = url.parse::<sqlx::postgres::PgConnectOptions>().unwrap();
        let pool = PgPoolOptions::new()
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();

        let actor: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES ('operator@example.test','fixture','active','en',now()) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let role: Uuid =
            sqlx::query_scalar("INSERT INTO roles(key) VALUES ('operator_fixture') RETURNING id")
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
            .bind(actor)
            .bind(role)
            .execute(&pool)
            .await
            .unwrap();
        let token = "a".repeat(64);
        let grant = "b".repeat(64);
        sqlx::query(
            "WITH enrollment AS (
                 INSERT INTO account_mfa_totp(account_id,secret,confirmed)
                 VALUES ($1,decode(repeat('00',32),'hex'),true) RETURNING generation
             )
             INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
             SELECT sha256(convert_to($2,'UTF8')),$1,generation,sha256('fixture'::bytea),'grant',now()+interval '1 hour'
             FROM enrollment",
        )
        .bind(actor)
        .bind(&grant)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO web_sessions
                 (id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,data)
             VALUES (sha256(convert_to($1,'UTF8')),$2,repeat('c',64),'test',
                     now()+interval '30 minutes',now()+interval '1 hour',jsonb_build_object('mfa_grant',$3::text))",
        )
        .bind(&token)
        .bind(actor)
        .bind(grant)
        .execute(&pool)
        .await
        .unwrap();
        let fixture = Self {
            _guard: guard,
            root,
            pool,
            schema,
            actor,
            role,
            cookie: format!("{}={token}", oteryn_web::session::COOKIE_NAME),
        };
        fixture.grant_permissions().await;
        Some(fixture)
    }

    async fn grant_permissions(&self) {
        sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'admin.access'),($1,'game.player.manage')")
            .bind(self.role)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    fn router(&self, admin_panel: bool) -> Router {
        let pool = self.pool.clone();
        let identity = PortalIdentity::configured(pool.clone());
        oteryn_web::router(oteryn_web::AppState { db: pool.clone() }, "static").merge(router(
            pool,
            PanelConfig {
                admin_panel,
                host: CHARACTER_SERVICES_STAFF.into(),
            },
            identity.clone(),
            identity,
        ))
    }

    async fn get(&self, app: &Router, host: &str, path: &str, lang: &str) -> Response {
        app.clone()
            .oneshot(
                Request::get(path)
                    .header(header::HOST, host)
                    .header(header::ACCEPT_LANGUAGE, lang)
                    .header(header::COOKIE, &self.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn close(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema)
            .await
            .unwrap();
        self.root.close().await;
    }
}
