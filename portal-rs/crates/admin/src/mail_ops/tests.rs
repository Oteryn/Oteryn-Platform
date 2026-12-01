#![allow(clippy::unwrap_used)]

use super::{Cursor, Filters, store};
use crate::{
    rbac::{Authorizer, CheckContext, MutationAuthorization},
    web::{PanelConfig, PortalIdentity},
};
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    middleware,
    response::Response,
    routing::get,
};
use oteryn_db::outbox;
use oteryn_web::session::{self, BrowserSession, SessionLayer};
use sqlx::{
    AssertSqlSafe, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

#[test]
fn validates_filter_fields_and_calendar_range() {
    for raw in [
        "state=done",
        "kind=commerce.refund",
        "from=2026-02-29",
        "from=2026-12-01&to=2026-11-30",
        "from=2026-1-01",
        "recipient=look%20up%40example.test",
        "recipient=example.test",
    ] {
        let mut filters = serde_urlencoded::from_str::<Filters>(raw).unwrap();
        assert!(filters.validate().is_err(), "{raw}");
    }
    let mut valid = serde_urlencoded::from_str::<Filters>(
        "state=failed&kind=notify.news&from=2028-02-29&to=2028-02-29&recipient=Player%40Example.Test",
    )
    .unwrap();
    valid.validate().unwrap();
    assert_eq!(valid.recipient, "player@example.test");
    assert!(serde_urlencoded::from_str::<Filters>("after=invalid").is_err());
}

#[test]
fn localized_filter_round_trips_with_the_admin_language() {
    for lang in ["pl", "en"] {
        let query = format!("lang={lang}&state=failed");
        let mut filters = serde_urlencoded::from_str::<Filters>(&query).unwrap();
        filters.validate().unwrap();
        assert_eq!(filters.query().unwrap(), query);
    }
    assert!(serde_urlencoded::from_str::<Filters>("lang=de").is_err());
    assert!(serde_urlencoded::from_str::<Filters>("lang=pl&unknown=value").is_err());
}

fn mail_router(pool: &PgPool, enabled: bool) -> Router {
    let identity = PortalIdentity::configured_from(pool.clone(), &|key| {
        (key == "OTERYN_MFA_KEY").then(|| "07".repeat(32))
    });
    crate::web::router(
        pool.clone(),
        PanelConfig {
            admin_panel: enabled,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity,
    )
}

async fn mail_session(pool: &PgPool, admin: bool) -> (Uuid, String) {
    let actor: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
         VALUES(uuidv7()::text || '@example.test','fixture','en','active',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    if admin {
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id)
             SELECT $1,id FROM roles WHERE key='platform_admin'",
        )
        .bind(actor)
        .execute(pool)
        .await
        .unwrap();
    } else {
        sqlx::query(
            "WITH reader AS (INSERT INTO roles(key) VALUES ('mail_reader') RETURNING id),
             grants AS (
                 INSERT INTO role_permissions(role_id,permission)
                 SELECT id,unnest(ARRAY['admin.access','mail.outbox.view']) FROM reader
             )
             INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM reader",
        )
        .bind(actor)
        .execute(pool)
        .await
        .unwrap();
    }
    let fixture_pool = pool.clone();
    let login = Router::new()
        .route(
            "/",
            get(
                move |Extension(session): Extension<BrowserSession>| async move {
                    crate::test_staff_authenticate(&fixture_pool, &session, actor)
                        .await
                        .unwrap();
                },
            ),
        )
        .layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            session::middleware,
        ));
    let response = login.oneshot(Request::new(Body::empty())).await.unwrap();
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    (actor, cookie)
}

