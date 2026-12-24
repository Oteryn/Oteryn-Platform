use super::*;
use axum::{body::Body, http::Request};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

const URL: &str = "/en/admin/console/worlds";

struct Viewer;

impl Permissions for Viewer {
    async fn check(&self, _: CheckContext, op: Operation) -> Result<(), Error> {
        match op {
            Operation::Worlds => Ok(()),
            _ => Err(Error::Denied),
        }
    }
}

fn channel(enabled: bool) -> StoredChannel {
    let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
    StoredChannel {
        store: control::Store::new(pool.clone(), control::Config { enabled }),
        pool,
        signer: None,
        bindings: Vec::new(),
    }
}

fn context() -> CheckContext {
    CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    }
}

#[test]
fn adm2_live_worlds_drain_form_builds_schema_valid_params() -> Result<(), StatusCode> {
    let op = drain_operation()?;
    let fields = drain_fields(op)?;
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].name, "preview_digest");
    assert_eq!(drain_params(op, b"_csrf=test")?, "{}");
    let explicit = drain_params(op, b"_csrf=test&preview_digest=null")?;
    assert_eq!(explicit, r#"{"preview_digest":null}"#);
    assert_eq!(
        intents::parse_params(op, &explicit).ok(),
        Some(json!({"preview_digest": null}))
    );
    Ok(())
}

#[test]
fn adm2_live_worlds_drain_form_refuses_invalid_input() -> Result<(), StatusCode> {
    let op = drain_operation()?;
    for body in [
        "_csrf=test&preview_digest=forged",
        "_csrf=test&preview_digest=null&preview_digest=null",
        "_csrf=test&operation=world.restart",
        "_csrf=test&_csrf=duplicate",
        "_csrf=test&node_id=override",
    ] {
        assert_eq!(
            drain_params(op, body.as_bytes()),
            Err(StatusCode::BAD_REQUEST)
        );
    }
    Ok(())
}

#[tokio::test]
async fn adm2_live_worlds_drain_disabled_without_allowlist() {
    let channel = channel(true);
    let commands = Commands::new(channel.pool.clone(), channel.store.clone(), None, true);
    assert_eq!(
        drain_disabled(
            &commands,
            &channel,
            &Selection {
                node: Some("test-node".into()),
                ..Default::default()
            }
        )
        .await,
        Some("live-worlds-not-allowlisted")
    );
}

