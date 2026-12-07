//! Staff view of the local G-12 projection.
use super::*;
use std::collections::BTreeSet;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

// Community depends on admin for its operator routes. Compile the same reader
// and wire validator here so the staff panel shares their qualification rules.
#[allow(dead_code)]
#[path = "../../../community/src/today/schema.rs"]
mod schema;
#[allow(dead_code)]
#[path = "../../../community/src/today/view.rs"]
mod view;

use view::{Availability, DailyView};

pub(super) const PATH: &str = "/console/worlds/daily";
const TITLE: &str = "adm3-f-title";

pub(super) fn link(lang: &str) -> panels::Link {
    panels::Link {
        url: format!("{PATH}?lang={lang}"),
        label: text(lang, TITLE),
    }
}

pub(super) async fn with_link(
    mut links: Vec<panels::Link>,
    permissions: &impl Permissions,
    context: CheckContext,
    lang: &str,
) -> Vec<panels::Link> {
    if permissions.check(context, Operation::Worlds).await.is_ok() {
        links.push(link(lang));
    }
    links
}

#[derive(Debug, Default)]
struct Config {
    public_enabled: bool,
    source_authority: String,
    worlds: BTreeSet<Uuid>,
}

impl Config {
    fn configured() -> Self {
        let get = |key: &str| std::env::var(key).ok();
        let worlds = get("PORTAL_WORLD_DAILY_WORLDS")
            .and_then(|raw| {
                let mut worlds = BTreeSet::new();
                for value in raw.split(',') {
                    if !worlds.insert(schema::world_id(value).ok()?) || worlds.len() > 256 {
                        return None;
                    }
                }
                Some(worlds)
            })
            .unwrap_or_default();
        Self {
            public_enabled: oteryn_core::restricted_environment(get)
                && get("PORTAL_PUBLIC_PROJECTIONS_ENABLED").as_deref() == Some("true")
                && get("PORTAL_WORLD_DAILY_PUBLIC_ENABLED").as_deref() == Some("true"),
            source_authority: get("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").unwrap_or_default(),
            worlds,
        }
    }

    fn valid(&self) -> bool {
        schema::authority(&self.source_authority)
            && !self.worlds.is_empty()
            && self.worlds.len() <= 256
            && self.worlds.iter().all(|id| id.get_version_num() == 7)
    }

    fn selection(&self, requested: Option<Uuid>) -> Option<Uuid> {
        let world = requested.or_else(|| self.worlds.first().copied())?;
        self.worlds.contains(&world).then_some(world)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Error {
    BadInput,
    Unavailable,
}

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}

struct Daily<P> {
    pool: PgPool,
    permissions: P,
    config: Config,
}

pub(super) fn routes(pool: PgPool, enabled: bool) -> Router {
    router(
        enabled,
        Daily {
            permissions: PgPermissions {
                accounts: web::PortalIdentity::configured(pool.clone()),
                pool: pool.clone(),
            },
            pool,
            config: Config::configured(),
        },
    )
}

fn router<P: Permissions>(enabled: bool, state: Daily<P>) -> Router {
    if !enabled {
        return Router::new();
    }
    Router::new()
        .route(PATH, get(page::<P>))
        .with_state(Arc::new(state))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    lang: Option<String>,
    world: Option<String>,
}

async fn page<P: Permissions>(
    State(state): State<Arc<Daily<P>>>,
    Extension(context): Extension<CheckContext>,
    headers: HeaderMap,
    Query(selection): Query<Selection>,
) -> Result<Response, super::Error> {
    state.permissions.check(context, Operation::Worlds).await?;
    let lang = locale::select(selection.lang.as_deref(), &headers).ok_or(super::Error::Invalid)?;
    let requested = selection
        .world
        .as_deref()
        .map(schema::world_id)
        .transpose()
        .map_err(|_| super::Error::Invalid)?;
    let world = state.config.selection(requested);
    let outcome = match world {
        Some(world) => view::read_availability(&state.pool, &state.config, world, lang).await,
        None => Err(Error::Unavailable),
    };
    let nav = navigation(&state.permissions, context, lang).await;
    render(lang, &state.config, world, outcome, nav)
}

#[derive(Template)]
#[template(
    path = "admin/world_daily.html",
    config = "src/console/templates/askama.toml"
)]
struct Page<'a> {
    lang: &'static str,
    nav: Vec<panels::Link>,
    worlds: &'a BTreeSet<Uuid>,
    world: Option<Uuid>,
    daily: Option<DailyView>,
    last_update: Option<String>,
}

impl Page<'_> {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn timestamp(&self, seconds: &i64) -> String {
        timestamp(*seconds).unwrap_or_else(|| self.t("adm3-f-unavailable"))
    }

    fn selected(&self, world: &Uuid) -> bool {
        self.world.as_ref() == Some(world)
    }

    fn raid_state(&self, state: &str) -> String {
        self.t(&format!("adm3-f-raid-{state}"))
    }
}

fn timestamp(seconds: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp(seconds)
        .ok()?
        .format(&Rfc3339)
        .ok()
}

fn render(
    lang: &'static str,
    config: &Config,
    world: Option<Uuid>,
    outcome: Result<Availability, Error>,
    nav: Vec<panels::Link>,
) -> Result<Response, super::Error> {
    let (status, daily, last_update) = match outcome {
        Ok(Availability::Current(view)) => (StatusCode::OK, Some(view), None),
        Ok(Availability::Unavailable { last_update }) => (
            StatusCode::SERVICE_UNAVAILABLE,
            None,
            last_update.and_then(timestamp),
        ),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, None, None),
    };
    let html = Page {
        lang,
        nav,
        worlds: &config.worlds,
        world,
        daily,
        last_update,
    }
    .render()
    .map_err(|_| super::Error::Unavailable)?;
    Ok((
        status,
        [
            (axum::http::header::CONTENT_LANGUAGE, lang),
            (axum::http::header::CACHE_CONTROL, "no-store"),
        ],
        axum::response::Html(html),
    )
        .into_response())
}

#[cfg(test)]
#[path = "world_daily_tests.rs"]
mod tests;