async fn mail_job(pool: &PgPool, kind: &str, failed: bool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO outbox(kind,payload,idempotency_key,attempts,last_error,run_after,created_at)
         VALUES($1,'{}',uuidv7()::text,$2,$3,now()+interval '1 day',now()-interval '2 days')
         RETURNING id",
    )
    .bind(kind)
    .bind(i32::from(failed))
    .bind(failed.then_some("email delivery failed"))
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn mail_get(app: &Router, cookie: &str, uri: &str) -> Response {
    app.clone()
        .oneshot(
            Request::get(uri)
                .header("host", "staff.test")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn html(response: Response) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    String::from_utf8(
        to_bytes(response.into_body(), 100_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

fn hidden<'a>(html: &'a str, name: &str) -> Option<&'a str> {
    html.split_once(&format!("name=\"{name}\" value=\""))
        .and_then(|(_, tail)| tail.split_once('"'))
        .map(|(value, _)| value)
}

fn job_fields(page: &str, job: Uuid) -> Vec<(&'static str, &str)> {
    let (_, row) = page.split_once(&format!("data-job-id=\"{job}\"")).unwrap();
    let (row, _) = row.split_once("</article>").unwrap();
    ["id", "attempts", "filters", "_csrf", "request_id"]
        .into_iter()
        .filter_map(|name| hidden(row, name).map(|value| (name, value)))
        .collect()
}

async fn mail_post(app: &Router, cookie: &str, action: &str, fields: &[(&str, &str)]) -> Response {
    app.clone()
        .oneshot(
            Request::post(format!("/admin/mail-outbox/{action}"))
                .header("host", "staff.test")
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, "https://staff.test")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string(fields).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

fn receipt(response: &Response) -> &str {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    response.headers()[header::LOCATION].to_str().unwrap()
}

async fn mail_audit(pool: &PgPool, actor: Uuid, job: Uuid) -> Vec<(String, Uuid)> {
    sqlx::query_as(
        "SELECT action,request_id FROM audit_log WHERE actor=$1 AND target=$2 ORDER BY id",
    )
    .bind(actor)
    .bind(job.to_string())
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn staff_retry_replays_across_worker_lease_and_router_restart() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    let (actor, cookie) = mail_session(&pool, true).await;
    let app = mail_router(&pool, true);
    let job = mail_job(&pool, "email.verify", true).await;
    let path = "/admin/mail-outbox?lang=en";
    let page = html(mail_get(&app, &cookie, path).await).await;
    let fields = job_fields(&page, job);

    let (first, replay) = tokio::join!(
        mail_post(&app, &cookie, "retry", &fields),
        mail_post(&app, &cookie, "retry", &fields),
    );
    let location = receipt(&first);
    assert_eq!(receipt(&replay), location);
    let request_id = fields
        .iter()
        .find(|(name, _)| *name == "request_id")
        .unwrap()
        .1;
    assert_eq!(location, format!("{path}&receipt={request_id}"));
    assert_eq!(
        mail_audit(&pool, actor, job).await,
        [("mail.outbox.retried".into(), request_id.parse().unwrap())]
    );
    let updated = html(mail_get(&app, &cookie, location).await).await;
    assert!(updated.contains("Jobs updated · 1"));
    assert!(updated.contains(&format!("data-job-id=\"{job}\" data-state=\"pending\"")));
    assert!(updated.contains("data-count=\"pending-7d\">1"));

    // Use an independent pool for the worker and for the new panel instance.
    let options: PgConnectOptions = std::env::var("PORTAL_TEST_DATABASE_URL")
        .unwrap()
        .parse()
        .unwrap();
    let restarted_pool = PgPool::connect_with(options.database(&database))
        .await
        .unwrap();
    let claimed = outbox::claim(&restarted_pool, 1, 60).await.unwrap();
    assert_eq!((claimed[0].id, claimed[0].attempts), (job, 2));
    let restarted = mail_router(&restarted_pool, true);
    let replay = mail_post(&restarted, &cookie, "retry", &fields).await;
    assert_eq!(receipt(&replay), location);
    sqlx::query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
        .bind(job)
        .execute(&restarted_pool)
        .await
        .unwrap();
    let recovered = outbox::claim(&restarted_pool, 1, 60).await.unwrap();
    assert_eq!((recovered[0].id, recovered[0].attempts), (job, 3));
    assert!(
        !outbox::finish(&restarted_pool, &claimed[0], None, false)
            .await
            .unwrap()
    );
    assert!(
        outbox::finish(
            &restarted_pool,
            &recovered[0],
            Some("email delivery failed"),
            false
        )
        .await
        .unwrap()
    );
    let scheduled_retry = || {
        sqlx::query_scalar::<_, time::OffsetDateTime>("SELECT run_after FROM outbox WHERE id=$1")
            .bind(job)
            .fetch_one(&restarted_pool)
    };
    let run_after = scheduled_retry().await.unwrap();
    let replay = mail_post(&restarted, &cookie, "retry", &fields).await;
    assert_eq!(receipt(&replay), location);
    assert_eq!(mail_audit(&pool, actor, job).await.len(), 1);
    assert_eq!(scheduled_retry().await.unwrap(), run_after);

    let fresh_page = html(mail_get(&restarted, &cookie, path).await).await;
    assert!(fresh_page.contains(&format!("data-job-id=\"{job}\" data-state=\"failed\"")));
    let fresh = mail_post(&restarted, &cookie, "retry", &job_fields(&fresh_page, job)).await;
    assert_ne!(receipt(&fresh), location);
    assert_eq!(mail_audit(&pool, actor, job).await.len(), 2);
    restarted_pool.close().await;
    drop_database(root, pool, database).await;
}

#[tokio::test]
async fn staff_cancel_replays_after_rollback_and_checks_form_and_permissions() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    let (actor, cookie) = mail_session(&pool, true).await;
    let app = mail_router(&pool, true);
    let job = mail_job(&pool, "email.verify", false).await;
    let other = mail_job(&pool, "email.verify", false).await;
    let path = "/admin/mail-outbox?lang=pl";
    let page = html(mail_get(&app, &cookie, path).await).await;
    let fields = job_fields(&page, job);
    let without_csrf: Vec<_> = fields
        .iter()
        .copied()
        .filter(|(name, _)| *name != "_csrf")
        .collect();
    assert_eq!(
        mail_post(&app, &cookie, "cancel", &without_csrf)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let disabled = mail_router(&pool, false).fallback(|| async { "public page" });
    for path in ["/admin", path] {
        let response = mail_get(&disabled, &cookie, path).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
    }
    for action in ["retry", "cancel", "retry-kind"] {
        assert_eq!(
            mail_post(&disabled, &cookie, action, &fields)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        html(mail_get(&disabled, &cookie, "/").await).await,
        "public page"
    );
    assert!(
        html(mail_get(&app, &cookie, "/admin").await)
            .await
            .contains("href=\"/admin/mail-outbox\"")
    );

    sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT test_refuse_cancel CHECK (action <> 'mail.outbox.cancelled')")
        .execute(&pool).await.unwrap();
    assert_eq!(
        mail_post(&app, &cookie, "cancel", &fields).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(mail_audit(&pool, actor, job).await.is_empty());
    let page_after_rollback = html(mail_get(&app, &cookie, path).await).await;
    assert!(page_after_rollback.contains(&format!("data-job-id=\"{job}\" data-state=\"pending\"")));
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT test_refuse_cancel")
        .execute(&pool)
        .await
        .unwrap();

    let first = mail_post(&app, &cookie, "cancel", &fields).await;
    let location = receipt(&first);
    let replay = mail_post(&app, &cookie, "cancel", &fields).await;
    assert_eq!(receipt(&replay), location);
    let request_id = fields
        .iter()
        .find(|(name, _)| *name == "request_id")
        .unwrap()
        .1;
    assert_eq!(location, format!("{path}&receipt={request_id}"));
    assert_eq!(
        mail_audit(&pool, actor, job).await,
        [("mail.outbox.cancelled".into(), request_id.parse().unwrap())]
    );
    let updated = html(mail_get(&app, &cookie, location).await).await;
    assert!(updated.contains("Zaktualizowane zadania · 1"));
    assert!(updated.contains(&format!("data-job-id=\"{job}\" data-state=\"cancelled\"")));
    assert!(updated.contains("data-count=\"cancelled-7d\">1"));
    assert!(outbox::claim(&pool, 1, 60).await.unwrap().is_empty());
    let health = mail_get(&app, &cookie, "/admin/system/data").await;
    assert_eq!(health.status(), StatusCode::OK);
    let health: serde_json::Value =
        serde_json::from_slice(&to_bytes(health.into_body(), 100_000).await.unwrap()).unwrap();
    assert_eq!(health["outbox"]["value"]["backlog"], 1);

    let other_id = other.to_string();
    let nil_id = Uuid::nil().to_string();
    for (field, value, status) in [
        ("id", other_id.as_str(), StatusCode::CONFLICT),
        ("attempts", "1", StatusCode::CONFLICT),
        ("request_id", nil_id.as_str(), StatusCode::BAD_REQUEST),
    ] {
        let changed: Vec<_> = fields
            .iter()
            .map(|&(name, old)| (name, if name == field { value } else { old }))
            .collect();
        assert_eq!(
            mail_post(&app, &cookie, "cancel", &changed).await.status(),
            status
        );
    }
    let without_request_id: Vec<_> = fields
        .iter()
        .copied()
        .filter(|(name, _)| *name != "request_id")
        .collect();
    assert_eq!(
        mail_post(&app, &cookie, "cancel", &without_request_id)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(mail_audit(&pool, actor, other).await.is_empty());
    let (_, reader) = mail_session(&pool, false).await;
    let reader_page = html(mail_get(&app, &reader, location).await).await;
    assert!(!reader_page.contains("Zaktualizowane zadania ·"));
    assert!(!reader_page.contains("action=\"/admin/mail-outbox/cancel\""));
    let reader_csrf = hidden(&reader_page, "_csrf");
    assert!(reader_csrf.is_none(), "read-only staff have no POST forms");
    // Use the reader's actual session token so this exercises RBAC after CSRF.
    let csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=sha256($1::bytea)")
            .bind(reader.split_once('=').unwrap().1.as_bytes())
            .fetch_one(&pool)
            .await
            .unwrap();
    let reader_fields: Vec<_> = fields
        .iter()
        .map(|&(name, value)| (name, if name == "_csrf" { &csrf } else { value }))
        .collect();
    assert_eq!(
        mail_post(&app, &reader, "cancel", &reader_fields)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    drop_database(root, pool, database).await;
}

#[tokio::test]
async fn staff_batch_replay_refuses_a_receipt_from_another_action() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    let (actor, cookie) = mail_session(&pool, true).await;
    let app = mail_router(&pool, true);
    let single = mail_job(&pool, "email.account_exists", false).await;
    let batch = mail_job(&pool, "email.account_exists", true).await;
    let page = html(mail_get(&app, &cookie, "/admin/mail-outbox?lang=en").await).await;
    let first = mail_post(&app, &cookie, "cancel", &job_fields(&page, single)).await;
    let single_location = receipt(&first);
    let (_, single_id) = single_location.split_once("receipt=").unwrap();
    let (_, batch_form) = page
        .split_once("action=\"/admin/mail-outbox/retry-kind\"")
        .unwrap();
    let fields = |request_id| {
        [
            ("kind", "email.account_exists"),
            ("_csrf", hidden(batch_form, "_csrf").unwrap()),
            ("filters", "lang=en"),
            ("request_id", request_id),
        ]
    };
    assert_eq!(
        mail_post(&app, &cookie, "retry-kind", &fields(single_id))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert!(mail_audit(&pool, actor, batch).await.is_empty());

    let batch_id = hidden(batch_form, "request_id").unwrap();
    let fields = fields(batch_id);
    let (first, replay) = tokio::join!(
        mail_post(&app, &cookie, "retry-kind", &fields),
        mail_post(&app, &cookie, "retry-kind", &fields),
    );
    assert_eq!(receipt(&replay), receipt(&first));
    assert_ne!(receipt(&first), single_location);
    assert_eq!(
        mail_audit(&pool, actor, batch).await,
        [(
            "mail.outbox.batch_retried".into(),
            batch_id.parse().unwrap()
        )]
    );
    let wrong_kind = [("kind", "email.verify"), fields[1], fields[2], fields[3]];
    assert_eq!(
        mail_post(&app, &cookie, "retry-kind", &wrong_kind)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let updated = html(mail_get(&app, &cookie, receipt(&first)).await).await;
    assert!(updated.contains("Jobs updated · 1"));
    assert!(updated.contains(&format!("data-job-id=\"{batch}\" data-state=\"pending\"")));
    drop_database(root, pool, database).await;
}

#[tokio::test]
async fn delivery_operations_respect_state_scope_and_batch_size() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    let actor: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
         VALUES('operator@example.test','fixture','en','active',now()) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('mail_operator') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(actor)
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission) VALUES
        ($1,'admin.access'),($1,'mail.outbox.view'),($1,'mail.outbox.retry'),($1,'mail.outbox.retry_batch')",
    )
    .bind(role)
    .execute(&pool)
    .await
    .unwrap();
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(crate::test_staff::proof(&pool, actor).await.unwrap()),
    };
    let auth = MutationAuthorization::new(Arc::new(Authorizer::new(
        pool.clone(),
        PortalIdentity::configured_from(pool.clone(), &|_| None),
    )));
    sqlx::query(
        "INSERT INTO outbox(kind,payload,idempotency_key,attempts,last_error,created_at)
         SELECT 'email.account_exists',jsonb_build_object('email','recipient@example.test'), 'fixture-' || n,
             2,'verification delivery failed',now() - make_interval(hours => n)
         FROM generate_series(1,55) n",
    )
    .execute(&pool)
    .await
    .unwrap();
    let pending: Uuid = sqlx::query_scalar(
        "INSERT INTO outbox(kind,payload,idempotency_key) VALUES('email.verify','{}','pending') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    let counts = store::counts(&pool).await.unwrap();
    let failed = counts.iter().find(|row| row.state == "failed").unwrap();
    assert_eq!((failed.day, failed.week), (23, 55));
    assert_eq!(
        counts.iter().find(|row| row.state == "sent").unwrap().week,
        0
    );
    let filters = Filters {
        recipient: "recipient@example.test".into(),
        state: "failed".into(),
        ..Filters::default()
    };
    let masked = store::list(&pool, &filters, false).await.unwrap();
    assert_eq!(masked.len(), store::PAGE_SIZE + 1);
    assert!(masked[0].has_recipient);
    assert_eq!(masked[0].recipient, None);
    assert_eq!(
        store::list(&pool, &filters, true).await.unwrap()[0]
            .recipient
            .as_deref(),
        Some("recipient@example.test")
    );
    let last_on_page = &masked[store::PAGE_SIZE - 1];
    let later_page = Filters {
        state: "failed".into(),
        after: Some(Cursor {
            created_at: last_on_page.created_at,
            id: last_on_page.id,
        }),
        ..Filters::default()
    };
    let query = later_page.query().unwrap();
    let later_page: Filters = serde_urlencoded::from_str(&query).unwrap();
    sqlx::query("DELETE FROM outbox WHERE id=$1")
        .bind(last_on_page.id)
        .execute(&pool)
        .await
        .unwrap();
    let older = store::list(&pool, &later_page, false).await.unwrap();
    assert_eq!(older.len(), 15);
    assert_eq!(older[0].id, masked[store::PAGE_SIZE].id);

    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Cancel(pending, 0),
            Uuid::now_v7()
        )
        .await,
        Err(super::Error::Authorization(crate::rbac::Error::Denied))
    ));
    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Retry(pending, 0),
            Uuid::now_v7()
        )
        .await,
        Err(super::Error::Conflict)
    ));
    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::RetryKind("commerce.refund"),
            Uuid::now_v7()
        )
        .await,
        Err(super::Error::Invalid)
    ));
    let request_id = Uuid::now_v7();
    let batch = || {
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::RetryKind("email.account_exists"),
            request_id,
        )
    };
    let count = batch().await.unwrap();
    assert_eq!(count, store::BATCH_LIMIT);
    assert_eq!(batch().await.unwrap(), count);
    assert_eq!(
        store::changed(&pool, actor, request_id).await.unwrap(),
        Some(count)
    );
    assert_eq!(
        store::changed(&pool, actor, Uuid::now_v7()).await.unwrap(),
        None
    );
    let audited: (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT request_id) FROM audit_log
         WHERE actor=$1 AND action='mail.outbox.batch_retried' AND after->>'attempts'='2'",
    )
    .bind(actor)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audited, (i64::from(count), 1));
    let last = store::list(&pool, &filters, false).await.unwrap();
    assert_eq!(last.len(), 4);
    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Retry(last[0].id, 1),
            Uuid::now_v7()
        )
        .await,
        Err(super::Error::Conflict)
    ));
    assert_eq!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Retry(last[0].id, 2),
            Uuid::now_v7()
        )
        .await
        .unwrap(),
        1
    );

    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'mail.outbox.cancel')")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Cancel(pending, 0),
            Uuid::now_v7()
        )
        .await
        .unwrap(),
        1
    );
    let state: String = sqlx::query_scalar("SELECT state FROM admin_mail_outbox WHERE id=$1")
        .bind(pending)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "cancelled");
    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Cancel(pending, 0),
            Uuid::now_v7()
        )
        .await,
        Err(super::Error::Conflict)
    ));

    // The view derives the visible kind from the message template or category.
    sqlx::query(
        "WITH mail AS (
            INSERT INTO email_outbox(account_id,category,recipient,subject,text_body,html_body,
                unsubscribe_url,template_kind,journal_reminder_intent)
            VALUES
              ($1,'forum','reader@example.test','fixture','fixture','fixture',NULL,NULL,NULL),
              ($1,'operational','reader@example.test','fixture','fixture','fixture','fixture',NULL,NULL),
              ($1,'journal_reminder','reader@example.test','fixture','fixture','fixture','fixture',
                'journal-reminder',uuidv7())
            RETURNING id
         )
         INSERT INTO outbox(kind,payload,idempotency_key,last_error)
         SELECT 'notify.email',to_jsonb(id),id::text,'delivery failed' FROM mail",
    )
    .bind(actor)
    .execute(&pool)
    .await
    .unwrap();
    for kind in ["notify.forum", "notify.journal-reminder"] {
        let mut filters = Filters {
            kind: kind.into(),
            ..Filters::default()
        };
        filters.validate().unwrap();
        let jobs = store::list(&pool, &filters, true).await.unwrap();
        assert_eq!(jobs.len(), 1, "{kind}");
        assert_eq!(jobs[0].kind, kind);
        assert_eq!(
            store::apply(
                &pool,
                context,
                &auth,
                store::Action::RetryKind(kind),
                Uuid::now_v7()
            )
            .await
            .unwrap(),
            1,
        );
    }
    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::RetryKind("notify.operational"),
            Uuid::now_v7(),
        )
        .await,
        Err(super::Error::Invalid)
    ));

    // Seed the active bucket in one statement to avoid timing a burst of requests.
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
         SELECT 'mail-outbox-batch',sha256(uuid_send($1)),window_start,5
         FROM (VALUES (date_trunc('minute',now())), (date_trunc('minute',now()) + interval '1 min')) w(window_start)",
    )
    .bind(actor)
    .execute(&pool)
    .await
    .unwrap();
    assert!(matches!(
        store::charge(&pool, actor, store::Quota::Batch).await,
        Err(super::Error::Limited(1..=60))
    ));
    store::charge(&pool, actor, store::Quota::Change)
        .await
        .unwrap();

    drop_database(root, pool, database).await;
}

