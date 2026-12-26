use super::*;
use serde_json::{Value, json};

const FIXTURE: &str = include_str!(
    "../control/fixtures/admin-control-v1/vectors/phase-2/ops.metrics.series-valid.json"
);

#[test]
fn adm3_node_series_preserves_null_gaps() -> Result<(), Box<dyn std::error::Error>> {
    let fixture: Value = serde_json::from_str(FIXTURE)?;
    let schema: Value = serde_json::from_str(include_str!(
        "../control/fixtures/admin-control-v1/ops.metrics.series.params.schema.json"
    ))?;
    assert_eq!(schema["$defs"]["Metric"]["enum"], json!(METRICS));
    for metric in METRICS {
        let mut result = fixture["result"].clone();
        result["metric"] = json!(metric);
        let points = series_points(metric, &result).ok_or("missing valid series")?;
        assert_eq!(points[0].value, Some("12.5".into()));
        assert_eq!(points[1].value, None);
        assert_eq!(points[1].at, "2026-11-05T12:00:00Z");
        assert!(series_points("other_metric", &result).is_none());
        result["points"][1]
            .as_object_mut()
            .ok_or("point was not an object")?
            .remove("value");
        let omitted = series_points(metric, &result).ok_or("missing series with omitted value")?;
        assert_eq!(omitted[0].value, points[0].value);
        assert_eq!(omitted[1].value, points[1].value);
        assert_eq!(omitted[1].at, points[1].at);
    }
    Ok(())
}

#[test]
fn adm3_node_placeholders_preserve_last_verified_update() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture: Value = serde_json::from_str(FIXTURE)?;
    let mut result = fixture["result"].clone();
    result["metric"] = json!("disk_used_bytes");
    let points = series_points("disk_used_bytes", &result).ok_or("missing series")?;
    let completed = OffsetDateTime::parse("2026-11-05T12:00:01Z", &Rfc3339)?;
    let unavailable = text("en", "unavailable");

    let (fields, updated) = resources(
        "en",
        None,
        None,
        None,
        Some(("disk_used_bytes", &points, completed)),
        completed,
    );
    assert!(fields.iter().all(|(_, value, _)| *value == unavailable));
    assert_eq!(updated.as_deref(), Some("2026-11-05T12:00:01Z"));

    let (fields, updated) = resources("en", None, None, Some(completed), None, completed);
    assert!(fields.iter().all(|(_, value, _)| *value == unavailable));
    assert_eq!(updated.as_deref(), Some("2026-11-05T12:00:01Z"));

    let (fields, updated) = resources("en", None, None, None, None, completed);
    assert!(fields.iter().all(|(_, value, _)| *value == unavailable));
    assert!(updated.is_none());
    Ok(())
}

#[test]
fn adm3_node_refuses_receipts_for_changed_scope() -> Result<(), Box<dyn std::error::Error>> {
    let fixture: Value = serde_json::from_str(FIXTURE)?;
    let request = &fixture["request"];
    let target = serde_json::from_value(request["target"].clone())?;
    let series = |world, node| {
        let at = NodeRef { world, node };
        scoped_series(at, &target, &request["params"], &fixture["result"])
    };
    assert!(series(None, "node-1").is_some());
    assert!(series(None, "changed-node").is_none());
    assert!(series(Some("other-world"), "node-1").is_none());
    Ok(())
}

#[test]
fn adm3_series_uses_the_admitted_world() -> Result<(), Box<dyn std::error::Error>> {
    let fixture: Value = serde_json::from_str(FIXTURE)?;
    let node = NodeRef {
        world: None,
        node: "node-1",
    };
    let mut target = node.target();
    target.world_id = Some("world-a".into());
    let admitted = node.admitted(&target).ok_or("missing admitted scope")?;
    let url = selection_url("en", admitted, Some(Uuid::now_v7()))?;
    assert!(url.contains("world=world-a"));
    let series = |at| {
        scoped_series(
            at,
            &target,
            &fixture["request"]["params"],
            &fixture["result"],
        )
    };
    assert!(series(admitted).is_some());
    let other = NodeRef {
        world: Some("world-b"),
        ..node
    };
    assert!(other.admitted(&target).is_none());
    assert!(series(other).is_none());
    target.node_id = Some("node-2".into());
    assert!(node.admitted(&target).is_none());
    Ok(())
}

