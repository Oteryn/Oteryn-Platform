//! Public status composition over Registry membership and GameAuth's fenced read model.

use axum::Router;
use oteryn_community::worlds::{self, runtime_status};
use sqlx::PgPool;

pub(super) fn configured_router(db: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    worlds::configured_router_with_status(db.clone(), runtime_status::configured_source(db))
}

#[cfg(test)]
fn source(
    db: PgPool,
    settings: oteryn_gameauth::runtime::Settings,
) -> Option<std::sync::Arc<dyn worlds::StatusSource>> {
    runtime_status::source(db, settings)
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_community::worlds;
    use oteryn_gameauth::runtime;
    use serde_json::{Value, json};
    use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};
    use tower::ServiceExt;
    use uuid::Uuid;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn app(db: &PgPool, settings: &runtime::Settings) -> Router {
        oteryn_web::router(oteryn_web::AppState { db: db.clone() }, "../../static").merge(
            worlds::router_with_status(
                db.clone(),
                worlds::Config {
                    enabled: true,
                    ..Default::default()
                },
                super::source(db.clone(), settings.clone()),
            ),
        )
    }

    async fn api(
        app: &Router,
        tag: Option<&str>,
    ) -> Result<(String, Value), Box<dyn std::error::Error>> {
        let mut request = Request::get("/api/v1/worlds");
        if let Some(tag) = tag {
            request = request.header(header::IF_NONE_MATCH, tag);
        }
        let response = app.clone().oneshot(request.body(Body::empty())?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let tag = response.headers()[header::ETAG].to_str()?.to_owned();
        let bytes = to_bytes(response.into_body(), 100_000).await?;
        Ok((tag, serde_json::from_slice(&bytes)?))
    }

    async fn seed_report(
        db: &PgPool,
        world: Uuid,
        channel: Uuid,
        observed_at: i64,
        owned: bool,
    ) -> TestResult {
        const NODE: &str = "private-runtime-node";
        // Reports count only for the route revision the channel currently serves.
        sqlx::query("INSERT INTO game_channels(world_id,channel_id,native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision) VALUES($1,$2,'runtime.invalid',7172,'runtime.invalid',1,'route.1')")
            .bind(world)
            .bind(channel)
            .execute(db)
            .await?;
        if owned {
            sqlx::query("INSERT INTO native_scope_assignments(world_id,channel_id,assignment_epoch,ownership_generation,node_identity,assigned_at) VALUES($1,$2,1,1,$3,1)")
                .bind(world).bind(channel).bind(NODE).execute(db).await?;
        }
        let content = json!({
            "source_authority": "game",
            "world_id": world,
            "channel_id": channel,
            "node_id": Uuid::nil(),
            "assignment_epoch": "1",
            "scope_ownership_generation": "1",
            "source_revision": "1",
            "decision_identity": "private-publication",
            "ready": true,
            "published_at": "10",
            "protocol_major": 1,
            "transport_profile": 1,
            "route_revision": "route.1",
            "runtime_observation_revision": "obs.1",
            "ruleset_revision": "rules.1",
            "content_revision": "content.1",
            "map_revision": "map.1",
            "world_policy_revision": "policy.1",
            "offer_revision": "offer.1"
        });
        sqlx::query("INSERT INTO native_runtime_status_reports(world_id,channel_id,assignment_epoch,scope_ownership_generation,source_revision,node_identity,content_json,observed_at) VALUES($1,$2,1,1,1,$3,$4,$5)")
            .bind(world).bind(channel).bind(NODE).bind(content.to_string()).bind(observed_at).execute(db).await?;
        Ok(())
    }

    async fn check_projection(db: &PgPool) -> TestResult {
        let [
            mixed,
            unknown,
            fresh_channel,
            stale_channel,
            unowned_channel,
        ] = [(); 5].map(|()| Uuid::now_v7());
        sqlx::query("INSERT INTO world_status(id,name) VALUES($1,'Mixed'),($2,'Unknown')")
            .bind(mixed)
            .bind(unknown)
            .execute(db)
            .await?;
        let at: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(db)
                .await?;
        seed_report(db, mixed, fresh_channel, at, true).await?;
        seed_report(db, mixed, stale_channel, at - 300, true).await?;
        seed_report(db, unknown, unowned_channel, at, false).await?;

        let settings = runtime::configured_settings(|key| match key {
            "GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED" => Some("true".into()),
            "GAME_AUTH_NATIVE_RUNTIME_STATUS_FRESHNESS_SECONDS" => Some("60".into()),
            "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES" => Some(
                json!({
                    "private-runtime-node": [
                        format!("{mixed}/{fresh_channel}"),
                        format!("{mixed}/{stale_channel}"),
                        format!("{unknown}/{unowned_channel}")
                    ]
                })
                .to_string(),
            ),
            _ => None,
        });
        let (_, disabled) = api(&app(db, &runtime::Settings::default()), None).await?;
        assert_eq!(disabled["worlds"][0]["status"], "unknown");
        assert!(disabled["worlds"][0].get("observed_at").is_none());

        let public = app(db, &settings);
        let (tag, mixed_response) = api(&public, None).await?;
        assert_eq!(mixed_response["worlds"][0]["status"], "degraded");
        assert_eq!(mixed_response["worlds"][0]["observed_at"], at - 300);
        let generated = mixed_response["generated_at"]
            .as_i64()
            .ok_or("missing generation time")?;
        assert_eq!(
            mixed_response["worlds"][0]["observation_age_seconds"],
            generated - (at - 300)
        );
        assert!(mixed_response["worlds"][0]["players_online"].is_null());
        assert_eq!(
            mixed_response["worlds"][1],
            json!({
                "id": unknown, "name": "Unknown", "status": "unknown", "players_online": null
            })
        );
        let raw = mixed_response.to_string();
        for private in [
            fresh_channel.to_string(),
            stale_channel.to_string(),
            "private-runtime-node".into(),
            "private-publication".into(),
        ] {
            assert!(!raw.contains(&private));
        }

        for (path, status) in [
            ("/en/worlds", "Degraded"),
            ("/pl/worlds", "Ograniczone działanie"),
        ] {
            let response = public
                .clone()
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
            assert!(html.contains(status));
            assert!(html.contains(" s)"));
        }

        sqlx::query("UPDATE native_runtime_status_reports SET observed_at=$2 WHERE channel_id=$1")
            .bind(stale_channel)
            .bind(at - 150)
            .execute(db)
            .await?;
        let (updated_tag, updated) = api(&public, Some(&tag)).await?;
        assert_ne!(updated_tag, tag);
        assert_eq!(updated["worlds"][0]["status"], "degraded");
        assert_eq!(updated["worlds"][0]["observed_at"], at - 150);

        sqlx::query("DELETE FROM game_channels WHERE world_id=$1 AND channel_id=$2")
            .bind(mixed)
            .bind(stale_channel)
            .execute(db)
            .await?;
        let (_, retired) = api(&public, Some(&updated_tag)).await?;
        assert_eq!(retired["worlds"][0]["status"], "online");
        assert_eq!(retired["worlds"][0]["observed_at"], at);
        assert!(retired["worlds"][0]["players_online"].is_null());

        sqlx::query("UPDATE native_runtime_status_reports SET observed_at=$2 WHERE channel_id=$1")
            .bind(fresh_channel)
            .bind(at - 150)
            .execute(db)
            .await?;
        let (_, stale) = api(&public, None).await?;
        assert_eq!(stale["worlds"][0]["status"], "stale");
        assert_eq!(stale["worlds"][0]["observed_at"], at - 150);

        sqlx::query(
            "UPDATE native_scope_assignments SET ownership_generation=2 WHERE channel_id=$1",
        )
        .bind(fresh_channel)
        .execute(db)
        .await?;
        let (_, superseded) = api(&public, None).await?;
        assert_eq!(
            superseded["worlds"][0],
            json!({
                "id": mixed, "name": "Mixed", "status": "unknown", "players_online": null
            })
        );
        sqlx::query("UPDATE native_scope_assignments SET node_identity=NULL,assigned_at=NULL,revoked_at=$2 WHERE channel_id=$1")
            .bind(fresh_channel).bind(at).execute(db).await?;
        let (_, revoked) = api(&public, None).await?;
        assert_eq!(revoked["worlds"], superseded["worlds"]);
        Ok(())
    }

    #[tokio::test]
    async fn public_worlds_use_only_current_fenced_channel_evidence() -> TestResult {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL").map_err(|_| "PostgreSQL required")?;
        let admin = PgPool::connect(&url).await?;
        let schema = format!("world_status_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let options = admin
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", schema.as_str())]);
        let db = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await?;
        oteryn_db::migrate(&db).await?;
        let result = check_projection(&db).await;
        db.close().await;
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
        result
    }
}