async fn test_database() -> (PgPool, PgPool, String) {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").unwrap();
    let root = PgPool::connect(&url).await.unwrap();
    let database = format!("mail_ops_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {database}")))
        .execute(&root)
        .await
        .unwrap();
    let options: PgConnectOptions = url.parse().unwrap();
    let pool = PgPoolOptions::new()
        .connect_with(options.database(&database))
        .await
        .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    (root, pool, database)
}

async fn drop_database(root: PgPool, pool: PgPool, database: String) {
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE {database}")))
        .execute(&root)
        .await
        .unwrap();
}

async fn closed_account(pool: &PgPool) -> (Uuid, Uuid) {
    sqlx::query_as(
        "WITH subject AS (
            INSERT INTO accounts(email,password_hash,locale,status)
            VALUES('terminated+' || uuidv7()::text,'!closed','en','closed') RETURNING id
         )
         INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at)
         SELECT id,now()-interval '60 days',now()-interval '31 days',now()-interval '31 days'
         FROM subject RETURNING account_id,id",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn retention_waits_for_every_mail_lease_and_prevents_a_new_claim() {
    use oteryn_db::outbox;

    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    for kind in [
        "email.verify",
        "email.password-reset",
        "notify.email",
        "notify.operational",
    ] {
        let (account, closure) = closed_account(&pool).await;
        let job_id: Uuid = if kind.starts_with("notify.") {
            sqlx::query_scalar(
                "WITH mail AS (
                    INSERT INTO email_outbox(account_id,category,recipient,subject,text_body,html_body,
                        unsubscribe_url)
                    VALUES($1,$2,'recipient@example.test','fixture','fixture','fixture','fixture')
                    RETURNING id
                 )
                 INSERT INTO outbox(kind,payload,idempotency_key)
                 SELECT 'notify.email',to_jsonb(id),id::text FROM mail RETURNING id",
            )
            .bind(account)
            .bind(if kind == "notify.email" { "news" } else { "operational" })
            .fetch_one(&pool)
            .await
            .unwrap()
        } else {
            sqlx::query_scalar(
                "INSERT INTO outbox(kind,payload,idempotency_key)
                 VALUES($1,jsonb_build_object('account_id',$2::uuid),$2::text) RETURNING id",
            )
            .bind(kind)
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        if kind == "notify.operational" {
            sqlx::query(
                "WITH campaign AS (
                    INSERT INTO operational_mail_campaigns(id,author,audience,subject_pl,body_pl,
                        subject_en,body_en)
                    VALUES(uuidv7(),uuidv7(),'all','fixture','fixture','fixture','fixture') RETURNING id
                 )
                 INSERT INTO operational_mail_recipients(campaign_id,account_id,locale,address_digest,
                    verified_at,consent_at,mail_id,job_id)
                 SELECT campaign.id,$1,'en',sha256('fixture'::bytea),now(),now(),mail.id,$2
                 FROM campaign CROSS JOIN email_outbox mail WHERE account_id=$1",
            )
            .bind(account)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        }
        let dispose =
            || sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)").bind(closure);
        let mut tx = pool.begin().await.unwrap();
        assert!(dispose().fetch_one(&mut *tx).await.unwrap(), "{kind}");
        assert!(
            outbox::claim(&pool, 1, 60).await.unwrap().is_empty(),
            "{kind}"
        );
        tx.rollback().await.unwrap();

        // A claim transaction can own the row before its lease is visible.
        let mut claiming = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM outbox WHERE id=$1 FOR UPDATE")
            .bind(job_id)
            .execute(&mut *claiming)
            .await
            .unwrap();
        assert!(!dispose().fetch_one(&pool).await.unwrap(), "{kind}");
        claiming.rollback().await.unwrap();

        let jobs = outbox::claim(&pool, 1, 60).await.unwrap();
        assert_eq!(jobs.len(), 1, "{kind}");
        let job = &jobs[0];
        assert_eq!(job.id, job_id);
        assert!(!dispose().fetch_one(&pool).await.unwrap(), "{kind}");
        assert!(outbox::renew(&pool, job, 60).await.unwrap(), "{kind}");
        assert!(
            outbox::finish(&pool, job, None, false).await.unwrap(),
            "{kind}"
        );
        assert!(dispose().fetch_one(&pool).await.unwrap(), "{kind}");
        assert!(!dispose().fetch_one(&pool).await.unwrap(), "{kind}");
        assert!(
            !sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT FROM outbox WHERE id=$1)")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap(),
            "{kind}"
        );
    }
    drop_database(root, pool, database).await;
}

