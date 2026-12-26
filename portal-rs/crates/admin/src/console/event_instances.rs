//! Staff view of the active event instances Game reports for each Channel.
use super::*;
use oteryn_gameauth::event_instances::{self as observations, ChannelView, View};
use time::OffsetDateTime;

pub(super) const PATH: &str = "/console/worlds/events";
const TITLE: &str = "gpo11-title";

pub(super) async fn with_link(
    mut links: Vec<panels::Link>,
    permissions: &impl Permissions,
    context: CheckContext,
    lang: &str,
) -> Vec<panels::Link> {
    if permissions.check(context, Operation::Worlds).await.is_ok() {
        links.push(panels::Link {
            url: format!("{PATH}?lang={lang}"),
            label: text(lang, TITLE),
        });
    }
    links
}

struct Events<P> {
    pool: PgPool,
    permissions: P,
    settings: oteryn_gameauth::runtime::Settings,
}

pub(super) fn routes(pool: PgPool, enabled: bool) -> Router {
    router(
        enabled,
        Events {
            permissions: PgPermissions {
                accounts: web::PortalIdentity::configured(pool.clone()),
                pool: pool.clone(),
            },
            pool,
            settings: observations::configured_settings(|key| std::env::var(key).ok()),
        },
    )
}

fn router<P: Permissions>(enabled: bool, state: Events<P>) -> Router {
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
}

async fn page<P: Permissions>(
    State(state): State<Arc<Events<P>>>,
    Extension(context): Extension<CheckContext>,
    headers: HeaderMap,
    Query(selection): Query<Selection>,
) -> Result<Response, Error> {
    state.permissions.check(context, Operation::Worlds).await?;
    let lang = locale::select(selection.lang.as_deref(), &headers).ok_or(Error::Invalid)?;
    let content = if state.settings.enabled {
        match observations::read(&state.pool, &state.settings).await {
            Ok(channels) => Content::Channels(channels),
            Err(_) => Content::Unavailable,
        }
    } else {
        Content::Off
    };
    let nav = navigation(&state.permissions, context, lang).await;
    render(lang, content, nav)
}

enum Content {
    Channels(Vec<ChannelView>),
    /// The ingress flag is off, so no observation can arrive.
    Off,
    Unavailable,
}

#[derive(Template)]
#[template(
    path = "admin/event_instances.html",
    config = "src/console/templates/askama.toml"
)]
struct Page {
    lang: &'static str,
    nav: Vec<panels::Link>,
    content: Content,
}

impl Page {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn time(&self, milliseconds: &i64) -> String {
        OffsetDateTime::from_unix_timestamp(milliseconds.div_euclid(1000)).map_or_else(
            |_| self.t("gpo11-unavailable"),
            |time| locale::date(self.lang, time),
        )
    }
}

fn render(lang: &'static str, content: Content, nav: Vec<panels::Link>) -> Result<Response, Error> {
    let status = if matches!(content, Content::Unavailable) {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    let html = Page { lang, nav, content }
        .render()
        .map_err(|_| Error::Unavailable)?;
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
#[path = "event_instances_tests.rs"]
mod tests;
