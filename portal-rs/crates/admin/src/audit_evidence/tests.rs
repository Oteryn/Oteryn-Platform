#![allow(clippy::unwrap_used)]

use super::*;
use crate::{
    audit::control_tests::{close, database},
    rbac::Permission,
};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

struct Auditor(bool);

impl rbac::MutationCheck for Auditor {
    fn check<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: CheckContext,
        permission: Permission,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), rbac::Error>> + Send + 'a>> {
        Box::pin(async move {
            if self.0 || permission == Permission::Access {
                Ok(())
            } else {
                Err(rbac::Error::Denied)
            }
        })
    }
}

#[test]
fn canonical_calendar_day_and_form() {
    assert!(parse_day("2028-02-29").is_ok());
    for value in [
        "2026-02-29",
        "2026-1-01",
        "20261123",
        "2026-11-23 ",
        "0000-01-01",
    ] {
        assert!(matches!(parse_day(value), Err(Error::Invalid)), "{value}");
    }
    assert!(serde_urlencoded::from_str::<ExportForm>("day=2026-11-23&day=2026-11-24").is_err());
    assert!(serde_urlencoded::from_str::<ExportForm>("day=2026-11-23&actor=someone").is_err());
}

#[tokio::test]
async fn daily_evidence_lifecycle() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let Some((pool, root, schema)) = database().await else {
        return;
    };
    let (day, second_day, today, expired): (String, String, String, String) = sqlx::query_as(
        "SELECT (utc-1)::text, (utc-2)::text, utc::text, (utc-91)::text
         FROM (SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date AS utc) dates",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let missing_entry = sqlx::query(
        "INSERT INTO audit_evidence_records (id, day, digest)
         VALUES (uuidv7(), $1::text::date, sha256('fixture'::bytea))",
    )
    .bind(&day)
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(
        missing_entry
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("23503")
    );
    let account = Uuid::now_v7();
    let actor = CheckContext::new(account);
    let request = Uuid::now_v7();
    let sql = "INSERT INTO audit_log (actor, action, target, before, after, request_id, created_at)
               VALUES ($1, 'test.action', 'test-target', '{\"private\":true}', '{}', $2,
                       $3::text::date::timestamp AT TIME ZONE 'UTC')
               RETURNING evidence_day::text";
    let assigned: String = sqlx::query_scalar(sql)
        .bind(account)
        .bind(request)
        .bind(&day)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(assigned, day);
    assert!(matches!(
        store::export(&pool, &Auditor(false), actor, &day).await,
        Err(Error::Authorization(rbac::Error::Denied))
    ));
    for invalid_day in [&today, &expired] {
        assert!(matches!(
            store::export(&pool, &Auditor(true), actor, invalid_day).await,
            Err(Error::OutsideWindow)
        ));
    }
    let first = store::export(&pool, &Auditor(true), actor, &day)
        .await
        .unwrap();
    let evidence: Value = serde_json::from_slice(&first).unwrap();
    let entry = &evidence["entries"][0]["record"];
    assert_eq!(entry["actor"], account.to_string());
    assert_eq!(entry["request_id"], request.to_string());
    assert_eq!(entry["actor_kind"], "account");
    assert_eq!(entry["action"], "test.action");
    assert!(entry.get("before").is_none());
    assert_eq!(entry["before_digest"].as_str().unwrap().len(), 64);
    let assigned: String = sqlx::query_scalar(sql)
        .bind(account)
        .bind(Uuid::now_v7())
        .bind(&day)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(assigned, today);
    let second = store::export(&pool, &Auditor(true), actor, &day)
        .await
        .unwrap();
    assert_eq!(first, second);

    sqlx::query_scalar::<_, String>(sql)
        .bind(account)
        .bind(Uuid::nil())
        .bind(&second_day)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(matches!(
        store::export(&pool, &Auditor(true), actor, &second_day).await,
        Err(Error::Integrity)
    ));
    close(pool, root, schema).await;
}

#[tokio::test]
async fn daily_evidence_accepts_events_with_a_fixed_snapshot() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let Some((pool, root, schema)) = database().await else {
        return;
    };
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *writer)
        .await
        .unwrap();
    let (today, day): (String, String) = sqlx::query_as(
        "SELECT utc::text, (utc-1)::text
         FROM (SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date AS utc) dates",
    )
    .fetch_one(&mut *writer)
    .await
    .unwrap();
    let actor = CheckContext::new(Uuid::now_v7());
    let first = store::export(&pool, &Auditor(true), actor, &day)
        .await
        .unwrap();
    let event: (String, String) = sqlx::query_as(
        "INSERT INTO audit_log (action, target, before, after, request_id, created_at)
         VALUES ('test.action', 'test-target', '{}', '{}', uuidv7(),
                 $1::text::date::timestamp AT TIME ZONE 'UTC')
         RETURNING evidence_day::text, ((created_at AT TIME ZONE 'UTC')::date)::text",
    )
    .bind(&day)
    .fetch_one(&mut *writer)
    .await
    .unwrap();
    writer.commit().await.unwrap();
    assert_eq!(event, (today, day.clone()));
    let second = store::export(&pool, &Auditor(true), actor, &day)
        .await
        .unwrap();
    assert_eq!(first, second);
    close(pool, root, schema).await;
}