#[tokio::test]
async fn retention_erases_account_exists_recipient_after_delivery() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    let (account, closure) = closed_account(&pool).await;
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO outbox(kind,payload,idempotency_key)
         VALUES('email.account_exists',jsonb_build_object('account_id',$1::uuid,'email',
         'recipient@example.test'),$1::text) RETURNING id",
    )
    .bind(account)
    .fetch_one(&pool)
    .await
    .unwrap();
    let filters = Filters {
        kind: "email.account_exists".into(),
        ..Filters::default()
    };
    let rows = store::list(&pool, &filters, true).await.unwrap();
    assert_eq!(rows[0].recipient.as_deref(), Some("recipient@example.test"));
    let dispose =
        || sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)").bind(closure);
    let jobs = oteryn_db::outbox::claim(&pool, 1, 60).await.unwrap();
    assert_eq!(jobs[0].id, job);
    assert!(!dispose().fetch_one(&pool).await.unwrap());
    assert!(
        oteryn_db::outbox::finish(&pool, &jobs[0], None, false)
            .await
            .unwrap()
    );
    assert!(dispose().fetch_one(&pool).await.unwrap());
    assert!(store::list(&pool, &filters, true).await.unwrap().is_empty());

    // Simulate a closure disposed by the previous migration.
    let (account, closure) = closed_account(&pool).await;
    sqlx::query(
        "INSERT INTO outbox(kind,payload,idempotency_key,state)
         VALUES('email.account_exists',jsonb_build_object('account_id',$1::uuid,'email',
         'recipient@example.test'),$1::text,'done')",
    )
    .bind(account)
    .execute(&pool)
    .await
    .unwrap();
    let disposal_audit = || {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT disposal_audit_id FROM account_terminations WHERE id=$1",
        )
        .bind(closure)
        .fetch_one(&pool)
    };
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account_records($1)")
            .bind(closure)
            .fetch_one(&pool)
            .await
            .unwrap()
    );
    let original_audit = disposal_audit().await.unwrap();
    assert_eq!(store::list(&pool, &filters, true).await.unwrap().len(), 1);
    let dispose =
        || sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)").bind(closure);
    assert!(dispose().fetch_one(&pool).await.unwrap());
    assert!(store::list(&pool, &filters, true).await.unwrap().is_empty());
    assert!(!dispose().fetch_one(&pool).await.unwrap());
    assert_eq!(disposal_audit().await.unwrap(), original_audit);
    drop_database(root, pool, database).await;
}

