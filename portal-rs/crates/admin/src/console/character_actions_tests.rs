use super::*;
use axum::{body::Body, http::Request};
use serde_json::json;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const EXAMPLES: [(&str, &str, &str, &str); 4] = [
    (
        "player.kick",
        "destination_kind=&expected_session_generation=18446744073709551615",
        "destination_kind=&expected_session_generation=18446744073709551616",
        r#"{"expected_session_generation":"18446744073709551615"}"#,
    ),
    (
        "player.message",
        "destination_kind=&text=Please+contact+support.",
        "destination_kind=&text=",
        r#"{"text":"Please contact support."}"#,
    ),
    (
        "player.teleport",
        "destination_kind=temple",
        "destination_kind=temple&destination.position.x=1",
        r#"{"destination":{"kind":"temple"}}"#,
    ),
    (
        "player.teleport",
        "destination_kind=coordinates&destination.position.x=-12&destination.position.y=7&destination.position.z=0",
        "destination_kind=coordinates&destination.position.x=2147483648&destination.position.y=7&destination.position.z=0",
        r#"{"destination":{"kind":"coordinates","position":{"x":-12,"y":7,"z":0}}}"#,
    ),
];

fn decode(form: &str) -> Result<Vec<(String, String)>, serde_urlencoded::de::Error> {
    serde_urlencoded::from_str(&format!("_csrf=present&{form}"))
}

fn commands(
    console: bool,
    transport: bool,
    allowlisted: bool,
) -> Result<Commands, Box<dyn std::error::Error>> {
    let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let store = control::Store::new(pool.clone(), control::Config { enabled: transport });
    let allowlist = if allowlisted {
        CHARACTER_ACTIONS.into_iter().map(str::to_owned).collect()
    } else {
        vec![]
    };
    let store = store.with_phase2_allowlist(control::Phase2Allowlist::new(allowlist)?);
    Ok(Commands::new(pool, store, None, console))
}

#[test]
fn adm2_character_actions_build_schema_valid_params_and_refuse_invalid_input() -> TestResult {
    for (name, valid, invalid, expected) in EXAMPLES {
        let op = operations().find(|op| op.name == name).ok_or(name)?;
        let raw = params(op, decode(valid)?).ok_or(name)?;
        assert_eq!(raw, expected, "{name} canonical JSON");
        let parsed = parse_params(op, &raw)?;
        assert_eq!(parsed, serde_json::from_str::<Value>(expected)?);
        assert!(params(op, decode(invalid)?).is_none(), "{name}");
        assert!(
            params(op, decode(&format!("{valid}&character_id=other"))?).is_none(),
            "{name}"
        );
        assert!(
            params(op, decode(&format!("{valid}&destination_kind=temple"))?).is_none(),
            "{name}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn adm2_character_actions_disable_operations_outside_allowlist() -> TestResult {
    let state = commands(true, true, false)?;
    let allowlisted = commands(true, true, true)?;
    for op in operations() {
        assert_eq!(
            disabled(&state, None, op),
            Some("character-actions-not-allowed")
        );
        assert_eq!(
            disabled(&allowlisted, None, op),
            Some("character-actions-agent-unavailable")
        );
    }
    Ok(())
}

#[tokio::test]
async fn adm2_character_actions_require_matching_agent_advertisement() -> TestResult {
    let state = commands(true, true, true)?;
    for op in operations() {
        let mut owner = control::Agent {
            agent_id: "agent".into(),
            build: "test".into(),
            catalog_digest: vec![0; 32],
            advertised_operations: sqlx::types::Json(vec![control::AdvertisedOperation {
                operation: op.name.into(),
                operation_version: 2,
                kind: control::Kind::Command,
            }]),
            served_worlds: vec!["main".into()],
            served_nodes: vec![],
            owner_epoch: 1,
            last_seen_at: time::OffsetDateTime::now_utc(),
            connected: true,
        };
        assert_eq!(
            disabled(&state, Some(&owner), op),
            Some("character-actions-agent-unavailable")
        );
        owner.advertised_operations[0].operation_version = 1;
        owner.advertised_operations[0].kind = control::Kind::Query;
        assert_eq!(
            disabled(&state, Some(&owner), op),
            Some("character-actions-agent-unavailable")
        );
        owner.advertised_operations[0].kind = control::Kind::Command;
        assert_eq!(
            disabled(&state, Some(&owner), op),
            Some("character-actions-signer-unavailable")
        );
    }
    Ok(())
}

#[tokio::test]
async fn adm2_character_actions_flags_off_return_404() -> TestResult {
    for (console, transport) in [(false, true), (true, false), (false, false)] {
        let app = routes(&commands(console, transport, true)?);
        for method in ["GET", "POST"] {
            for op in CHARACTER_ACTIONS {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(format!(
                                "/en/admin/console/characters/main/c-1?operation={op}"
                            ))
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn adm2_character_actions_post_denies_viewer_without_operation_permission() -> TestResult {
    // A dossier viewer has admin access and permission to read players.
    let viewer = [Permission::Access, Permission::GamePlayerRead];
    for op in operations() {
        let scopes = control::commands::permissions(op)?;
        assert!(scopes.contains(&Permission::GamePlayerModerate));
        let check = |permission| {
            std::future::ready(if viewer.contains(&permission) {
                Ok(())
            } else {
                Err(rbac::Error::Denied)
            })
        };
        assert_eq!(
            authorize_preview(op, check).await,
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            authorize_preview(op, |_| std::future::ready(Ok(()))).await,
            Ok(())
        );
    }
    Ok(())
}

#[test]
fn adm2_character_actions_preserve_opaque_world_segment() -> TestResult {
    assert_eq!(
        url("pl", "world/a", "character-1"),
        "/pl/admin/console/characters/world%2Fa/character-1"
    );
    assert_eq!(
        target(("en".into(), "world/a".into(), "character-1".into()))
            .map_err(|status| status.to_string())?
            .1
            .world_id,
        Some("world/a".into())
    );
    assert!(target(("de".into(), "world-a".into(), "character-1".into())).is_err());
    let expected = json!({"world_id":"world/a","character_id":"character-1","node_id":null,"account_ref":null});
    let (_, target) = target(("en".into(), "world/a".into(), "character-1".into()))
        .map_err(|status| status.to_string())?;
    assert_eq!(serde_json::to_value(target)?, expected);
    Ok(())
}

#[test]
fn adm2_character_actions_localized_navigation_and_schema_controls() -> TestResult {
    for lang in ["en", "pl"] {
        assert!(
            !access::Page::new(lang, "players")
                .character_actions_label
                .is_empty()
        );
        let choices = operations()
            .map(|op| {
                Ok(Choice {
                    op: op.name,
                    label: text(lang, &op.name.replace('.', "-")),
                    disabled: None,
                    forms: fields(op).ok_or("operator fields")?,
                })
            })
            .collect::<Result<Vec<_>, &str>>()?;
        let html = Page {
            lang,
            world: "world-a",
            character: "c-1",
            choices,
            csrf: "verified".into(),
            dossier: "/admin/console/players".into(),
            sanctions: false,
            enforcement: None,
            support_sanctions: false,
        }
        .render()?;
        for field in [
            "expected_session_generation",
            "text",
            "destination.position.x",
            "destination.position.y",
            "destination.position.z",
        ] {
            assert!(html.contains(&format!("name=\"{field}\"")));
        }
        assert!(html.contains("value=\"temple\""));
        assert!(html.contains("value=\"coordinates\""));
        assert!(!html.contains("preview_digest"));
    }
    Ok(())
}
