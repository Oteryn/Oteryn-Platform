//! Public status composition over Registry membership and GameAuth's fenced read model.

use std::{sync::Arc, time::Duration};

use axum::Router;
use oteryn_community::worlds::{self, ChannelEvidence, Evidence, EvidenceRead, StatusSource};
use oteryn_gameauth::runtime::{self, EvidenceState};
use oteryn_internal_api::canonical::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

const CHANNEL_LIMIT: usize = 256;
const READ_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn configured_router(db: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let settings = runtime::configured_settings(|key| std::env::var(key).ok());
    worlds::configured_router_with_status(db.clone(), source(db, settings))
}

fn source(db: PgPool, settings: runtime::Settings) -> Option<Arc<dyn StatusSource>> {
    settings
        .enabled
        .then(|| Arc::new(RuntimeStatus { db, settings }) as Arc<dyn StatusSource>)
}

struct RuntimeStatus {
    db: PgPool,
    settings: runtime::Settings,
}

impl StatusSource for RuntimeStatus {
    fn read<'a>(&'a self, worlds: &'a [Uuid]) -> EvidenceRead<'a> {
        Box::pin(async {
            if worlds.is_empty() {
                return Evidence::default();
            }
            // A busy or unavailable runtime source leaves the registry readable.
            tokio::time::timeout(READ_TIMEOUT, self.read_snapshot(worlds))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        })
    }
}

impl RuntimeStatus {
    async fn read_snapshot(&self, worlds: &[Uuid]) -> Result<Evidence, sqlx::Error> {
        let mut tx = self.db.begin().await?;
        // GameAuth must see ownership changes committed while its fence waits.
        sqlx::raw_sql(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
             SET LOCAL lock_timeout = '500ms';
             SET LOCAL statement_timeout = '2s'",
        )
        .execute(&mut *tx)
        .await?;
        let scopes = current_scopes(&mut tx, worlds).await?;
        if scopes.len() > CHANNEL_LIMIT {
            // A partial registry inventory cannot establish world readiness.
            return Ok(Evidence::default());
        }
        let mut evidence = Evidence::default();
        for &(world, channel) in &scopes {
            let observation = runtime::read_in(&mut tx, &self.settings, world, channel, 0)
                .await
                .ok();
            evidence
                .channels
                .entry(world)
                .or_default()
                .push(self.public_evidence(observation));
        }
        // Membership can change independently of GameAuth's fence.
        if current_scopes(&mut tx, worlds).await? != scopes {
            return Ok(Evidence::default());
        }
        // Check the clock after all fence waits so early channels can age out.
        let checked_at: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        evidence.checked_at = u64::try_from(checked_at).unwrap_or_default();
        Ok(evidence)
    }

    fn public_evidence(&self, observation: Option<runtime::Observation>) -> ChannelEvidence {
        let Some(observation) = observation else {
            return ChannelEvidence::Unknown;
        };
        let Some(observed_at) = observation
            .observed_at
            .and_then(|at| u64::try_from(at).ok())
        else {
            return ChannelEvidence::Unknown;
        };
        match observation.state {
            EvidenceState::Stale => ChannelEvidence::Stale { observed_at },
            EvidenceState::Fresh => match observation.content.as_ref().and_then(|v| v.get("ready"))
            {
                Some(Value::Bool(ready)) => ChannelEvidence::Fresh {
                    observed_at,
                    ready: *ready,
                    fresh_through: observed_at.saturating_add(u64::from(
                        self.settings
                            .freshness_seconds
                            .saturating_sub(self.settings.clock_uncertainty_seconds),
                    )),
                },
                _ => ChannelEvidence::Unknown,
            },
            EvidenceState::Invalid | EvidenceState::Unavailable => ChannelEvidence::Unknown,
        }
    }
}

async fn current_scopes(
    db: &mut PgConnection,
    worlds: &[Uuid],
) -> Result<Vec<(Uuid, Uuid)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT world_id, channel_id FROM game_channels
         WHERE world_id = ANY($1) ORDER BY world_id, channel_id LIMIT $2",
    )
    .bind(worlds)
    .bind((CHANNEL_LIMIT + 1) as i64)
    .fetch_all(db)
    .await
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
        sqlx::query("INSERT INTO game_channels(world_id,channel_id) VALUES($1,$2)")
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