struct Grants(&'static [Permission]);

impl Permissions for Grants {
    async fn check(&self, _: CheckContext, op: Operation) -> Result<(), Error> {
        if op == Operation::Node && self.0.contains(&Permission::GameNodeRead) {
            Ok(())
        } else {
            Err(Error::Denied)
        }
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

#[tokio::test]
async fn adm3_node_drain_link_requires_existing_command_grant()
-> Result<(), Box<dyn std::error::Error>> {
    let op = intents::definitions()
        .find(|op| op.name == DRAIN)
        .ok_or("missing pinned drain operation")?;
    let agent = control::Agent {
        agent_id: "agent-1".into(),
        build: "fixture".into(),
        catalog_digest: vec![],
        advertised_operations: sqlx::types::Json(vec![control::store::AdvertisedOperation {
            operation: DRAIN.into(),
            operation_version: 1,
            kind: control::Kind::Command,
        }]),
        served_worlds: vec!["world-1".into()],
        served_nodes: vec!["node+1".into()],
        owner_epoch: 1,
        last_seen_at: OffsetDateTime::now_utc(),
        connected: true,
    };
    let grants = Grants(&[Permission::Access, Permission::GameNodeOps]);
    let wrong_role = Grants(&[
        Permission::Access,
        Permission::GameNodeRead,
        Permission::GameOpsRead,
    ]);
    let actor = actor();
    let agents = std::slice::from_ref(&agent);
    let at = NodeRef {
        world: Some("world-1"),
        node: "node+1",
    };
    assert_eq!(
        drain_link(&grants, actor, op, at, &agent, agents, "en")
            .await
            .as_deref(),
        Some("/en/admin/console/worlds?node=node%2B1&agent=agent-1&world=world-1")
    );
    assert!(
        drain_link(&wrong_role, actor, op, at, &agent, agents, "en")
            .await
            .is_none()
    );

    let mut moved = agent.clone();
    moved.agent_id = "agent-2".into();
    moved.owner_epoch += 1;
    assert!(
        drain_link(
            &grants,
            actor,
            op,
            at,
            &agent,
            &[agent.clone(), moved],
            "en"
        )
        .await
        .is_none()
    );
    let mut offline = agent.clone();
    offline.connected = false;
    assert!(
        drain_link(&grants, actor, op, at, &agent, &[offline], "en")
            .await
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn adm3_node_get_rejects_wrong_role_before_using_the_channel()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let pool =
        sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://unused@localhost/unused")?;
    let channel =
        StoredChannel::with_phase2_test_config(pool.clone(), control::Phase2Allowlist::default());
    for permissions in [
        Grants(&[Permission::Access, Permission::GameOpsRead]),
        Grants(&[Permission::Access, Permission::GameNodeRead]),
    ] {
        let response = routes(Console {
            enabled: true,
            permissions,
            channel: channel.clone(),
            pool: pool.clone(),
        })
        .layer(Extension(actor()))
        .oneshot(Request::builder().uri(PATH).body(Body::empty())?)
        .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    Ok(())
}

#[test]
fn adm3_node_withholds_stale_series_and_current_values() -> Result<(), Box<dyn std::error::Error>> {
    let fixture: Value = serde_json::from_str(FIXTURE)?;
    let points = series_points("tick_time_ms", &fixture["result"]).ok_or("series")?;
    let now = OffsetDateTime::parse("2026-11-05T12:00:30Z", &Rfc3339)?;
    let expired = now - time::Duration::minutes(1);
    assert_eq!(series_state(&points, expired, now), "stale");
    assert_eq!(series_state(&points, now, now), "stale");
    let mut view = NodePage {
        lang: "en",
        nav: vec![],
        nodes: vec![],
        world: None,
        node: Some("node-1".into()),
        topology: None,
        drain: None,
        csrf: None,
        poll: None,
        state: "unavailable",
        metric: None,
        points: vec![],
        fields: vec![],
        updated: None,
        series_updated: None,
    };
    view.apply_series(
        "tick_time_ms",
        series_points("tick_time_ms", &fixture["result"]).ok_or("series")?,
        expired,
        now,
    );
    let html = view.render()?;
    assert!(!html.contains("<table"));
    assert!(!html.contains("12.5"));
    assert!(html.contains(&expired.format(&Rfc3339)?));

    let mut latest = points;
    latest[1].value = Some("88".into());
    let sampled_at = point_time(&latest[1]).ok_or("sample time")?;
    assert_eq!(current_sample(&latest, now), Some(("88", sampled_at)));
    let (fields, updated) = resources(
        "en",
        None,
        None,
        None,
        Some(("cpu_percent", &latest, expired)),
        now,
    );
    assert_eq!(fields[0].1, text("en", "unavailable"));
    assert_eq!(updated, Some(expired.format(&Rfc3339)?));
    Ok(())
}

#[tokio::test]
async fn postgres_adm3_node_outage_keeps_the_selected_receipt_timestamp()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = crate::console::tests::Db::new()
        .await
        .ok_or("PostgreSQL required")?;
    let actor = actor();
    let node = "node-1";
    let selected = Uuid::now_v7();
    let receipt = OffsetDateTime::parse("2026-11-05T11:59:00Z", &Rfc3339)?;
    let topology = receipt + time::Duration::minutes(5);
    let at = NodeRef { world: None, node };
    record_console_view(
        &db.pool,
        actor,
        selected,
        OBSERVATION,
        json!({"node":node,"verified_at":receipt.unix_timestamp()}),
    )
    .await?;
    let scoped = NodeRef {
        world: Some("world-a"),
        node,
    };
    assert_eq!(last_verified(&db.pool, actor, scoped, None).await, None);
    record_observation(
        &db.pool,
        actor,
        Uuid::now_v7(),
        scoped,
        topology + time::Duration::minutes(1),
    )
    .await?;
    assert_eq!(
        last_verified(&db.pool, actor, scoped, None).await,
        Some(topology + time::Duration::minutes(1))
    );
    assert_eq!(
        last_verified(
            &db.pool,
            actor,
            NodeRef {
                world: Some("world-b"),
                node
            },
            None
        )
        .await,
        None
    );
    let topology_request = Uuid::now_v7();
    record_observation(&db.pool, actor, topology_request, at, topology).await?;
    assert_eq!(
        last_verified(&db.pool, actor, at, None).await,
        Some(topology)
    );
    assert_eq!(
        last_verified(&db.pool, actor, at, Some(selected)).await,
        Some(receipt)
    );
    assert_eq!(
        last_verified(
            &db.pool,
            actor,
            NodeRef {
                world: None,
                node: "other-node"
            },
            Some(selected)
        )
        .await,
        None
    );
    assert_eq!(
        last_verified(
            &db.pool,
            CheckContext {
                account: Uuid::now_v7(),
                ..actor
            },
            at,
            Some(selected)
        )
        .await,
        None
    );
    let response = routes(Console {
        enabled: true,
        permissions: Grants(&[Permission::GameNodeRead, Permission::GameOpsRead]),
        channel: StoredChannel::with_phase2_test_config(
            db.pool.clone(),
            control::Phase2Allowlist::default(),
        ),
        pool: db.pool.clone(),
    })
    .layer(Extension(actor))
    .oneshot(
        Request::get(format!(
            "{PATH}?lang=en&node={node}&request={topology_request}"
        ))
        .body(Body::empty())?,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    let timestamp = topology.format(&Rfc3339)?;
    assert!(html.contains(&format!(r#"<time datetime="{timestamp}">"#)));
    let (_, series) = html
        .split_once(r#"id="samples""#)
        .ok_or("missing series section")?;
    assert!(!series.contains(&timestamp));
    db.close().await;
    Ok(())
}
