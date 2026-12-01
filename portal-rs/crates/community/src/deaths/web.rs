use super::{now, wire, wire::Killer};
use askama::Template;
use axum::{
    Router,
    extract::{OriginalUri, Path, RawQuery, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::get,
};
use sqlx::{PgPool, Row};
use std::{future::Future, pin::Pin, sync::Arc};
use time::{Date, Duration, OffsetDateTime, macros::format_description};
#[derive(Debug)]
pub struct Unavailable;
pub type PrivacyFuture<'a> = Pin<Box<dyn Future<Output = Result<bool, Unavailable>> + Send + 'a>>;
/// Resolve stable identity and current monotonic privacy floors before granting
/// public deaths and historical killer labels. Missing evidence must deny.
pub trait Privacy: Send + Sync {
    /// Prove that current privacy dependencies are available, even for empty lists.
    fn ready(&self) -> PrivacyFuture<'_> {
        Box::pin(async { Err(Unavailable) })
    }
    fn allows_deaths<'a>(&'a self, subject: &'a str, epoch: &'a str) -> PrivacyFuture<'a>;
    /// Current visibility of a player killer, by its internal CharacterId. A
    /// denied or unproven killer loses its whole object, never the page.
    fn allows_killer<'a>(&'a self, _character_id: &'a str, _epoch: &'a str) -> PrivacyFuture<'a> {
        Box::pin(async { Ok(false) })
    }
}
/// Retained killer as stored: typed since revision 4, or a revision 3 name-only
/// label, which carries no identity or current floor and is never shown.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum StoredKiller {
    Typed(Killer),
    NameOnly(String),
}
#[derive(serde::Deserialize)]
struct StoredDeath {
    death_occurrence_id: String,
    occurred_at: String,
    level: String,
    pvp: bool,
    killers: Vec<StoredKiller>,
}
#[derive(Debug)]
pub struct FailClosed;
impl Privacy for FailClosed {
    fn allows_deaths<'a>(&'a self, _: &'a str, _: &'a str) -> PrivacyFuture<'a> {
        Box::pin(async { Err(Unavailable) })
    }
}
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub enabled: bool,
    pub source_authority: String,
}
#[derive(Clone)]
struct StateData {
    activation_qualified: bool,
    db: PgPool,
    fences: PgPool,
    privacy: Arc<dyn Privacy>,
    config: Config,
}
pub fn router(db: PgPool, privacy: Arc<dyn Privacy>, config: Config) -> Router {
    router_with_qualification(db, privacy, config, true)
}
pub(crate) fn router_with_qualification(
    db: PgPool,
    privacy: Arc<dyn Privacy>,
    config: Config,
    activation_qualified: bool,
) -> Router {
    Router::new()
        .route("/deaths", get(world))
        .route("/pl/deaths", get(world))
        .route("/en/deaths", get(world))
        .route("/characters/{name}/deaths", get(character))
        .route("/pl/characters/{name}/deaths", get(character))
        .route("/en/characters/{name}/deaths", get(character))
        .with_state(StateData {
            activation_qualified,
            // Fence transactions have separate bounded capacity. Privacy adapters
            // can use every ordinary pool connection without deadlocking readers.
            fences: sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .min_connections(0)
                .acquire_timeout(std::time::Duration::from_secs(2))
                .connect_lazy_with(db.connect_options().as_ref().clone()),
            db,
            privacy,
            config,
        })
        .layer(axum::middleware::from_fn(policy))
}
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Query {
    world: Option<String>,
    start: Option<String>,
    end: Option<String>,
}
impl Query {
    fn window(&self, today: Date) -> Result<Option<(i64, i64)>, ()> {
        match (&self.start, &self.end) {
            (None, None) => Ok(None),
            (Some(start), Some(end)) if start.is_empty() && end.is_empty() => Ok(None),
            (Some(start), Some(end)) => {
                let format = format_description!("[year]-[month]-[day]");
                let (start, end) = (
                    Date::parse(start, format).map_err(|_| ())?,
                    Date::parse(end, format).map_err(|_| ())?,
                );
                if start > end || end > today || start < today - Duration::days(30) {
                    return Err(());
                }
                let end = end.next_day().ok_or(())?;
                Ok(Some((
                    start.midnight().assume_utc().unix_timestamp(),
                    end.midnight().assume_utc().unix_timestamp(),
                )))
            }
            _ => Err(()),
        }
    }
}
struct Entry {
    name: String,
    world: String,
    occurred: String,
    level: String,
    killers: String,
    pvp: bool,
    href: String,
    id: String,
    timestamp: u64,
}
#[derive(Template)]
#[template(path = "deaths/index.html", config = "src/deaths/askama.toml")]
struct Page {
    lang: &'static str,
    labels: Vec<String>,
    unavailable: bool,
    invalid_filter: bool,
    entries: Vec<Entry>,
    filter: String,
    character: String,
    start: String,
    end: String,
    first_date: String,
    today: String,
    world_stats_enabled: bool,
}
fn labels(en: bool) -> Vec<String> {
    let mut bundle = fluent_bundle::FluentBundle::new(vec![if en {
        unic_langid::langid!("en")
    } else {
        unic_langid::langid!("pl")
    }]);
    let source = if en {
        include_str!("en.ftl")
    } else {
        include_str!("pl.ftl")
    };
    if let Ok(resource) = fluent_bundle::FluentResource::try_new(source.to_owned()) {
        let _ = bundle.add_resource(resource);
    }
    [
        "title",
        "unavailable",
        "window",
        "empty",
        "world",
        "apply",
        "level",
        "killers",
        "unrecorded",
        "pvp",
        "start",
        "end",
        "all-deaths",
        "world-stats",
        "invalid-filter",
    ]
    .iter()
    .map(|key| {
        bundle
            .get_message(key)
            .and_then(|m| m.value())
            .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
            .unwrap_or_default()
    })
    .collect()
}
async fn world(
    State(s): State<StateData>,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw): RawQuery,
    headers: axum::http::HeaderMap,
) -> Response {
    page(
        s,
        oteryn_ui::browser_language(uri.path(), &headers),
        raw,
        None,
    )
    .await
}
async fn character(
    State(s): State<StateData>,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw): RawQuery,
    Path(name): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !wire::name(&name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    page(
        s,
        oteryn_ui::browser_language(uri.path(), &headers),
        raw,
        Some(name),
    )
    .await
}
fn fresh(through: i64, now: u64) -> bool {
    u64::try_from(through)
        .is_ok_and(|t| t <= now.saturating_add(1) && now.saturating_sub(t).saturating_add(1) <= 30)
}
async fn evidence(s: &StateData) -> Result<String, Unavailable> {
    let row = sqlx::query("SELECT d.epoch::text, d.complete_through, p.watermark AS profile_through FROM public_deaths_v2_watermark d JOIN public_projection_state f ON f.id=1 AND f.highest_epoch=d.epoch JOIN public_snapshots p ON p.family='character_profile' AND p.is_watermark AND p.epoch=d.epoch WHERE d.id=1 AND NOT public_projection_conflicted('character_deaths') AND NOT public_projection_conflicted('character_profile') AND d.authority=$1").bind(&s.config.source_authority).fetch_optional(&s.db).await.map_err(|_| Unavailable)?.ok_or(Unavailable)?;
    let through: i64 = row.try_get("complete_through").map_err(|_| Unavailable)?;
    let profile: i64 = row.try_get("profile_through").map_err(|_| Unavailable)?;
    if !fresh(through, now()) || !fresh(profile, now()) {
        return Err(Unavailable);
    }
    row.try_get("epoch").map_err(|_| Unavailable)
}
async fn load_inner(
    s: &StateData,
    filter: &Filter,
    name: Option<&str>,
    en: bool,
) -> Result<Option<Vec<Entry>>, Unavailable> {
    if !s.activation_qualified {
        return Err(Unavailable);
    }
    if !wire::authority(&s.config.source_authority) {
        return Err(Unavailable);
    }
    let privacy_cut = crate::privacy::Cut::read(&s.db)
        .await
        .map_err(|_| Unavailable)?;
    // Fence capacity is separate from the pool used by privacy and projection reads.
    let mut fence = s.fences.begin().await.map_err(|_| Unavailable)?;
    sqlx::query("SELECT set_config('statement_timeout','2500ms',true),set_config('idle_in_transaction_session_timeout','3s',true)")
        .execute(&mut *fence).await.map_err(|_| Unavailable)?;
    let locked_epoch: Option<String> = sqlx::query_scalar(
        "SELECT highest_epoch::text FROM public_projection_state WHERE id=1 FOR SHARE",
    )
    .fetch_one(&mut *fence)
    .await
    .map_err(|_| Unavailable)?;
    if locked_epoch.is_none() {
        return Err(Unavailable);
    }

    let epoch = evidence(s).await?;
    if locked_epoch.as_deref() != Some(epoch.as_str()) {
        return Err(Unavailable);
    }
    if !s.privacy.ready().await? {
        return Err(Unavailable);
    }
    let subjects: Vec<String> = sqlx::query_scalar("SELECT subject FROM public_snapshots WHERE family='character_profile' AND NOT public_projection_conflicted('character_profile') AND NOT is_watermark AND epoch=$1::numeric AND ($2::text IS NULL OR payload->'profile'->0->>'name'=$2) ORDER BY subject LIMIT $3").bind(&epoch).bind(name).bind(if name.is_some() { 2_i64 } else { 10001_i64 }).fetch_all(&s.db).await.map_err(|_| Unavailable)?;
    if subjects.len() > 10000 {
        return Err(Unavailable);
    }
    let mut entries = vec![];
    let mut matched = 0;
    let mut names = std::collections::HashSet::new();
    let mut visible = false;
    // One current decision per killer per request, inside the privacy cut.
    let mut killers = std::collections::HashMap::<String, bool>::new();
    for subject in subjects {
        let profile = crate::ingest::latest(&s.db, "character_profile", &subject)
            .await
            .map_err(|_| Unavailable)?
            .ok_or(Unavailable)?;
        if profile["character_id"].as_str() != Some(subject.as_str()) {
            return Err(Unavailable);
        }
        let profiles = profile["profile"].as_array().ok_or(Unavailable)?;
        let Some(p) = profiles.first() else {
            continue;
        };
        let display = p["name"].as_str().ok_or(Unavailable)?;
        if name.is_none() && !names.insert(display.to_owned()) {
            return Err(Unavailable);
        }
        if name.is_some_and(|n| n != display) {
            continue;
        }
        if name.is_some() {
            matched += 1;
            if matched > 1 {
                return Ok(None);
            }
        }
        let world_id = p["world_id"].as_str().ok_or(Unavailable)?;
        if filter
            .world_id
            .as_deref()
            .is_some_and(|selected| selected != world_id)
        {
            continue;
        }
        let world: Option<String> =
            sqlx::query_scalar("SELECT name FROM world_status WHERE id::text=$1")
                .bind(world_id)
                .fetch_optional(&s.db)
                .await
                .map_err(|_| Unavailable)?;
        let world = world.ok_or(Unavailable)?;
        if !s.privacy.allows_deaths(&subject, &epoch).await? {
            continue;
        }
        visible = true;
        let payload: serde_json::Value = sqlx::query_scalar("SELECT deaths FROM public_deaths_v2 WHERE subject=$1 AND epoch=$2::numeric AND authority=$3").bind(&subject).bind(&epoch).bind(&s.config.source_authority).fetch_optional(&s.db).await.map_err(|_| Unavailable)?.ok_or(Unavailable)?;
        let deaths: Vec<StoredDeath> = serde_json::from_value(payload).map_err(|_| Unavailable)?;
        for d in deaths {
            let timestamp = wire::time(&d.occurred_at, 1, now()).map_err(|_| Unavailable)?;
            if timestamp < now().saturating_sub(30 * 86400)
                || filter.window.is_some_and(|(start, end)| {
                    i64::try_from(timestamp).map_or(true, |at| !(start..end).contains(&at))
                })
            {
                continue;
            }
            let occurred = time::OffsetDateTime::from_unix_timestamp(
                i64::try_from(timestamp).map_err(|_| Unavailable)?,
            )
            .map_err(|_| Unavailable)?
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|_| Unavailable)?;
            let mut labels = vec![];
            for k in &d.killers {
                match k {
                    StoredKiller::Typed(Killer::Creature { name, .. }) => {
                        labels.push(name.as_str())
                    }
                    StoredKiller::Typed(Killer::Player { character_id, name }) => {
                        let allowed = match killers.get(character_id) {
                            Some(allowed) => *allowed,
                            None => {
                                let allowed = s.privacy.allows_killer(character_id, &epoch).await?;
                                killers.insert(character_id.clone(), allowed);
                                allowed
                            }
                        };
                        if allowed {
                            labels.push(name.as_str());
                        }
                    }
                    // A revision 3 label has no identity; never map it to a holder.
                    StoredKiller::NameOnly(_label) => continue,
                }
            }
            entries.push(Entry {
                name: display.into(),
                world: world.clone(),
                occurred,
                level: d.level,
                // Historical names of currently visible killers only; the
                // CharacterId and creature key stay internal.
                killers: labels.join(", "),
                pvp: d.pvp,
                href: super::web_link(en, display),
                id: d.death_occurrence_id,
                timestamp,
            });
        }
    }
    if !privacy_cut
        .validate(&mut fence)
        .await
        .map_err(|_| Unavailable)?
    {
        return Err(Unavailable);
    }
    if evidence(s).await? != epoch {
        return Err(Unavailable);
    }
    if name.is_some() && (matched != 1 || !visible) {
        return Ok(None);
    }
    entries.sort_by(|a, b| {
        b.timestamp
            .cmp(&a.timestamp)
            .then_with(|| b.id.cmp(&a.id))
            .then_with(|| a.name.cmp(&b.name))
    });
    entries.truncate(if name.is_some() { 20 } else { 50 });
    Ok(Some(entries))
}
struct Filter {
    world_id: Option<String>,
    window: Option<(i64, i64)>,
}

