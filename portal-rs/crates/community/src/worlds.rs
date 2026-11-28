//! Public registry metadata. Runtime health and population require an accepted
//! runtime-status authority; individual presence supplies neither claim.
//! Enable with PORTAL_WORLDS_ENABLED=true (default off). Freshness is configured
//! by PORTAL_WORLDS_FRESHNESS_SECONDS (default 120); invalid values disable routes.
use askama::Template;
use axum::{
    Extension, Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use oteryn_gameauth::runtime::{self, EvidenceState};
use oteryn_internal_api::canonical;
use oteryn_web::Language;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

mod uptime;
pub(crate) use uptime::world_id;

#[derive(Clone, Debug)]
pub struct Config {
    pub enabled: bool,
    pub freshness_seconds: u64,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            freshness_seconds: 120,
        }
    }
}
#[derive(Clone, Debug)]
struct Worlds {
    db: PgPool,
    staff_host: Option<String>,
    show_online_link: bool,
}
struct Projection {
    freshness_seconds: u64,
    runtime: runtime::Settings,
}

fn configured_projection() -> Option<Projection> {
    let freshness_seconds = std::env::var("PORTAL_WORLDS_FRESHNESS_SECONDS")
        .map_or(Some(120), |s| s.parse::<u64>().ok().filter(|n| *n > 0))?;
    Some(Projection {
        freshness_seconds,
        runtime: runtime::configured_settings(|key| std::env::var(key).ok()),
    })
}

pub fn configured_router(db: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    if std::env::var("PORTAL_WORLDS_ENABLED").as_deref() != Ok("true") {
        return Ok(Router::new());
    }
    let Some(projection) = configured_projection() else {
        return Ok(Router::new());
    };
    let staff_host = (std::env::var("OTERYN_ADMIN_PANEL").as_deref() == Ok("true"))
        .then(|| std::env::var("OTERYN_ADMIN_HOST").ok())
        .flatten();
    let show_online_link = std::env::var("PORTAL_ONLINE_ENABLED").as_deref() == Ok("true");
    let mut router = public_router(
        Worlds {
            db: db.clone(),
            staff_host: staff_host.clone(),
            show_online_link,
        },
        projection,
    );
    if staff_host.is_some() {
        router = router.merge(oteryn_admin::web::configured_guard(
            uptime::staff_routes(db.clone()),
            db,
            uptime::NOTICE_PERMISSION,
        )?);
    }
    Ok(router)
}
pub fn router(db: PgPool, config: Config) -> Router {
    router_with_runtime(
        db,
        config,
        runtime::configured_settings(|key| std::env::var(key).ok()),
    )
}

/// Build the public World routes with explicit runtime status settings.
pub fn router_with_runtime(db: PgPool, config: Config, runtime: runtime::Settings) -> Router {
    if !config.enabled || config.freshness_seconds == 0 {
        return Router::new();
    }
    public_router(
        Worlds {
            db,
            staff_host: None,
            show_online_link: false,
        },
        Projection {
            freshness_seconds: config.freshness_seconds,
            runtime,
        },
    )
}

