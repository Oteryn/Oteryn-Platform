//! Public registry metadata with runtime health projected from GameAuth's fenced
//! runtime-status read model ([`runtime_status`]). Each world is `online`,
//! `degraded`, `stale` (only old evidence) or `unknown` (none); `observed_at` and
//! `observation_age_seconds` name the oldest exposed observation. A report counts
//! only for a current channel whose route revision it names. Population requires
//! an accepted aggregate authority; individual presence supplies no claim.
//! Enable with PORTAL_WORLDS_ENABLED=true (default off). Freshness is configured
//! by PORTAL_WORLDS_FRESHNESS_SECONDS (default 120); invalid values disable routes.
use askama::Template;
use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use oteryn_web::Language;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub mod runtime_status;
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
/// Evidence for each current channel. Only the freshness and readiness fields
/// required by the public projection cross the composition boundary.
#[derive(Debug)]
pub enum ChannelEvidence {
    Unknown,
    Stale {
        observed_at: u64,
    },
    Fresh {
        observed_at: u64,
        ready: bool,
        fresh_through: u64,
    },
}

#[derive(Debug, Default)]
pub struct Evidence {
    pub checked_at: u64,
    /// Added to every observation age before the public freshness check.
    pub clock_uncertainty_seconds: u64,
    pub channels: BTreeMap<Uuid, Vec<ChannelEvidence>>,
}

pub type EvidenceRead<'a> = Pin<Box<dyn Future<Output = Evidence> + Send + 'a>>;

pub trait StatusSource: Send + Sync {
    fn read<'a>(&'a self, worlds: &'a [Uuid]) -> EvidenceRead<'a>;
}

#[derive(Clone)]
struct Worlds {
    db: PgPool,
    staff_host: Option<String>,
    show_online_link: bool,
    freshness_seconds: u64,
    status_source: Option<Arc<dyn StatusSource>>,
}

fn configured_freshness() -> Option<u64> {
    std::env::var("PORTAL_WORLDS_FRESHNESS_SECONDS")
        .map_or(Some(120), |s| s.parse::<u64>().ok().filter(|n| *n > 0))
}

pub fn configured_router(db: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    configured_router_with_status(db, None)
}

pub fn configured_router_with_status(
    db: PgPool,
    status_source: Option<Arc<dyn StatusSource>>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let Some(freshness_seconds) = configured_freshness() else {
        return Ok(Router::new());
    };
    if std::env::var("PORTAL_WORLDS_ENABLED").as_deref() != Ok("true") {
        return Ok(Router::new());
    }
    let staff_host = (std::env::var("OTERYN_ADMIN_PANEL").as_deref() == Ok("true"))
        .then(|| std::env::var("OTERYN_ADMIN_HOST").ok())
        .flatten();
    let show_online_link = std::env::var("PORTAL_ONLINE_ENABLED").as_deref() == Ok("true");
    let mut router = public_router(Worlds {
        db: db.clone(),
        staff_host: staff_host.clone(),
        show_online_link,
        freshness_seconds,
        status_source,
    });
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
    router_with_status(db, config, None)
}

pub fn router_with_status(
    db: PgPool,
    config: Config,
    status_source: Option<Arc<dyn StatusSource>>,
) -> Router {
    if !config.enabled || config.freshness_seconds == 0 {
        return Router::new();
    }
    public_router(Worlds {
        db,
        staff_host: None,
        show_online_link: false,
        freshness_seconds: config.freshness_seconds,
        status_source,
    })
}

fn public_router(worlds: Worlds) -> Router {
    Router::new()
        .route("/worlds", get(page))
        .route("/pl/worlds", get(page))
        .route("/en/worlds", get(page))
        .route("/api/v1/worlds", get(api))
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
    id: String,
    name: String,
    pvp: Option<String>,
    location: Option<String>,
    status: &'static str,
    count: Option<i32>,
    observed_at: Option<u64>,
    observation_age_seconds: Option<u64>,
}

impl World {
    fn as_of_utc(&self) -> Option<String> {
        OffsetDateTime::from_unix_timestamp(self.observed_at?.try_into().ok()?)
            .ok()?
            .format(&Rfc3339)
            .ok()
    }
}

fn project(
    channels: &[ChannelEvidence],
    at: u64,
    freshness_seconds: u64,
    clock_uncertainty_seconds: u64,
) -> (&'static str, Option<u64>) {
    let mut has_fresh = false;
    let mut ready = 0;
    let mut oldest = None;
    for channel in channels {
        let observed_at = match *channel {
            ChannelEvidence::Unknown => continue,
            ChannelEvidence::Stale { observed_at } => observed_at,
            ChannelEvidence::Fresh {
                observed_at,
                ready: is_ready,
                fresh_through,
            } => {
                if at <= fresh_through
                    && at
                        .saturating_sub(observed_at)
                        .saturating_add(clock_uncertainty_seconds)
                        <= freshness_seconds
                {
                    has_fresh = true;
                    ready += usize::from(is_ready);
                }
                observed_at
            }
        };
        oldest = Some(oldest.map_or(observed_at, |time: u64| time.min(observed_at)));
    }
    let status = match (has_fresh, oldest) {
        (true, _) if ready == channels.len() => "online",
        (true, _) => "degraded",
        (false, Some(_)) => "stale",
        (false, None) => "unknown",
    };
    // The oldest trustworthy observation makes stale evidence visible in mixed worlds.
    (status, oldest)
}

