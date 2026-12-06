use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const VALID: &str =
    include_str!("../control/fixtures/admin-control-v1/vectors/phase-2/ops.logs.tail-valid.json");
const INVALID: &str =
    include_str!("../control/fixtures/admin-control-v1/vectors/phase-2/ops.logs.tail-invalid.json");

fn log_page() -> LogPage {
    LogPage {
        lang: "en",
        nav: vec![],
        targets: vec![],
        selected: "node:node-1".into(),
        csrf: String::new(),
        poll: None,
        state: "unavailable",
        last_update: None,
        rows: None,
    }
}

fn receipt(fixture: &Value, completed: OffsetDateTime) -> Phase2Result {
    Phase2Result::Succeeded {
        target: serde_json::from_value(fixture["request"]["target"].clone()).unwrap(),
        params: fixture["request"]["params"].clone(),
        value: fixture["result"].clone(),
        completed,
    }
}

async fn base_log_route() -> StatusCode {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused@localhost/unused")
        .unwrap();
    let channel = StoredChannel::with_phase2_test_config(
        pool.clone(),
        crate::control::Phase2Allowlist::default(),
    );
    configured_routes(pool, true, channel)
        .oneshot(
            axum::http::Request::builder()
                .uri("/console/monitoring/logs")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn adm3_log_search_stays_within_redacted_result() -> TestResult {
    assert_ne!(base_log_route().await, StatusCode::NOT_FOUND);
    let valid: Value = serde_json::from_str(VALID)?;
    let invalid: Value = serde_json::from_str(INVALID)?;
    let now = OffsetDateTime::parse("2026-11-05T12:00:00Z", &Rfc3339)?;
    let scope = target("node:node-1")?;

    // The lane uses the pinned request's time window and changes only the tail size.
    let mut expected = valid["request"]["params"].clone();
    let expected = expected.as_object_mut().unwrap();
    expected.remove("level");
    expected.insert("limit".into(), json!(100));
    assert_eq!(tail_params(now)?, Value::Object(expected.clone()));
    for selector in ["world:w-antica", "node:node-1"] {
        let scope = target(selector)?;
        let mut fixture = valid.clone();
        fixture["request"]["target"] = json!(scope);
        assert!(verified_tail(receipt(&fixture, now), &scope, now).is_ok());
    }
    let mut view = log_page();
    view.selected = "node:<scope>".into();
    view.show_result(verified_tail(receipt(&valid, now), &scope, now), None);
    let html = view.render()?;
    assert!(html.contains("<td>queue_full</td>"));
    assert!(html.contains("<td>oteryn-game-server</td>"));
    assert!(html.contains("node:&#60;scope&#62;"));
    assert!(!html.contains("node:<scope>"));
    assert!(html.contains("id=\"log-lines\""));
    let search = html
        .split("id=\"log-search\"")
        .nth(1)
        .unwrap()
        .split('>')
        .next()
        .unwrap();
    assert!(!search.contains("name="));
    assert!(SCRIPT.contains("cell.textContent"));
    assert!(!SCRIPT.contains("innerHTML"));
    assert!(!SCRIPT.contains("fetch("));
    view.show_result(
        verified_tail(receipt(&invalid, now), &scope, now),
        Some(now),
    );
    let html = view.render()?;
    assert!(!html.contains("unstructured diagnostic"));
    assert!(!html.contains("id=\"log-lines\""));
    Ok(())
}

#[tokio::test]
async fn adm3_log_tail_unavailable_shows_last_verified_update() -> TestResult {
    assert_ne!(base_log_route().await, StatusCode::NOT_FOUND);
    let valid: Value = serde_json::from_str(VALID)?;
    let now = OffsetDateTime::parse("2026-11-05T12:00:00Z", &Rfc3339)?;
    let scope = target("node:node-1")?;
    let mut view = log_page();
    for result in [Phase2Result::Refused, Phase2Result::Unavailable] {
        view.show_result(verified_tail(result, &scope, now), Some(now));
        let html = view.render()?;
        assert!(html.contains(&format!(
            "role=\"status\">{}</p>",
            text("en", "unavailable")
        )));
        assert!(html.contains("<time datetime=\"2026-11-05T12:00:00Z\">"));
        assert!(!html.contains("id=\"log-lines\""));
    }
    let stale = now - time::Duration::minutes(1);
    view.show_result(verified_tail(receipt(&valid, stale), &scope, now), None);
    let html = view.render()?;
    assert!(html.contains("<time datetime=\"2026-11-05T11:59:00Z\">"));
    assert!(!html.contains("queue_full"));

    view.show_result(verified_tail(Phase2Result::Refused, &scope, now), None);
    let html = view.render()?;
    assert!(html.contains("Never verified"));
    assert!(!html.contains("<time"));
    Ok(())
}

#[test]
fn adm3_log_changed_scope_cannot_display_receipt() -> TestResult {
    let valid: Value = serde_json::from_str(VALID)?;
    let now = OffsetDateTime::parse("2026-11-05T12:00:00Z", &Rfc3339)?;
    for selector in ["node:node-2", "world:node-1"] {
        let scope = target(selector)?;
        assert!(matches!(
            verified_tail(receipt(&valid, now), &scope, now),
            Err("unavailable")
        ));
    }
    Ok(())
}

struct Grants(Permission);

impl Permissions for Grants {
    async fn check(&self, _: CheckContext, _: Operation) -> Result<(), Error> {
        Err(Error::Denied)
    }

    async fn check_report(&self, _: CheckContext, permission: Permission) -> Result<(), Error> {
        if permission == self.0 {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
}

#[tokio::test]
async fn adm3_log_wrong_role_cannot_read_logs_or_script() -> TestResult {
    let pool =
        sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://unused@localhost/unused")?;
    let actor = CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    for (grant, status) in [
        (Permission::GameOpsRead, StatusCode::FORBIDDEN),
        (Permission::GameOpsLogsRead, StatusCode::OK),
    ] {
        let channel = StoredChannel::with_phase2_test_config(
            pool.clone(),
            control::Phase2Allowlist::default(),
        );
        let router = routes(Console {
            enabled: true,
            pool: pool.clone(),
            channel,
            permissions: Grants(grant),
        })
        .layer(Extension(actor));
        for path in [PATH, "/console/monitoring/logs.js"] {
            let response = router
                .clone()
                .oneshot(Request::builder().uri(format!("{path}?lang=en")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), status);
            if path == PATH && status == StatusCode::OK {
                let body = to_bytes(response.into_body(), 32_768).await?;
                assert!(std::str::from_utf8(&body)?.contains("Never verified"));
            }
        }
    }
    Ok(())
}