#[tokio::test]
async fn adm2_live_worlds_flags_off_return_404() -> Result<(), Box<dyn std::error::Error>> {
    for (console_on, control_on) in [(false, true), (true, false), (false, false)] {
        let channel = channel(control_on);
        let app = router(console_on, channel, Viewer);
        for (method, url) in [
            ("GET", URL),
            ("GET", "/pl/admin/console/worlds?node=test-node"),
            ("POST", "/en/admin/console/worlds/drain?node=test-node"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(url)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }
    Ok(())
}

#[tokio::test]
async fn adm2_live_worlds_viewer_cannot_read_node_or_preview_drain()
-> Result<(), Box<dyn std::error::Error>> {
    struct NodeViewer(Arc<std::sync::Mutex<Vec<Permission>>>);
    impl Permissions for NodeViewer {
        async fn check(&self, _: CheckContext, op: Operation) -> Result<(), Error> {
            if op == Operation::Node {
                Ok(())
            } else {
                Err(Error::Denied)
            }
        }

        async fn check_report(&self, _: CheckContext, permission: Permission) -> Result<(), Error> {
            self.0
                .lock()
                .map_err(|_| Error::Unavailable)?
                .push(permission);
            if permission == Permission::Access {
                Ok(())
            } else {
                Err(Error::Denied)
            }
        }
    }

    let read_channel = channel(true);
    let app = router(true, read_channel, Viewer).layer(Extension(context()));
    let response = app
        .oneshot(Request::get("/en/admin/console/worlds?node=test-node").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let drain_channel = channel(true);
    let checked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = router(true, drain_channel, NodeViewer(checked.clone())).layer(Extension(context()));
    let response = app
        .oneshot(
            Request::post("/en/admin/console/worlds/drain?node=test-node")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("_csrf=test"))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let node_ops: Permission = "game.node.ops".parse()?;
    assert_eq!(
        *checked
            .lock()
            .map_err(|_| "permission check lock poisoned")?,
        [Permission::Access, node_ops]
    );
    Ok(())
}

#[test]
fn adm2_live_worlds_receipt_rows_preserve_state_and_unavailable_metrics() -> Result<(), StatusCode>
{
    let selection = Selection::default();
    let worlds = rows(
        "en",
        &selection,
        "agent-a",
        Operation::Worlds,
        &json!({
            "worlds": [{
                "world_id": "world-a", "name": "Test World", "state": "OPEN",
                "map_revision": "1", "content_revision": "1", "ruleset_revision": "1",
                "policy_revision": "1", "channels": ["channel-a"]
            }], "next_cursor": "opaque"
        }),
    )?;
    assert_eq!(worlds[0].title, "world-a · Test World");
    assert_eq!(
        worlds[0].href.as_deref(),
        Some("/en/admin/console/worlds/world-a/ops")
    );
    assert!(worlds[0].fields.iter().any(|(_, value)| value == "OPEN"));
    assert!(
        worlds[0]
            .fields
            .iter()
            .any(|(_, value)| value == "channel-a")
    );
    let node = json!({
        "node_id": "node-a", "host": "example.invalid", "ready": false, "build": "v1",
        "uptime_seconds": 1, "cpu_percent": 0, "memory_bytes": "5", "worlds": ["world-a"]
    });
    let nodes = rows(
        "en",
        &selection,
        "agent-a",
        Operation::Nodes,
        &json!({"nodes": [node.clone()]}),
    )?;
    assert_eq!(
        nodes[0].href.as_deref(),
        Some("/en/admin/console/worlds?agent=agent-a&world=world-a&node=node-a")
    );
    assert!(rows("en", &selection, "agent-a", Operation::Node, &node).is_err());
    for row in worlds.iter().chain(nodes.iter()) {
        for field in ["Capacity", "Online count"] {
            assert!(
                row.fields
                    .contains(&(field.into(), text("en", "unavailable")))
            );
        }
    }
    Ok(())
}

#[test]
fn adm2_live_worlds_drain_requires_current_advertised_capability() {
    let agent = control::Agent {
        agent_id: "owner".into(),
        build: String::new(),
        catalog_digest: vec![],
        advertised_operations: sqlx::types::Json(vec![control::AdvertisedOperation {
            operation: DRAIN.into(),
            operation_version: 1,
            kind: control::Kind::Command,
        }]),
        served_worlds: vec!["world-a".into()],
        served_nodes: vec!["node-a".into()],
        owner_epoch: 1,
        last_seen_at: OffsetDateTime::UNIX_EPOCH,
        connected: true,
    };
    let at = |world: Option<&str>, node: &str| control::Target {
        world_id: world.map(Into::into),
        node_id: Some(node.into()),
        ..Default::default()
    };
    let target = at(Some("world-a"), "node-a");
    let one = std::slice::from_ref(&agent);
    assert!(intents::drain_owner(one, &target).is_some());
    for refused in [
        at(Some("world-a"), "node-b"),
        at(Some("world-b"), "node-a"),
        at(None, "node-a"),
        control::Target {
            world_id: Some("world-a".into()),
            ..Default::default()
        },
    ] {
        assert!(intents::drain_owner(one, &refused).is_none(), "{refused:?}");
    }
    // Without a fixed node list the World decides, and the Game checks the node.
    let mut live = agent.clone();
    live.served_nodes.clear();
    let one = std::slice::from_ref(&live);
    assert!(intents::drain_owner(one, &at(Some("world-a"), "node-b")).is_some());
    assert!(intents::drain_owner(one, &at(Some("world-b"), "node-b")).is_none());
    assert!(intents::drain_owner(one, &at(None, "node-b")).is_none());
    let mut competitor = agent.clone();
    competitor.agent_id = "competitor".into();
    assert!(intents::drain_owner(&[agent.clone(), competitor.clone()], &target).is_none());
    competitor.owner_epoch = 2;
    competitor.advertised_operations.0.clear();
    assert!(intents::drain_owner(&[agent.clone(), competitor.clone()], &target).is_none());
    competitor.advertised_operations = agent.advertised_operations.clone();
    competitor.connected = false;
    assert!(intents::drain_owner(&[agent, competitor], &target).is_none());
}

#[test]
fn adm2_live_worlds_channel_controls_are_disabled_in_both_languages() -> Result<(), askama::Error> {
    for lang in ["en", "pl"] {
        let html = Page {
            lang,
            selection: Selection::default(),
            action: String::new(),
            drain_action: String::new(),
            csrf: String::new(),
            sections: vec![],
            drain: None,
            telemetry: None,
        }
        .render()?;
        for key in ["live-worlds-open-channel", "live-worlds-close-channel"] {
            assert!(html.contains(&format!("disabled>{}</button>", text(lang, key))));
        }
        let reason = text(lang, "live-worlds-channel-contract");
        assert!(!reason.is_empty());
        assert!(html.contains(&reason));
    }
    Ok(())
}

#[test]
fn adm2_live_worlds_marks_fallback_topology_partial() -> Result<(), StatusCode> {
    let selection = Selection::default();
    assert_eq!(
        topology_status(Operation::Nodes, &json!({"nodes": []})),
        "game-result-partial"
    );
    assert_eq!(
        topology_status(Operation::Worlds, &json!({"worlds":[{"channels":[]}]})),
        "game-result-partial"
    );
    let nodes = json!({"nodes": [{
        "node_id": "node-a", "host": "example.invalid", "ready": true, "build": "",
        "uptime_seconds": 0, "cpu_percent": 0.0, "memory_bytes": "", "worlds": []
    }]});
    assert_eq!(
        topology_status(Operation::Nodes, &nodes),
        "game-result-partial"
    );
    let rows = rows("en", &selection, "agent-a", Operation::Nodes, &nodes)?;
    for key in ["build", "cpu", "memory"] {
        assert!(
            rows[0]
                .fields
                .contains(&(text("en", key), text("en", "unavailable")))
        );
    }
    Ok(())
}

#[test]
fn adm2_live_worlds_node_only_binding_uses_node_scope() {
    let agent = control::Agent {
        agent_id: "node-owner".into(),
        build: String::new(),
        catalog_digest: vec![],
        advertised_operations: sqlx::types::Json(vec![]),
        served_worlds: vec![],
        served_nodes: vec!["node-a".into()],
        owner_epoch: 1,
        last_seen_at: OffsetDateTime::UNIX_EPOCH,
        connected: true,
    };
    assert!(read_scope(&agent, "node.get", Some("node-a"), false));
    assert!(read_scope(&agent, "node.list", None, false));
    assert!(!read_scope(&agent, "node.get", Some("node-b"), false));
    assert!(!read_scope(&agent, "world.list", None, false));
}
