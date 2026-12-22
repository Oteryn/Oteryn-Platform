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
            world: "world/a",
            character: "c+1",
            choices,
            csrf: "verified".into(),
            dossier: "/admin/console/players".into(),
            sanctions: false,
            enforcement: None,
            support_sanctions: false,
            staff: None,
            rename: None,
            corrections: vec![],
            deletion: None,
            placement: None,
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
        assert!(html.contains(&format!(
            "action=\"/{lang}/admin/console/characters/world%2Fa/c%2B1?operation=player.message\""
        )));
        assert!(html.contains("value=\"temple\""));
        assert!(html.contains("value=\"coordinates\""));
        assert!(!html.contains("preview_digest"));
        assert!(!html.contains("/admin/moderation/enforcement/create"));
    }
    Ok(())
}

#[tokio::test]
async fn postgres_character_actions_repeated_views_append_distinct_audit_events() -> TestResult {
    use oteryn_web::session::{SessionLayer, middleware};
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = sqlx::PgPool::connect(&url).await?;
    let schema = format!("adm2_character_views_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result: TestResult = async {
        oteryn_db::migrate(&pool).await?;
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
             VALUES($1,'fixture','active',clock_timestamp(),'en') RETURNING id")
            .bind(format!("{}@example.invalid", Uuid::now_v7())).fetch_one(&pool).await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_support'")
            .bind(account).execute(&pool).await?;
        let store = control::Store::new(pool.clone(), control::Config { enabled: true });
        let app = routes(&Commands::new(pool.clone(), store, None, true))
            .layer(Extension(CheckContext {
                account,
                require_staff_mfa: false,
                mfa_verified: false,
                session_proof: None,
            }))
            .layer(axum::middleware::from_fn_with_state(SessionLayer::new(pool.clone()), middleware));
        for _ in 0..2 {
            let response = app.clone().oneshot(Request::builder()
                .uri("/en/admin/console/characters/world-a/character-a").body(Body::empty())?).await?;
            assert_eq!(response.status(), StatusCode::OK);
        }
        let views: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT request_id) FROM audit_log WHERE actor=$1
             AND action='console.character_actions.viewed' AND target='world-a/character-a'")
            .bind(account).fetch_one(&pool).await?;
        assert_eq!(views, 2);
        // The lift form lists existing bans, so it also needs the right to read them.
        sqlx::query(
            "INSERT INTO role_permissions(role_id,permission)
             SELECT id,'game.sanction.ban' FROM roles WHERE key='game_support'")
            .execute(&pool).await?;
        let staff_app = routes(&Commands::new(
            pool.clone(),
            control::Store::new(pool.clone(), control::Config { enabled: true })
                .with_phase2_allowlist(control::Phase2Allowlist::new(vec!["staff.unban".into()])?),
            None,
            true,
        ))
        .layer(Extension(CheckContext {
            account,
            require_staff_mfa: false,
            mfa_verified: false,
            session_proof: None,
        }))
        .layer(axum::middleware::from_fn_with_state(SessionLayer::new(pool.clone()), middleware));
        let uri = format!("/en/admin/console/characters/{}/{}", Uuid::now_v7(), Uuid::now_v7());
        for expected in ["character-actions-agent-unavailable", "character-actions-permission"] {
            let response = staff_app.clone()
                .oneshot(Request::builder().uri(&uri).body(Body::empty())?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
            let body = String::from_utf8(body.to_vec())?;
            let heading = format!("<h3>{}</h3>", text("en", "staff-unban"));
            let lift = body.split(&heading).nth(1).ok_or("no lift section")?;
            let lift = lift.split("</section>").next().ok_or("open section")?;
            let message = locale::message("en", expected, None, false).ok_or("no text")?;
            assert!(lift.contains(&message), "{expected}: {lift}");
            sqlx::query("DELETE FROM role_permissions WHERE permission='game.sanction.read'")
                .execute(&pool).await?;
        }
        Ok(())
    }.await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    result
}