fn public_router(worlds: Worlds, projection: Projection) -> Router {
    Router::new()
        .route("/worlds", get(page))
        .route("/pl/worlds", get(page))
        .route("/en/worlds", get(page))
        .route("/api/v1/worlds", get(api))
        .route_layer(Extension(Arc::new(projection)))
        .route("/{lang}/worlds/{world}/uptime", get(uptime::public))
        .with_state(worlds)
        .layer(middleware::from_fn(response_policy))
}
async fn response_policy(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    for (name, value) in [
        (
            "content-security-policy",
            "default-src 'none'; style-src 'self'; img-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
        (
            "strict-transport-security",
            "max-age=63072000; includeSubDomains",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "strict-origin-when-cross-origin"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=(), payment=(), usb=()",
        ),
    ] {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    if !response.headers().contains_key(header::CACHE_CONTROL) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}
#[derive(Debug)]
struct World {
    id: Uuid,
    name: String,
    pvp: Option<String>,
    location: Option<String>,
    status: &'static str,
    count: Option<i32>,
    as_of: Option<String>,
}

async fn registry(db: &PgPool) -> Result<Vec<World>, sqlx::Error> {
    let rows = sqlx::query("SELECT id, name, pvp_type, location FROM world_status ORDER BY name COLLATE \"C\", id LIMIT 257").fetch_all(db).await?;
    if rows.len() > 256 {
        return Err(sqlx::Error::Protocol(
            "world catalogue exceeds serving bound".into(),
        ));
    }
    rows.into_iter()
        .map(|row| {
            Ok(World {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
                pvp: row.try_get("pvp_type")?,
                location: row.try_get("location")?,
                status: "unknown",
                count: None,
                as_of: None,
            })
        })
        .collect()
}

#[derive(sqlx::FromRow)]
struct Channel {
    world_id: Uuid,
    channel_id: Uuid,
    route_revision: String,
    channel_count: i64,
}

struct WorldReports {
    channel_count: i64,
    ready_count: i64,
    oldest: i64,
}

impl Projection {
    async fn read(&self, db: &PgPool) -> Result<Vec<World>, sqlx::Error> {
        let mut worlds = registry(db).await?;
        if !self.runtime.enabled || worlds.is_empty() {
            return Ok(worlds);
        }
        // Fall back to registry metadata if runtime evidence cannot be obtained promptly.
        let _ = tokio::time::timeout(
            Duration::from_millis(2500),
            self.project_runtime(db, &mut worlds),
        )
        .await;
        Ok(worlds)
    }

    async fn project_runtime(&self, db: &PgPool, worlds: &mut [World]) -> Result<(), sqlx::Error> {
        let listed: BTreeSet<_> = worlds.iter().map(|world| world.id).collect();
        let scopes: BTreeSet<_> = self
            .runtime
            .peers
            .iter()
            .flat_map(|peer| peer.scopes.iter().copied())
            .filter(|(world, _)| listed.contains(world))
            .collect();
        if scopes.is_empty() {
            return Ok(());
        }
        let mut tx = db.begin().await?;
        sqlx::query("SET LOCAL statement_timeout = '2500ms'")
            .execute(&mut *tx)
            .await?;
        // read_in holds the shared epoch and scope locks for the transaction.
        let mut reports = HashMap::new();
        for (world, channel) in scopes {
            let Ok(obs) = runtime::read_in(&mut tx, &self.runtime, world, channel, 0).await else {
                continue;
            };
            let (EvidenceState::Fresh, Some(content), Some(observed_at)) =
                (obs.state, obs.content, obs.observed_at)
            else {
                continue;
            };
            if let (Some(canonical::Value::String(revision)), Some(canonical::Value::Bool(ready))) =
                (content.get("route_revision"), content.get("ready"))
            {
                reports.insert((world, channel), (revision.clone(), *ready, observed_at));
            }
        }
        if reports.is_empty() {
            return tx.commit().await;
        }

        // Read current topology after the report locks. Count every channel,
        // including those without a configured publisher or matching report.
        let (world_ids, channel_ids): (Vec<_>, Vec<_>) = reports.keys().copied().unzip();
        let channels = sqlx::query_as::<_, Channel>(
            "WITH membership AS (
                 SELECT world_id, count(*) AS channel_count FROM game_channels
                 WHERE world_id=ANY($1) GROUP BY world_id
             )
             SELECT c.world_id, c.channel_id, c.native_route_revision AS route_revision,
                    m.channel_count
             FROM unnest($1::uuid[], $2::uuid[]) AS scope(world_id,channel_id)
             JOIN game_channels c USING (world_id,channel_id)
             JOIN membership m USING (world_id)
             WHERE c.native_route_revision IS NOT NULL",
        )
        .bind(&world_ids)
        .bind(&channel_ids)
        .fetch_all(&mut *tx)
        .await?;
        // Use one serving clock after every potential wait, so early observations
        // cannot age out while the remaining channels are being read.
        let clock: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        let freshness = self
            .freshness_seconds
            .min(u64::from(self.runtime.freshness_seconds));
        let uncertainty = i64::from(self.runtime.clock_uncertainty_seconds);
        let mut qualified = HashMap::<Uuid, WorldReports>::new();
        for channel in channels {
            let Some((revision, ready, observed)) =
                reports.remove(&(channel.world_id, channel.channel_id))
            else {
                continue;
            };
            let age = clock.saturating_sub(observed).saturating_add(uncertainty);
            if revision == channel.route_revision
                && u64::try_from(age).is_ok_and(|age| age <= freshness)
            {
                let world = qualified.entry(channel.world_id).or_insert(WorldReports {
                    channel_count: channel.channel_count,
                    ready_count: 0,
                    oldest: observed,
                });
                world.ready_count += i64::from(ready);
                world.oldest = world.oldest.min(observed);
            }
        }
        for world in worlds {
            let Some(qualified) = qualified.remove(&world.id) else {
                continue;
            };
            world.status = if qualified.ready_count == qualified.channel_count {
                "online"
            } else {
                "degraded"
            };
            world.as_of = OffsetDateTime::from_unix_timestamp(qualified.oldest)
                .ok()
                .and_then(|at| at.format(&Rfc3339).ok());
        }
        Ok(())
    }
}

async fn read(state: &Worlds) -> Result<Vec<World>, sqlx::Error> {
    let projection = configured_projection()
        .ok_or_else(|| sqlx::Error::Protocol("invalid World freshness threshold".into()))?;
    projection.read(&state.db).await
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
async fn api(
    State(state): State<Worlds>,
    Extension(projection): Extension<Arc<Projection>>,
    headers: HeaderMap,
) -> Response {
    let Ok(worlds) = projection.read(&state.db).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let generated_at = now();
    let worlds: Vec<Value> = worlds
        .iter()
        .map(|w| json!({"id":w.id,"name":w.name,"status":w.status,"players_online":w.count}))
        .collect();
    // Weak validators ignore generation time (Unix seconds), while tracking all
    // public world fields, including registry changes and freshness transitions.
    let etag = format!(
        "W/\"{:x}\"",
        Sha256::digest(json!({"schema":1,"worlds":worlds}).to_string())
    );
    let unchanged = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|tag| {
            let tag = tag.trim();
            tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == &etag[2..]
        });
    let mut response = if unchanged {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        axum::Json(json!({"schema":1,"generated_at":generated_at,"worlds":worlds})).into_response()
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        response.headers_mut().insert(header::ETAG, etag);
    }
    response
}
#[derive(Template)]
#[template(path = "pages/worlds.html", config = "src/worlds_askama.toml")]
struct Page {
    lang: &'static str,
    language: Language,
    worlds: Vec<World>,
}
fn language(path: &str, headers: &HeaderMap) -> Language {
    if path.starts_with("/en/") {
        return Language::En;
    }
    if path.starts_with("/pl/") {
        return Language::Pl;
    }
    for value in headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
    {
        for part in value.split(';') {
            match part.trim() {
                "portal_language=en" => return Language::En,
                "portal_language=pl" => return Language::Pl,
                _ => {}
            }
        }
    }
    if headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.starts_with("en"))
    {
        Language::En
    } else {
        Language::Pl
    }
}
async fn page(
    State(state): State<Worlds>,
    Extension(projection): Extension<Arc<Projection>>,
    request: Request,
) -> Response {
    let language = language(request.uri().path(), request.headers());
    let Ok(worlds) = projection.read(&state.db).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    localized(
        oteryn_web::render(&Page {
            lang: language.code(),
            language,
            worlds,
        }),
        language,
    )
}

