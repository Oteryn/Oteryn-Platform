use super::*;

const CAMPAIGNS: &str = "/admin/operational-mail";
const INVITATIONS: &str = "/admin/roles/invitations";

// Each scenario reads production configuration in a separate process.
fn smtp_scenarios(test: &str) -> Option<bool> {
    const CASE: &str = "OTERYN_TEST_STAFF_SMTP_SCENARIO";
    if let Ok(case) = std::env::var(CASE) {
        return Some(matches!(case.as_str(), "fallback" | "valid_override"));
    }
    let database = std::env::var("PORTAL_TEST_DATABASE_URL").expect("PostgreSQL required");
    let (_, test) = test.split_once("::").unwrap();
    for (case, portal_sender, smtp_override) in [
        ("fallback", "portal@example.test", None),
        (
            "valid_override",
            "portal@example.test",
            Some("security@example.test"),
        ),
        (
            "invalid_override",
            "portal@example.test",
            Some("invalid sender"),
        ),
        (
            "invalid_portal_sender",
            "invalid sender",
            Some("security@example.test"),
        ),
    ] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", test, "--nocapture"])
            .env_clear()
            .env(CASE, case)
            .env("PORTAL_TEST_DATABASE_URL", &database)
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
            .env("OTERYN_SMTP_HOST", "smtp.example.test")
            .env("OTERYN_SMTP_USERNAME", "fixture")
            .env("OTERYN_SMTP_PASSWORD", "fixture")
            .env("OTERYN_MAIL_FROM", portal_sender)
            .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "u".repeat(32))
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                "https://portal.example.test/en/unsubscribe",
            )
            .env("OTERYN_MFA_KEY", "13".repeat(32));
        if let Some(sender) = smtp_override {
            child.env("OTERYN_SMTP_FROM", sender);
        }
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{test}: {case}\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    None
}

struct StaffBrowser {
    account: Uuid,
    cookie: String,
    csrf: String,
}

async fn staff_browser(pool: &PgPool, role: &str) -> StaffBrowser {
    let account = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES ($1,'fixture','active','en',now()) RETURNING id",
    )
    .bind(format!("{role}@example.test"))
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
    )
    .bind(account)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();

    let fixture_pool = pool.clone();
    let fixture = Router::new()
        .route(
            "/session",
            get(
                move |Extension(session): Extension<BrowserSession>| async move {
                    crate::test_staff_authenticate(&fixture_pool, &session, account)
                        .await
                        .unwrap();
                    session.csrf_token().await.unwrap()
                },
            ),
        )
        .layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            oteryn_web::session::middleware,
        ));
    let response = request(fixture, "/session", "staff.test").await;
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let csrf = html(response).await;
    StaffBrowser {
        account,
        cookie,
        csrf,
    }
}

