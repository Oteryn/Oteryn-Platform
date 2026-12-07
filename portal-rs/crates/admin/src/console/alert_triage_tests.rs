use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn receipt(target: Target, completed: OffsetDateTime) -> Result<Phase2Result, serde_json::Error> {
    let vector: Value = serde_json::from_str(include_str!(
        "../control/fixtures/admin-control-v1/vectors/phase-2/ops.alerts.list-valid.json"
    ))?;
    Ok(Phase2Result::Succeeded {
        owner: Box::new(control::commands::ReceiptOwner {
            agent_id: "node-1".into(),
            owner_epoch: 1,
        }),
        target,
        completed,
        params: vector["request"]["params"].clone(),
        value: vector["result"].clone(),
    })
}

#[test]
fn adm3_alert_cursor_is_bound_to_scope() -> TestResult {
    let world = scope("world:world-1")?;
    let now = OffsetDateTime::UNIX_EPOCH + time::Duration::hours(1);
    let make_receipt = |completed| {
        let mut result = receipt(world.clone(), completed)?;
        if let Phase2Result::Succeeded { value, .. } = &mut result {
            value["next_cursor"] = json!("opaque-cursor");
        }
        Ok::<_, serde_json::Error>(result)
    };
    assert_eq!(
        continuation(&world, make_receipt(now)?, now)?,
        json!({"limit": 10, "cursor": "opaque-cursor"})
    );
    for changed in ["global", "world:world-2", "node:world-1"] {
        assert!(matches!(
            continuation(&scope(changed)?, make_receipt(now)?, now),
            Err(Error::Invalid)
        ));
    }
    assert!(continuation(&world, Phase2Result::Refused, now).is_err());
    assert!(matches!(
        continuation(&world, make_receipt(now - RECEIPT_FRESHNESS)?, now),
        Err(Error::Unavailable)
    ));
    Ok(())
}

