#![allow(clippy::unwrap_used, clippy::panic)]
use super::tests::{cleanup, database, identities, response, settings};
use super::*;
use axum::http::StatusCode;

const WORLD: &str = "01934f10-7c02-7001-805b-3b1122334401";
const POLICY: &str = r#"{"contract_version":1,"operation":"PublishWorldCreationPolicyV1","source_authority":"oteryn:character-authority:primary","world_id":"01934f10-7c02-7001-805b-3b1122334401","vocation_at_creation":"FORBIDDEN","policy_revision":"2","observed_at":"1790000000"}"#;

fn app(pool: PgPool, vocationless_enabled: bool) -> axum::Router {
    router(
        Commands::new(
            pool,
            Settings {
                vocationless_enabled,
                ..settings()
            },
        ),
        identities(),
    )
}

#[tokio::test]
async fn policy_route_is_off_by_default_guarded_and_strict() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unreachable")
        .unwrap();
    assert_eq!(
        response(app(pool.clone(), false), "world-policy", POLICY, Some(1))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let on = app(pool, true);
    for peer in [None, Some(2)] {
        assert_eq!(
            response(on.clone(), "world-policy", POLICY, peer).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    for bad in [
        POLICY.replace("FORBIDDEN", "OPTIONAL"),
        POLICY.replace("\"2\"", "\"0\""),
        POLICY.replace("\"2\"", "2"),
        POLICY.replace("\"2\"", "\"9223372036854775808\""),
        POLICY.replace(
            "PublishWorldCreationPolicyV1",
            "PublishWorldCreationPolicyV2",
        ),
        POLICY.replace("}", ",\"extra\":\"x\"}"),
        POLICY.replace(WORLD, &WORLD.to_uppercase()),
        format!("{POLICY}\n"),
    ] {
        assert_ne!(bad, POLICY);
        assert_eq!(
            response(on.clone(), "world-policy", &bad, Some(1)).await.0,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
}

#[tokio::test]
async fn db_only_a_higher_revision_replaces_the_world_rule() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    for migration in [
        include_str!("../../../../migrations/20261105190000_t25_world_registry.sql"),
        include_str!("../../../../migrations/20261224110000_character_creation_policies.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&pool).await.unwrap();
    }
    let world = Uuid::parse_str(WORLD).unwrap();
    let on = app(pool.clone(), true);
    let send = |body: String| {
        let on = on.clone();
        async move { response(on, "world-policy", &body, Some(1)).await }
    };
    let held = async || {
        policy::vocation_in_game(&mut pool.acquire().await.unwrap(), world)
            .await
            .unwrap()
    };
    assert_eq!(send(POLICY.into()).await.0, StatusCode::NOT_FOUND);
    sqlx::query("INSERT INTO world_status(id,name) VALUES ($1,'Test World')")
        .bind(world)
        .execute(&pool)
        .await
        .unwrap();
    assert!(!held().await, "no policy requires the vocation");
    let accepted = |revision| {
        (
            StatusCode::OK,
            format!(
                r#"{{"contract_version":1,"result":"accepted","world_id":"{WORLD}","policy_revision":"{revision}"}}"#
            ),
        )
    };
    let conflict = |revision| {
        let (_, body) = accepted(revision);
        (StatusCode::CONFLICT, body.replace("accepted", "conflict"))
    };
    for _ in 0..2 {
        assert_eq!(send(POLICY.into()).await, accepted(2));
        assert!(held().await);
    }
    let required = POLICY.replace("FORBIDDEN", "REQUIRED");
    for stale in [required.clone(), required.replace("\"2\"", "\"1\"")] {
        assert_eq!(send(stale).await, conflict(2));
        assert!(held().await);
    }
    assert_eq!(
        send(required.replace("\"2\"", "\"10\"")).await,
        accepted(10)
    );
    assert!(!held().await);
    cleanup(pool, admin, schema).await;
}
