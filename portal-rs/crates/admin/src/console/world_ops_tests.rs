use super::*;
use axum::{body::Body, http::Request};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

const ROUTE_URL: &str = "/en/admin/console/worlds/world-a/ops";

#[test]
fn adm2_world_ops_typed_params_and_invalid_input() -> Result<(), Box<dyn std::error::Error>> {
    let cases = [
        (
            RESTART,
            "countdown_seconds=60",
            json!({"countdown_seconds":60}),
            "countdown_seconds=3601",
        ),
        ("world.save_now", "", json!({}), "text=unexpected"),
        (
            STATE,
            "state=closed&kick_sessions=true",
            json!({"state":"closed","kick_sessions":true,"expected_revision":"rev-42"}),
            "state=invalid&kick_sessions=true",
        ),
        (BROADCAST, "text=Hello", json!({"text":"Hello"}), "text="),
        (
            "world.motd.set",
            "text=",
            json!({"text":""}),
            "countdown_seconds=1",
        ),
    ];
    for (name, valid, expected, invalid) in cases {
        let op = definition(name).map_err(|code| code.to_string())?;
        let raw = params(op, serde_urlencoded::from_str(valid)?, Some("rev-42"))
            .map_err(|code| code.to_string())?;
        let value: Value = serde_json::from_str(&raw)?;
        assert_eq!(value, expected, "{name}");
        assert_eq!(service::parse_params(op, &raw)?, value, "{name}");
        assert_eq!(raw.as_bytes(), control::canonical::encode_wire(&value)?);
        assert_eq!(
            params(op, serde_urlencoded::from_str(invalid)?, Some("rev-42")),
            Err(StatusCode::BAD_REQUEST),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn adm2_world_ops_revision_text_and_countdown_boundaries() -> Result<(), Box<dyn std::error::Error>>
{
    let state = definition(STATE).map_err(|code| code.to_string())?;
    let form = BTreeMap::from([("state".into(), "maintenance".into())]);
    assert_eq!(params(state, form.clone(), None), Err(StatusCode::CONFLICT));
    assert_eq!(
        params(state, form.clone(), Some("")),
        Err(StatusCode::CONFLICT)
    );
    let mut forged = form;
    forged.insert("expected_revision".into(), "browser".into());
    assert_eq!(
        params(state, forged, Some("verified")),
        Err(StatusCode::BAD_REQUEST)
    );
    for seconds in [1, 60, 300, 900, 1800, 3600] {
        let fields = BTreeMap::from([("countdown_seconds".into(), seconds.to_string())]);
        assert!(
            params(
                definition(RESTART).map_err(|code| code.to_string())?,
                fields,
                None
            )
            .is_ok()
        );
    }
    for name in [BROADCAST, "world.motd.set"] {
        let op = definition(name).map_err(|code| code.to_string())?;
        assert!(params(op, BTreeMap::from([("text".into(), "ą".repeat(255))]), None).is_ok());
        assert_eq!(
            params(op, BTreeMap::from([("text".into(), "ą".repeat(256))]), None),
            Err(StatusCode::BAD_REQUEST)
        );
    }
    let multiline = params(
        definition(BROADCAST).map_err(|code| code.to_string())?,
        BTreeMap::from([("text".into(), "First line\r\nSecond line".into())]),
        None,
    )
    .map_err(|code| code.to_string())?;
    assert_eq!(
        serde_json::from_str::<Value>(&multiline)?,
        json!({"text":"First line\nSecond line"})
    );
    let repeated = "_csrf=test&operation=world.broadcast&text=first&text=second";
    assert_eq!(
        decode(serde_urlencoded::from_str(repeated)?),
        Err(StatusCode::BAD_REQUEST)
    );
    Ok(())
}

#[derive(Clone, Default)]
struct Viewer {
    checked: Arc<tokio::sync::Mutex<Vec<Permission>>>,
}

impl Permissions for Viewer {
    async fn check_report(&self, _: CheckContext, permission: Permission) -> Result<(), Error> {
        self.checked.lock().await.push(permission);
        match permission {
            Permission::Access | Permission::GameWorldRead => Ok(()),
            _ => Err(Error::Denied),
        }
    }

    async fn check(&self, _: CheckContext, op: Operation) -> Result<(), Error> {
        match op {
            Operation::World => Ok(()),
            _ => Err(Error::Denied),
        }
    }
}

#[tokio::test]
async fn adm2_world_ops_allowlist_and_http_gates() -> Result<(), Box<dyn std::error::Error>> {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/world_ops")?;
    let channel =
        StoredChannel::with_phase2_test_config(pool.clone(), control::Phase2Allowlist::default());
    let viewer = Viewer::default();
    let state = |console, transport| PanelState {
        commands: Commands::new(
            pool.clone(),
            control::Store::new(pool.clone(), control::Config { enabled: transport }),
            None,
            console,
        ),
        channel: channel.clone(),
        permissions: viewer.clone(),
    };
    let context = CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    let post = |name| {
        Request::post(ROUTE_URL)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf=test&operation={name}")))
    };
    let without_csrf_proof = panel_routes(state(true, true))
        .layer(Extension(context))
        .oneshot(post(Operation::World.name())?)
        .await?;
    assert_eq!(without_csrf_proof.status(), StatusCode::FORBIDDEN);

    for name in OPERATIONS {
        let op = definition(name).map_err(|code| code.to_string())?;
        assert_eq!(
            allowed(&state(true, true).commands, op),
            Err("world-ops-allowlist")
        );
        let response = panel_routes(state(true, true))
            .layer(Extension(context))
            .oneshot(post(name)?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{name}");
        assert_eq!(
            std::mem::take(&mut *viewer.checked.lock().await),
            service::permissions(op)?,
            "{name}"
        );
        for (console, transport) in [(false, true), (true, false), (false, false)] {
            let router = panel_routes(state(console, transport)).layer(Extension(context));
            assert_eq!(
                router.clone().oneshot(post(name)?).await?.status(),
                StatusCode::NOT_FOUND,
                "{name}"
            );
            let request = Request::get(ROUTE_URL).body(Body::empty())?;
            assert_eq!(
                router.oneshot(request).await?.status(),
                StatusCode::NOT_FOUND,
                "{name}"
            );
        }
    }
    Ok(())
}

#[test]
fn adm2_world_ops_announcement_requires_a_successful_agent_receipt() {
    use control::Status;
    use service::AnnouncementStatus;

    let classify = AnnouncementStatus::from_receipt;
    assert!(classify(None) == AnnouncementStatus::Waiting);
    assert!(classify(Some((Status::Delivered, false, false))) == AnnouncementStatus::Waiting);
    assert!(classify(Some((Status::Delivered, true, false))) == AnnouncementStatus::Unknown);
    assert!(classify(Some((Status::Succeeded, false, false))) == AnnouncementStatus::Unknown);
    assert!(classify(Some((Status::Rejected, false, false))) == AnnouncementStatus::Refused);
    assert!(classify(Some((Status::Failed, true, false))) == AnnouncementStatus::Refused);
    assert!(classify(Some((Status::Succeeded, true, true))) == AnnouncementStatus::Succeeded);
}