fn mail_routes(pool: &PgPool, enabled: bool) -> Router {
    let identity = PortalIdentity::configured(pool.clone());
    router(
        pool.clone(),
        PanelConfig {
            admin_panel: enabled,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity,
    )
}

impl StaffBrowser {
    async fn send(
        &self,
        routes: &Router,
        path: &str,
        lang: &str,
        form: Option<String>,
    ) -> Response {
        let mut request = Request::builder()
            .uri(path)
            .header(header::HOST, "staff.test")
            .header(header::ORIGIN, "https://staff.test")
            .header(header::ACCEPT_LANGUAGE, lang)
            .header(header::COOKIE, &self.cookie);
        if form.is_some() {
            request = request
                .method(Method::POST)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        }
        routes
            .clone()
            .oneshot(request.body(Body::from(form.unwrap_or_default())).unwrap())
            .await
            .unwrap()
    }

    async fn page(&self, routes: &Router, path: &str, lang: &str) -> String {
        let response = self.send(routes, path, lang, None).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        html(response).await
    }

    async fn export(&self, pool: &PgPool) -> serde_json::Value {
        use oteryn_identity::export::{ExportConfig, stream_download};
        let (_, bearer) = self.cookie.split_once('=').unwrap();
        sqlx::query(
            "UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE id_hash=$1",
        )
        .bind(oteryn_identity::verify::token_hash(bearer))
        .execute(pool)
        .await
        .unwrap();
        let body = stream_download(pool, &ExportConfig { enabled: true }, bearer)
            .await
            .unwrap();
        serde_json::from_slice(&to_bytes(body, 200_000).await.unwrap()).unwrap()
    }

    async fn post(&self, routes: &Router, path: &str, lang: &str, fields: &str) -> Response {
        self.send(
            routes,
            path,
            lang,
            Some(format!("_csrf={}&{fields}", self.csrf)),
        )
        .await
    }
}

async fn html(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 200_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

#[tokio::test]
async fn operational_mail_approval_uses_worker_smtp_readiness() {
    let Some(ready) = smtp_scenarios(concat!(
        module_path!(),
        "::operational_mail_approval_uses_worker_smtp_readiness"
    )) else {
        return;
    };
    assert_eq!(
        oteryn_notify::smtp::AccountMail::configured().is_ok()
            && oteryn_notify::SmtpSender::configured_with_portal_sender().is_ok(),
        ready
    );
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = crate::rbac::tests::Database::open().await.unwrap();
    let pool = &db.pool;
    sqlx::query(
        "WITH new_roles AS (
             INSERT INTO roles(key) VALUES ('campaign_author'),('campaign_reviewer'),('campaign_viewer')
             RETURNING id,key
         )
         INSERT INTO role_permissions(role_id,permission)
         SELECT id,permission FROM new_roles JOIN (VALUES
             ('campaign_author','admin.access'),('campaign_author','mail.operational.compose'),
             ('campaign_author','mail.operational.review'),('campaign_reviewer','admin.access'),
             ('campaign_reviewer','mail.operational.review'),('campaign_viewer','admin.access')
         ) AS grants(key,permission) USING (key)",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "WITH recipients AS (
             INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES ('pl@example.test','fixture','active','pl',now()),
                    ('en@example.test','fixture','active','en',now()) RETURNING id
         )
         INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled)
         SELECT id,'operational',true,false FROM recipients",
    )
    .execute(pool)
    .await
    .unwrap();

    let routes = mail_routes(pool, true);
    let author = staff_browser(pool, "campaign_author").await;
    let reviewer = staff_browser(pool, "campaign_reviewer").await;
    let viewer = staff_browser(pool, "campaign_viewer").await;
    let id = Uuid::now_v7();
    let detail = format!("{CAMPAIGNS}/{id}");
    let off = mail_routes(pool, false);
    for path in ["/admin", CAMPAIGNS, &detail] {
        let response = reviewer.send(&off, path, "pl", None).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!html(response).await.contains(CAMPAIGNS));
    }
    assert_eq!(
        reviewer
            .post(&off, &detail, "en", "decision=approve")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let draft = format!(
        "request_id={id}&audience=all&subject_pl=Przerwa&body_pl=Portal&subject_en=Maintenance&body_en=Portal"
    );
    assert_eq!(
        author.post(&routes, CAMPAIGNS, "pl", &draft).await.status(),
        StatusCode::SEE_OTHER
    );
    for browser in [&author, &viewer] {
        assert_eq!(
            browser
                .post(&routes, &detail, "en", "decision=approve")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        reviewer
            .post(&routes, &detail, "en", "decision=invalid")
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        reviewer
            .send(&routes, &detail, "en", Some("decision=approve".into()))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    assert!(
        reviewer
            .page(&routes, "/admin", "en")
            .await
            .contains(CAMPAIGNS)
    );
    assert!(
        !viewer
            .page(&routes, "/admin", "en")
            .await
            .contains(CAMPAIGNS)
    );
    let mut previews = Vec::new();
    for (lang, subject) in [("en", "Maintenance"), ("pl", "Przerwa")] {
        let list = reviewer.page(&routes, CAMPAIGNS, lang).await;
        assert!(list.contains(&format!("href=\"{detail}\"")));
        assert!(list.contains(subject));
        previews.push((lang, reviewer.page(&routes, &detail, lang).await));
    }
    let approve = || reviewer.post(&routes, &detail, "en", "decision=approve");
    assert_eq!(
        approve().await.status(),
        if ready {
            StatusCode::SEE_OTHER
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        }
    );
    for (lang, pending) in previews {
        assert!(pending.contains("data-campaign-status=\"pending\""));
        assert_eq!(pending.contains("value=\"approve\" disabled"), !ready);
        assert_eq!(
            pending.contains(&text(lang, "operational-mail-unavailable")),
            !ready
        );
    }
    let durable: (Option<String>, Option<Uuid>, i64, i64) = sqlx::query_as(
        "SELECT decision,reviewer,
           (SELECT count(*) FROM operational_mail_recipients r
            JOIN email_outbox e ON e.id=r.mail_id
            JOIN outbox o ON o.id=r.job_id
            WHERE r.campaign_id=c.id AND o.kind='notify.email' AND o.state='pending'
              AND e.unsubscribe_url LIKE '%/' || r.locale || '/unsubscribe?%'),
           (SELECT count(*) FROM audit_log WHERE target=c.id::text AND action='mail.operational.approved')
         FROM operational_mail_campaigns c WHERE c.id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    if ready {
        assert_eq!(
            durable,
            (Some("approved".into()), Some(reviewer.account), 2, 1)
        );
        let approved = reviewer.page(&routes, &detail, "pl").await;
        assert!(approved.contains("data-campaign-status=\"approved\""));
        assert!(approved.contains("data-count=\"waiting\">2"));
        assert_eq!(approve().await.status(), StatusCode::CONFLICT);
        let notifications =
            oteryn_identity::sessions::security_notifications(pool.clone()).unwrap();
        let capture = oteryn_notify::CaptureSender::default();
        let jobs = oteryn_db::outbox::claim(pool, 10, 30).await.unwrap();
        assert_eq!(jobs.len(), 2);
        for job in jobs {
            notifications.deliver(&job, &capture).await.unwrap();
            assert!(
                oteryn_db::outbox::finish(pool, &job, None, false)
                    .await
                    .unwrap()
            );
            notifications.deliver(&job, &capture).await.unwrap();
        }
        assert_eq!(capture.emails.lock().unwrap().len(), 2);
        let delivered = reviewer.page(&routes, &detail, "en").await;
        assert!(delivered.contains("data-count=\"delivered\">2"));
    } else {
        assert_eq!(durable, (None, None, 0, 0));
        assert_eq!(
            reviewer
                .post(&routes, &detail, "pl", "decision=reject")
                .await
                .status(),
            StatusCode::SEE_OTHER
        );
    }
    let owner_export = reviewer.export(pool).await;
    let campaigns = owner_export["operational_mail_campaigns"]
        .as_array()
        .unwrap();
    assert_eq!(campaigns.len(), 1);
    assert_eq!(campaigns[0]["id"], id.to_string());
    assert_eq!(
        campaigns[0]["decision"],
        if ready { "approved" } else { "rejected" }
    );
    assert!(campaigns[0].get("subject_en").is_none());
    db.close().await;
}

#[tokio::test]
async fn staff_invitation_issuance_uses_worker_smtp_readiness() {
    let Some(ready) = smtp_scenarios(concat!(
        module_path!(),
        "::staff_invitation_issuance_uses_worker_smtp_readiness"
    )) else {
        return;
    };
    assert_eq!(
        oteryn_notify::smtp::AccountMail::configured().is_ok(),
        ready
    );
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = crate::rbac::tests::Database::open().await.unwrap();
    let pool = &db.pool;
    let role: Uuid = sqlx::query_scalar(
        "WITH added AS (INSERT INTO roles(key) VALUES ('invite_target') RETURNING id)
         INSERT INTO role_permissions(role_id,permission)
         SELECT id,'admin.access' FROM added RETURNING role_id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let routes = mail_routes(pool, true);
    let inviter = staff_browser(pool, "platform_admin").await;
    let viewer = staff_browser(pool, "invite_target").await;
    let form = |lang: &str| format!("email={lang}%40example.test&role={role}&days=2");

    let off = mail_routes(pool, false);
    for path in ["/admin", "/admin/roles", INVITATIONS] {
        let response = inviter.send(&off, path, "pl", None).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!html(response).await.contains(INVITATIONS));
    }
    assert_eq!(
        inviter
            .post(&off, INVITATIONS, "pl", &form("pl"))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        viewer
            .post(&routes, INVITATIONS, "pl", &form("pl"))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        inviter
            .send(&routes, INVITATIONS, "en", Some(form("en")))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(
        inviter
            .page(&routes, "/admin/roles", "pl")
            .await
            .contains(INVITATIONS)
    );
    if ready {
        let bad_input = format!("email=bad-address&role={role}&days=2");
        assert_eq!(
            inviter
                .post(&routes, INVITATIONS, "en", &bad_input)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    for lang in ["pl", "en"] {
        let list = inviter.page(&routes, INVITATIONS, lang).await;
        let keyed = format!("{}&request_key={}", form(lang), Uuid::now_v7());
        let response = inviter.post(&routes, INVITATIONS, lang, &keyed).await;
        assert_eq!(
            response.status(),
            if ready {
                StatusCode::SEE_OTHER
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        );
        assert_eq!(list.contains("name=\"email\""), ready);
        assert_eq!(
            list.contains(&text(lang, "invite-service-unavailable")),
            !ready
        );
        if ready {
            assert_eq!(
                response.headers()[header::LOCATION],
                "/admin/roles/invitations?result=created"
            );
            for retry in [&keyed, &form(lang)] {
                let response = inviter.post(&routes, INVITATIONS, lang, retry).await;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_eq!(
                    response.headers()[header::LOCATION],
                    "/admin/roles/invitations?result=created"
                );
            }
            let competing = format!("{}&request_key={}", form(lang), Uuid::now_v7());
            assert_eq!(
                inviter
                    .post(&routes, INVITATIONS, lang, &competing)
                    .await
                    .status(),
                StatusCode::CONFLICT
            );
            let pending = inviter.page(&routes, INVITATIONS, lang).await;
            assert!(pending.contains(&format!("{lang}@example.test")));
        } else {
            assert!(
                html(response)
                    .await
                    .contains(&text(lang, "invite-service-unavailable"))
            );
        }
    }
    let durable: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM staff_invitations WHERE inviter=$1),
                (SELECT count(*) FROM staff_invitations i JOIN outbox o
                 ON o.idempotency_key=i.id::text AND o.payload->>'invitation'=i.id::text
                 WHERE i.inviter=$1 AND o.kind='email.staff_invitation' AND o.state='pending'
                   AND i.email=i.locale || '@example.test'),
                (SELECT count(*) FROM audit_log WHERE actor=$1 AND action='rbac.invitation.created')",
    )
    .bind(inviter.account)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(durable, if ready { (2, 2, 2) } else { (0, 0, 0) });
    let owner_export = inviter.export(pool).await;
    let invitations = owner_export["staff_invitations"].as_array().unwrap();
    assert_eq!(invitations.len(), if ready { 2 } else { 0 });
    for invitation in invitations {
        assert!(invitation.get("email").is_none() && invitation.get("token_hash").is_none());
    }
    if ready {
        use crate::rbac::staff::{self, InvitationKey};
        let mail = oteryn_notify::smtp::AccountMail::configured().unwrap();
        let key = InvitationKey::configured().unwrap();
        let jobs = oteryn_db::outbox::claim(pool, 10, 30).await.unwrap();
        assert_eq!(jobs.len(), 2);
        for job in jobs {
            assert_eq!(job.kind, staff::MAIL_JOB);
            let payload: serde_json::Value = serde_json::from_str(&job.payload).unwrap();
            let id = serde_json::from_value(payload["invitation"].clone()).unwrap();
            let message = staff::mail(pool, &key, id, &mail.origin)
                .await
                .unwrap()
                .unwrap();
            let locale = message.recipient.split_once('@').unwrap().0;
            assert!(
                message
                    .body
                    .contains(&format!("/{locale}/staff-invitation?token="))
            );
        }
    }
    db.close().await;
}