async fn read(state: &Worlds) -> Result<(Vec<World>, u64), sqlx::Error> {
    // Presence snapshots grant neither runtime health nor aggregate authority.
    let rows = sqlx::query("SELECT id, name, pvp_type, location FROM world_status ORDER BY name COLLATE \"C\", id LIMIT 257").fetch_all(&state.db).await?;
    if rows.len() > 256 {
        return Err(sqlx::Error::Protocol(
            "world catalogue exceeds serving bound".into(),
        ));
    }
    let evidence = if let Some(source) = &state.status_source {
        let ids = rows
            .iter()
            .map(|row| row.try_get("id"))
            .collect::<Result<Vec<_>, _>>()?;
        source.read(&ids).await
    } else {
        Evidence::default()
    };
    let at = now().max(evidence.checked_at);
    let worlds = rows
        .into_iter()
        .map(|row| {
            let id: Uuid = row.try_get("id")?;
            let channels = evidence.channels.get(&id).map_or(&[][..], Vec::as_slice);
            let (status, observed_at) = project(
                channels,
                at,
                state.freshness_seconds,
                evidence.clock_uncertainty_seconds,
            );
            Ok(World {
                id: id.to_string(),
                name: row.try_get("name")?,
                pvp: row.try_get("pvp_type")?,
                location: row.try_get("location")?,
                status,
                count: None,
                observed_at,
                observation_age_seconds: observed_at.map(|t| at.saturating_sub(t)),
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok((worlds, at))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
async fn api(State(state): State<Worlds>, headers: HeaderMap) -> Response {
    let Ok((worlds, generated_at)) = read(&state).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let worlds: Vec<Value> = worlds
        .iter()
        .map(|w| {
            let mut world =
                json!({"id":w.id,"name":w.name,"status":w.status,"players_online":w.count});
            if let Some(observed_at) = w.observed_at {
                world["observed_at"] = json!(observed_at);
                world["observation_age_seconds"] = json!(w.observation_age_seconds);
            }
            world
        })
        .collect();
    // The weak validator omits envelope generation time and covers every world field,
    // including the timestamp and age of the oldest exposed observation.
    let etag = format!(
        "W/\"{}\"",
        hex::encode(Sha256::digest(
            json!({"schema":1,"worlds":worlds}).to_string()
        ))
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
    registry_only: bool,
}

impl Page {
    fn status_label(&self, status: &str) -> String {
        match (status, self.language) {
            ("degraded", Language::En) => "Degraded".into(),
            ("degraded", Language::Pl) => "Ograniczone działanie".into(),
            ("stale", Language::En) => "Stale".into(),
            ("stale", Language::Pl) => "Nieaktualny".into(),
            ("online", _) => self.language.text("worlds-online"),
            _ => self.language.text("worlds-unknown"),
        }
    }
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
async fn page(State(state): State<Worlds>, request: Request) -> Response {
    let language = language(request.uri().path(), request.headers());
    let Ok((worlds, _)) = read(&state).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    localized(
        oteryn_web::render(&Page {
            lang: language.code(),
            language,
            registry_only: worlds.iter().all(|world| world.observed_at.is_none()),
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

/// Status for the home page from the same authority as the worlds page.
/// `None` when the module is off or the registry is unavailable.
pub async fn home_status(db: &PgPool) -> Option<oteryn_ui::HomeStatus> {
    let freshness_seconds = configured_freshness()?;
    if std::env::var("PORTAL_WORLDS_ENABLED").as_deref() != Ok("true") {
        return None;
    }
    let state = Worlds {
        db: db.clone(),
        staff_host: None,
        show_online_link: false,
        freshness_seconds,
        status_source: runtime_status::configured_source(db.clone()),
    };
    home_status_for(&state).await
}
async fn home_status_for(state: &Worlds) -> Option<oteryn_ui::HomeStatus> {
    let (worlds, _) = read(state).await.ok()?;
    if worlds.is_empty() {
        return None;
    }
    // Worlds with fresh evidence; stale and unknown worlds are not counted.
    let fresh: Vec<&World> = worlds
        .iter()
        .filter(|w| matches!(w.status, "online" | "degraded"))
        .collect();
    let online = (!fresh.is_empty())
        .then(|| fresh.iter().map(|w| w.count.map(i64::from)).sum())
        .flatten();
    let first = worlds[0].pvp.clone();
    let pvp = first.filter(|p| !p.is_empty() && worlds.iter().all(|w| w.pvp.as_deref() == Some(p)));
    Some(oteryn_ui::HomeStatus {
        online,
        worlds_fresh: fresh.len(),
        worlds_total: worlds.len(),
        pvp,
        as_of: fresh.iter().filter_map(|w| w.as_of_utc()).max(),
    })
}

#[cfg(test)]
#[path = "worlds_audit_tests.rs"]
mod audit_tests;