fn localized(mut response: Response, language: Language) -> Response {
    response.headers_mut().insert(
        header::CONTENT_LANGUAGE,
        HeaderValue::from_static(language.code()),
    );
    response.headers_mut().insert(
        header::VARY,
        HeaderValue::from_static("Accept-Language, Cookie"),
    );
    response
}

/// Status for the home page from the same authority as the
/// worlds page. `None` when the module is off or its source is unavailable.
pub async fn home_status(db: &PgPool) -> Option<oteryn_ui::HomeStatus> {
    if std::env::var("PORTAL_WORLDS_ENABLED").as_deref() != Ok("true") {
        return None;
    }
    let state = Worlds {
        db: db.clone(),
        staff_host: None,
        show_online_link: false,
    };
    home_status_for(&state).await
}
async fn home_status_for(state: &Worlds) -> Option<oteryn_ui::HomeStatus> {
    let worlds = read(state).await.ok()?;
    if worlds.is_empty() {
        return None;
    }
    let fresh = worlds.iter().filter(|w| w.status != "unknown").count();
    let first = worlds[0].pvp.clone();
    let pvp = first.filter(|p| !p.is_empty() && worlds.iter().all(|w| w.pvp.as_deref() == Some(p)));
    Some(oteryn_ui::HomeStatus {
        // Population needs its own qualified World aggregate.
        online: None,
        worlds_fresh: fresh,
        worlds_total: worlds.len(),
        pvp,
        as_of: worlds.into_iter().filter_map(|w| w.as_of).max(),
    })
}

#[cfg(test)]
#[path = "worlds_audit_tests.rs"]
mod audit_tests;