#[tokio::test]
async fn daily_export_requires_a_matching_seal() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let Some((pool, root, schema)) = database().await else {
        return;
    };
    let day: String = sqlx::query_scalar(
        "INSERT INTO audit_evidence_seals (day, head, entry_count)
         VALUES ((clock_timestamp() AT TIME ZONE 'UTC')::date - 1, sha256('fixture'::bytea), 2)
         RETURNING day::text",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(matches!(
        store::export(
            &pool,
            &Auditor(true),
            CheckContext::new(Uuid::now_v7()),
            &day
        )
        .await,
        Err(Error::Integrity)
    ));
    close(pool, root, schema).await;
}

#[tokio::test]
async fn oversized_day_remains_unsealed() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let Some((pool, root, schema)) = database().await else {
        return;
    };
    let (_, day) = store::window(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO audit_log (action, target, before, after, request_id, created_at)
         SELECT 'test.action', 'test-target', '{}', '{}', uuidv7(),
                $1::text::date::timestamp AT TIME ZONE 'UTC'
         FROM generate_series(1, 25001)",
    )
    .bind(&day)
    .execute(&pool)
    .await
    .unwrap();
    assert!(matches!(
        store::export(
            &pool,
            &Auditor(true),
            CheckContext::new(Uuid::now_v7()),
            &day
        )
        .await,
        Err(Error::Limit)
    ));
    let seals: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_evidence_seals")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(seals, 0);
    close(pool, root, schema).await;
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn evidence_browser(
    pool: &sqlx::PgPool,
    suffix: &str,
    role: &str,
) -> TestResult<(Uuid, String, String)> {
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
         VALUES ($1,'fixture','en','active',now()) RETURNING id",
    )
    .bind(format!("{suffix}@example.test"))
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
    )
    .bind(account)
    .bind(role)
    .execute(pool)
    .await?;
    let (proof, cookie) = crate::test_staff::proof_with_cookie(pool, account).await?;
    let csrf: String = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
        .bind(proof.session_hash.as_slice())
        .fetch_one(pool)
        .await?;
    Ok((account, cookie, csrf))
}

fn evidence_routes(pool: &sqlx::PgPool) -> axum::Router {
    use crate::web::{PanelConfig, PortalIdentity, router};
    let identity = PortalIdentity::configured_from(pool.clone(), &|key| {
        (key == "OTERYN_MFA_KEY").then(|| "ab".repeat(32))
    });
    router(
        pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity,
    )
}

fn download(
    day: &str,
    lang: &str,
    cookie: &str,
    csrf: &str,
) -> Result<axum::http::Request<axum::body::Body>, axum::http::Error> {
    axum::http::Request::post("/admin/audit-evidence")
        .header("host", "staff.test")
        .header("accept-language", lang)
        .header("cookie", cookie)
        .header("origin", "https://staff.test")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-csrf-token", csrf)
        .body(axum::body::Body::from(format!("day={day}")))
}