struct Grants(&'static [Permission]);

impl Permissions for Grants {
    async fn check(&self, _: CheckContext, _: Operation) -> Result<(), Error> {
        Err(Error::Denied)
    }

    async fn check_report(&self, _: CheckContext, permission: Permission) -> Result<(), Error> {
        if self.0.contains(&permission) {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
}

fn actor() -> CheckContext {
    CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    }
}

async fn router(permissions: Grants, actor: CheckContext) -> Result<Router, sqlx::Error> {
    let pool =
        sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://unused@localhost/unused")?;
    pool.close().await;
    let channel =
        StoredChannel::with_phase2_test_config(pool.clone(), control::Phase2Allowlist::default());
    Ok(routes(Console {
        enabled: true,
        permissions,
        channel,
        pool,
    })
    .layer(Extension(actor)))
}

#[tokio::test]
async fn adm3_alert_ack_requires_grant_and_verified_receipt() -> TestResult {
    let actor = actor();
    let read_only = Grants(&[Permission::Access, Permission::GameOpsRead]);
    let writer = Grants(&[
        Permission::Access,
        Permission::GameOpsRead,
        Permission::GameOpsWrite,
    ]);
    let op = control::commands::definitions()
        .find(|op| op.name == ACK)
        .ok_or(Error::Unavailable)?;
    assert!(matches!(
        authorize_ack(&read_only, actor, op).await,
        Err(Error::Denied)
    ));
    authorize_ack(&writer, actor, op).await?;
    let missing_csrf = router(writer, actor)
        .await?
        .oneshot(
            Request::post(format!("{PATH}/ack"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf=forged&request={}&alert_id=alert-1",
                    Uuid::now_v7()
                )))?,
        )
        .await?;
    assert_eq!(missing_csrf.status(), StatusCode::FORBIDDEN);

    let now = OffsetDateTime::UNIX_EPOCH;
    let node = scope("node:node-1")?;
    let request = Uuid::now_v7();
    assert_eq!(
        ack_target(request, receipt(node.clone(), now)?, "alert-1", now)?.0,
        node
    );
    assert!(matches!(
        ack_target(request, Phase2Result::Refused, "alert-1", now),
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        ack_target(request, receipt(node.clone(), now)?, "changed", now),
        Err(Error::Invalid)
    ));
    assert!(matches!(
        ack_target(
            request,
            receipt(node, now)?,
            "alert-1",
            now + time::Duration::minutes(1)
        ),
        Err(Error::Unavailable)
    ));

    let vector: Value = serde_json::from_str(include_str!(
        "../control/fixtures/admin-control-v1/vectors/phase-2/ops.alerts.ack-valid.json"
    ))?;
    assert!(control::result_schema::valid_operation_result(
        ACK,
        1,
        &vector["request"]["params"],
        &vector["result"]
    ));
    assert!(!control::result_schema::valid_operation_result(
        ACK,
        1,
        &json!({"alert_id":"changed"}),
        &vector["result"]
    ));
    Ok(())
}

#[tokio::test]
async fn adm3_alert_list_outage_preserves_last_update() -> TestResult {
    let now = OffsetDateTime::UNIX_EPOCH;
    let stamp = now.format(&Rfc3339)?;
    let ready = Feed::from_result(
        Ok(receipt(Target::default(), now)?),
        Some(stamp.clone()),
        now,
    );
    assert_eq!(ready.state, "fresh");
    assert!(ready.list.is_some());

    let stale = Ok(receipt(
        Target::default(),
        now - time::Duration::minutes(1),
    )?);
    for loss in [
        Err(Error::Unavailable),
        Ok(Phase2Result::Unavailable),
        stale,
    ] {
        let feed = Feed::from_result(loss, Some(stamp.clone()), now);
        assert_eq!(feed.state, "unavailable");
        assert_eq!(feed.updated.as_deref(), Some(stamp.as_str()));
        assert!(feed.list.is_none());
        let html = Page {
            lang: "en",
            nav: vec![],
            scopes: vec![],
            csrf: String::new(),
            request: Some(Uuid::now_v7()),
            selected: String::new(),
            feed,
            can_ack: false,
        }
        .render()?;
        assert!(html.contains(&format!("<time datetime=\"{stamp}\">{stamp}</time>")));
        assert!(html.contains(&text("en", "unavailable")));
        assert!(!html.contains("method=\"post\""));
    }
    assert!(
        Feed::from_result(Err(Error::Unavailable), None, now)
            .updated
            .is_none()
    );
    let denied = router(Grants(&[Permission::GameAnalyticsRead]), actor())
        .await?
        .oneshot(Request::get(PATH).body(Body::empty())?)
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let initial = router(Grants(&[Permission::GameOpsRead]), actor())
        .await?
        .oneshot(Request::get(format!("{PATH}?lang=en")).body(Body::empty())?)
        .await?;
    assert_eq!(initial.status(), StatusCode::OK);
    let html = to_bytes(initial.into_body(), 128 * 1024).await?;
    assert!(std::str::from_utf8(&html)?.contains(&text("en", "unavailable")));
    Ok(())
}

#[test]
fn adm3_alert_outage_redirects_keep_the_scoped_history_selector() -> TestResult {
    let request = Uuid::now_v7();
    let response = match unavailable_redirect("pl", Some(request), Some("node:a&b")) {
        Ok(response) => response,
        Err(_) => return Err("outage redirect failed".into()),
    };
    let url = response.headers()[axum::http::header::LOCATION].to_str()?;
    let (_, query) = url.split_once('?').ok_or("missing query string")?;
    let select: SelectionQuery = serde_urlencoded::from_str(query)?;
    assert!(select.unavailable);
    assert_eq!(select.request, Some(request));
    assert_eq!(select.scope.as_deref(), Some("node:a&b"));
    assert_eq!(select.lang.as_deref(), Some("pl"));
    Ok(())
}