#[tokio::test]
async fn verified_legacy_erasure_targets_only_pre_closure_invitations_and_attempts() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    let (_, closure) = closed_account(&pool).await;
    let attempts: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
        "WITH inviter AS (
            INSERT INTO accounts(email,password_hash,locale,status)
            VALUES('inviter@example.test','fixture','en','active') RETURNING id
         ), invitations AS (
            INSERT INTO referral_email_invitations(inviter_id,recipient,kind,created_at)
            SELECT inviter.id,recipient,kind,created_at FROM inviter CROSS JOIN (VALUES
              ('former@example.test','new',now()-interval '32 days'),
              ('former@example.test','returning',now()-interval '29 days'),
              ('unrelated@example.test','new',now()-interval '32 days')
            ) AS mail(recipient,kind,created_at) RETURNING id,inviter_id,recipient,kind
         ), attempts AS (
             INSERT INTO referral_email_attempts(invitation_id,inviter_id)
             SELECT id,inviter_id FROM invitations RETURNING id,invitation_id
         )
         SELECT i.id,i.recipient || ':' || i.kind,a.id
         FROM invitations i JOIN attempts a ON a.invitation_id=i.id ORDER BY 2",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let [old, later, unrelated]: &[_; 3] = attempts.as_slice().try_into().unwrap();
    assert_eq!(old.1, "former@example.test:new");
    assert_eq!(later.1, "former@example.test:returning");
    assert_eq!(unrelated.1, "unrelated@example.test:new");
    let staff: Uuid = sqlx::query_scalar(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,created_at,expires_at)
         SELECT a.id,'former@example.test',r.id,'en',sha256('fixture'::bytea),
             now()-interval '32 days',now()-interval '31 days'
         FROM accounts a CROSS JOIN roles r
         WHERE a.email='inviter@example.test' AND r.key='platform_admin' RETURNING id",
    ).fetch_one(&pool).await.unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)")
            .bind(closure)
            .fetch_one(&pool)
            .await
            .unwrap()
    );
    let erase = || {
        sqlx::query_scalar::<_, i64>("SELECT platform_erase_legacy_invitations($1,$2,$3)")
            .bind(closure)
            .bind(vec![old.0, later.0])
            .bind(vec![staff])
    };
    assert_eq!(erase().fetch_one(&pool).await.unwrap(), 2);
    assert_eq!(erase().fetch_one(&pool).await.unwrap(), 0);
    let survivors: Vec<String> = sqlx::query_scalar(
        "SELECT recipient || ':' || kind FROM referral_email_invitations ORDER BY lower(recipient)",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        survivors,
        [
            "former@example.test:returning",
            "unrelated@example.test:new"
        ]
    );
    let remaining: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM referral_email_attempts ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let mut expected = [later.2, unrelated.2];
    expected.sort();
    assert_eq!(remaining, expected);
    assert!(!sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT FROM staff_invitations WHERE id=$1)",
    ).bind(staff).fetch_one(&pool).await.unwrap());
    drop_database(root, pool, database).await;
}