async fn registered_world(db: &PgPool, name: &str) -> Result<Option<String>, Unavailable> {
    let rows: Vec<String> = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        sqlx::query_scalar("SELECT id::text FROM world_status WHERE name=$1 LIMIT 2")
            .bind(name)
            .fetch_all(db),
    )
    .await
    .map_err(|_| Unavailable)?
    .map_err(|_| Unavailable)?;
    Ok(if rows.len() == 1 {
        rows.into_iter().next()
    } else {
        None
    })
}
async fn page(
    s: StateData,
    lang: &str,
    raw: Option<String>,
    character: Option<String>,
) -> Response {
    if !s.config.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let today = OffsetDateTime::now_utc().date();
    let en = path.starts_with("/en/");
    let query = serde_urlencoded::from_str::<Query>(raw.as_deref().unwrap_or_default());
    let mut page = Page {
        lang: if en { "en" } else { "pl" },
        labels: labels(en),
        unavailable: false,
        invalid_filter: false,
        entries: Vec::new(),
        filter: String::new(),
        character: character.clone().unwrap_or_default(),
        start: String::new(),
        end: String::new(),
        first_date: (today - Duration::days(30)).to_string(),
        today: today.to_string(),
        world_stats_enabled: std::env::var("PORTAL_WORLD_STATS_ENABLED").as_deref() == Ok("true"),
    };
    let Ok(query) = query else {
        return page.respond(StatusCode::BAD_REQUEST);
    };
    let window = query.window(today);
    let world = query.world.unwrap_or_default();
    page.start = query
        .start
        .filter(|date| date.len() <= 10)
        .unwrap_or_default();
    page.end = query
        .end
        .filter(|date| date.len() <= 10)
        .unwrap_or_default();
    if world.chars().count() > 96 || world.chars().any(char::is_control) {
        return page.respond(StatusCode::BAD_REQUEST);
    }
    page.filter = world;
    let Ok(window) = window else {
        return page.respond(StatusCode::BAD_REQUEST);
    };
    let world_id = if page.filter.is_empty() {
        None
    } else {
        match registered_world(&s.db, &page.filter).await {
            Ok(Some(id)) => Some(id),
            Ok(None) => return page.respond(StatusCode::BAD_REQUEST),
            Err(_) => return page.respond(StatusCode::SERVICE_UNAVAILABLE),
        }
    };
    match load(&s, &Filter { world_id, window }, character.as_deref(), en).await {
        Ok(Some(entries)) => {
            page.entries = entries;
            page.respond(StatusCode::OK)
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => page.respond(StatusCode::SERVICE_UNAVAILABLE),
    }
}

impl Page {
    fn respond(mut self, status: StatusCode) -> Response {
        self.invalid_filter = status == StatusCode::BAD_REQUEST;
        self.unavailable = status == StatusCode::SERVICE_UNAVAILABLE;
        match self.render() {
            Ok(body) => (status, Html(body)).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}
async fn policy(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut response = next.run(request).await;
    for (name, value) in [
        ("cache-control", "private, no-store"),
        (
            "content-security-policy",
            "default-src 'none'; style-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "strict-origin-when-cross-origin"),
        (
            "strict-transport-security",
            "max-age=63072000; includeSubDomains",
        ),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
    ] {
        response.headers_mut().insert(
            axum::http::HeaderName::from_static(name),
            axum::http::HeaderValue::from_static(value),
        );
    }
    response
}

async fn load(
    s: &StateData,
    filter: &Filter,
    name: Option<&str>,
    en: bool,
) -> Result<Option<Vec<Entry>>, Unavailable> {
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        load_inner(s, filter, name, en),
    )
    .await
    .map_err(|_| Unavailable)?
}