#[tokio::test]
async fn download_requires_alarm_permission_for_an_unredacted_day() -> TestResult {
    use axum::body::to_bytes;
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let (pool, root, schema) = database().await.ok_or("test database required")?;
    let (security, security_cookie, security_csrf) =
        evidence_browser(&pool, "security", "security_admin").await?;
    let (investigator, investigator_cookie, investigator_csrf) =
        evidence_browser(&pool, "investigator", "security_admin").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_admin'")
        .bind(investigator).execute(&pool).await?;
    let (clean, alarm_day): (String, String) = sqlx::query_as(
        "SELECT (utc-2)::text, (utc-1)::text
         FROM (SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date AS utc) AS days",
    )
    .fetch_one(&pool)
    .await?;
    // Simulate a pre-evidence-migration audit row and its backfilled digest. The
    // selection must also use the UTC occurrence date when evidence_day is NULL.
    let mut legacy = pool.begin().await?;
    sqlx::raw_sql(
        "ALTER TABLE audit_log DISABLE TRIGGER audit_evidence_assign_day;
         ALTER TABLE audit_log DISABLE TRIGGER audit_evidence_capture;",
    )
    .execute(&mut *legacy)
    .await?;
    let alarm: Uuid = sqlx::query_scalar(
        "INSERT INTO audit_log (action,target,before,after,request_id,created_at)
         VALUES ($1,'binding-fixture','null','{}',uuidv7(),$2::text::date::timestamp AT TIME ZONE 'UTC')
         RETURNING id",
    )
    .bind(crate::audit::PLAYERDATA_BINDING_CONFLICT)
    .bind(&alarm_day)
    .fetch_one(&mut *legacy)
    .await?;
    sqlx::query(
        "INSERT INTO audit_evidence_records(id,day,digest)
         SELECT id,$2::text::date,audit_evidence_digest(entry) FROM audit_log AS entry WHERE id=$1",
    )
    .bind(alarm)
    .bind(&alarm_day)
    .execute(&mut *legacy)
    .await?;
    sqlx::raw_sql(
        "ALTER TABLE audit_log ENABLE TRIGGER audit_evidence_assign_day;
         ALTER TABLE audit_log ENABLE TRIGGER audit_evidence_capture;",
    )
    .execute(&mut *legacy)
    .await?;
    legacy.commit().await?;
    let routes = evidence_routes(&pool);
    let download_for = |day, lang, cookie, csrf| {
        let routes = routes.clone();
        let request = download(day, lang, cookie, csrf);
        async move { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(routes.oneshot(request?).await?) }
    };
    assert_eq!(
        download_for(&clean, "en", &security_cookie, &security_csrf)
            .await?
            .status(),
        StatusCode::OK
    );
    let denied = download_for(&alarm_day, "pl", &security_cookie, &security_csrf).await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(denied.headers()[header::CACHE_CONTROL], "no-store");
    assert!(!denied.headers().contains_key(header::CONTENT_DISPOSITION));
    assert_eq!(
        to_bytes(denied.into_body(), 8192).await?,
        text("pl", "audit-evidence-denied").as_bytes()
    );
    let sealed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM audit_evidence_seals WHERE day=$1::text::date)",
    )
    .bind(&alarm_day)
    .fetch_one(&pool)
    .await?;
    assert!(!sealed);
    let mut first = None;
    for lang in ["en", "pl"] {
        let response =
            download_for(&alarm_day, lang, &investigator_cookie, &investigator_csrf).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 65_536).await?;
        let evidence: Value = serde_json::from_slice(&body)?;
        assert_eq!(evidence["entries"][0]["record"]["id"], alarm.to_string());
        assert_eq!(
            evidence["entries"][0]["record"]["target"],
            "binding-fixture"
        );
        assert_eq!(
            evidence["entries"][0]["record"]["action"],
            crate::audit::PLAYERDATA_BINDING_CONFLICT
        );
        if let Some(previous) = first.replace(body.clone()) {
            assert_eq!(body, previous);
        }
    }
    let denied = download_for(&alarm_day, "en", &security_cookie, &security_csrf).await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        to_bytes(denied.into_body(), 8192).await?,
        text("en", "audit-evidence-denied").as_bytes()
    );
    let audits: Vec<Uuid> = sqlx::query_scalar(
        "SELECT actor FROM audit_log WHERE action='audit.evidence.exported' AND target=$1 ORDER BY id",
    ).bind(&alarm_day).fetch_all(&pool).await?;
    assert_eq!(audits, [investigator, investigator]);
    assert_ne!(security, investigator);
    close(pool, root, schema).await;
    Ok(())
}

#[tokio::test]
async fn download_waits_for_account_before_locking_the_browser_session() -> TestResult {
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let (pool, root, schema) = database().await.ok_or("test database required")?;
    let (account, cookie, csrf) = evidence_browser(&pool, "auditor", "security_admin").await?;
    let (other_day, day) = store::window(&pool).await?;
    // Hold the writer after initial browser authentication. This fixture
    // supplies the preauthenticated identity while retaining the production
    // transaction's durable session and MFA verification.
    #[derive(Clone)]
    struct Preauthenticated;
    impl StaffSession for Preauthenticated {
        async fn resolve(&self, session: &BrowserSession) -> Option<crate::web::StaffIdentity> {
            Some(crate::web::StaffIdentity {
                account: session.account_id().await?,
                mfa_satisfied: true,
            })
        }
    }
    let routes = crate::web::router(
        pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Preauthenticated,
        crate::web::PortalIdentity::configured(pool.clone()),
    );
    let request = download(&day, "en", &cookie, &csrf)?;
    let response =
        crate::test_staff::race_session_revocation(&pool, account, routes.clone().oneshot(request))
            .await??;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let sealed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM audit_evidence_seals WHERE day=$1::text::date)",
    )
    .bind(&day)
    .fetch_one(&pool)
    .await?;
    assert!(!sealed);
    let (_, fresh_cookie, fresh_csrf) =
        evidence_browser(&pool, "fresh-auditor", "security_admin").await?;
    for day in [&day, &other_day] {
        let response = routes
            .clone()
            .oneshot(download(day, "en", &fresh_cookie, &fresh_csrf)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
    }
    close(pool, root, schema).await;
    Ok(())
}
