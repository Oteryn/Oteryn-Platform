use super::{Cohort, Error, Flags, PlacesStore, UnresolvedSource};
use crate::quota::Action;
use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, RawQuery, Request, State},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_ui::Chrome;
use oteryn_web::chrome::{AlternateUrl, PasskeySignInAvailable};
use oteryn_web::session::{BrowserSession, SessionLayer};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy)]
struct AtlasLink(bool);

pub fn configured_router(pool: sqlx::PgPool, atlas_viewer_mounted: bool) -> Router {
    router(PlacesStore::new(
        pool,
        Flags {
            aggregate: std::env::var("OTERYN_PLAYERDATA_PLACES_AGGREGATE").as_deref() == Ok("true"),
            ingest: false,
        },
        Arc::new(UnresolvedSource),
    ))
    .layer(Extension(AtlasLink(atlas_viewer_mounted)))
    .layer(Extension(oteryn_web::csrf::CsrfConfig {
        trusted_origins: std::env::var("OTERYN_PUBLIC_ORIGIN")
            .ok()
            .into_iter()
            .collect(),
        ..Default::default()
    }))
}
pub fn router(store: PlacesStore) -> Router {
    if store.enabled().is_err() {
        return Router::new()
            .route("/{lang}/atlas/places", get(disabled_page))
            .route(
                "/{lang}/atlas/places/participation",
                get(disabled_page).post(|| async { StatusCode::SERVICE_UNAVAILABLE }),
            )
            .layer(middleware::from_fn(private));
    }
    let session = middleware::from_fn_with_state(
        SessionLayer::new(store.pool().clone()),
        oteryn_web::session::middleware,
    );
    Router::new()
        .route(
            "/{lang}/atlas/places",
            get(page)
                .route_layer(session.clone())
                .route_layer(middleware::from_fn(redirect_guest)),
        )
        .route(
            "/{lang}/atlas/places/participation",
            get(preference).post(update).route_layer(session),
        )
        .layer(middleware::from_fn(private))
        .with_state(store)
}

// The disabled page has no translated counterpart, so the language switch
// goes through the generic language endpoint.
async fn disabled_page(chrome: Option<Extension<Chrome>>) -> Response {
    let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
    if let Some(Extension(chrome)) = chrome {
        response
            .extensions_mut()
            .insert(AlternateUrl(format!("/language/{}", chrome.alternate_lang)));
    }
    response
}

// Only the enabled browser page offers sign-in, through whichever sign-in is
// mounted. Session middleware still guards the handlers.
async fn redirect_guest(Path(lang): Path<String>, request: Request, next: Next) -> Response {
    if matches!(*request.method(), Method::GET | Method::HEAD)
        && matches!(lang.as_str(), "pl" | "en")
        && let Some(chrome) = request
            .extensions()
            .get::<Chrome>()
            .filter(|chrome| !chrome.signed_in())
    {
        if chrome.login_mounted {
            return Redirect::to(&format!("/{lang}/login")).into_response();
        }
        if request
            .extensions()
            .get::<PasskeySignInAvailable>()
            .is_some()
        {
            return Redirect::to(&format!("/{lang}/account/passkeys")).into_response();
        }
        return oteryn_ui::error_with_message(
            chrome,
            StatusCode::FORBIDDEN,
            &chrome.text("error-403-places-sign-in-unavailable"),
        );
    }
    next.run(request).await
}
async fn private(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response
}
impl From<Error> for StatusCode {
    fn from(value: Error) -> Self {
        match value {
            Error::Disabled | Error::Unavailable | Error::Database(_) => Self::SERVICE_UNAVAILABLE,
            Error::Denied => Self::FORBIDDEN,
            Error::Invalid => Self::BAD_REQUEST,
            Error::Conflict => Self::CONFLICT,
        }
    }
}
#[derive(Debug, Clone, Copy)]
struct Locale(&'static str);
impl Locale {
    fn parse(lang: &str) -> Result<Self, StatusCode> {
        match lang {
            "pl" => Ok(Self("pl")),
            "en" => Ok(Self("en")),
            _ => Err(StatusCode::NOT_FOUND),
        }
    }
    fn text(self, key: &str) -> String {
        let source = if self.0 == "pl" {
            include_str!("pl.ftl")
        } else {
            include_str!("en.ftl")
        };
        let Ok(resource) = FluentResource::try_new(source.to_owned()) else {
            return String::new();
        };
        let Ok(lang) = self.0.parse() else {
            return String::new();
        };
        let mut bundle = FluentBundle::new(vec![lang]);
        if bundle.add_resource(resource).is_err() {
            return String::new();
        }
        bundle
            .get_message(key)
            .and_then(|m| m.value())
            .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
            .unwrap_or_default()
    }
}
#[derive(Template)]
#[template(path = "playerdata/places.html", config = "src/hunts.askama.toml")]
struct Page {
    lang: &'static str,
    rows: Vec<Cohort>,
    available: bool,
    unavailable: String,
    participating: bool,
    can_participate: bool,
    revision: i64,
    csrf: String,
    title: String,
    help: String,
    privacy: String,
    enabled: String,
    excluded: String,
    save: String,
    level: String,
    vocation: String,
    day: String,
    experience: String,
    profit: String,
    count: String,
    empty: String,
    back: String,
    atlas_viewer_mounted: bool,
    participation: String,
    provenance: String,
    world: String,
}
fn no_filters(query: Option<String>) -> Result<(), StatusCode> {
    if query.is_some() {
        Err(StatusCode::BAD_REQUEST)
    } else {
        Ok(())
    }
}
async fn owner(session: &BrowserSession) -> Result<uuid::Uuid, StatusCode> {
    session.account_id().await.ok_or(StatusCode::FORBIDDEN)
}
#[derive(Serialize)]
struct Preference {
    participating: bool,
    revision: i64,
}
async fn preference(
    State(store): State<PlacesStore>,
    Path(lang): Path<String>,
    RawQuery(query): RawQuery,
    Extension(session): Extension<BrowserSession>,
) -> Result<Json<Preference>, StatusCode> {
    Locale::parse(&lang)?;
    no_filters(query)?;
    let account = owner(&session).await?;
    let (participating, revision) = store
        .preference_editor(account, account)
        .await?
        .unwrap_or_default();
    Ok(Json(Preference {
        participating,
        revision,
    }))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    _csrf: String,
    participating: String,
    revision: i64,
}
async fn update(
    State(store): State<PlacesStore>,
    Path(lang): Path<String>,
    RawQuery(query): RawQuery,
    Extension(session): Extension<BrowserSession>,
    Form(form): Form<Update>,
) -> Result<Redirect, StatusCode> {
    Locale::parse(&lang)?;
    no_filters(query)?;
    let account = owner(&session).await?;
    let participating = match form.participating.as_str() {
        "true" => true,
        "false" => false,
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    Action::PlacesParticipation
        .charge(store.pool(), account, &session)
        .await?;
    store
        .set_preference_with_session(
            account,
            account,
            form.revision,
            participating,
            Some(&session),
        )
        .await?;
    Ok(Redirect::to(&format!("/{lang}/atlas/places")))
}
async fn page(
    State(store): State<PlacesStore>,
    Path(lang): Path<String>,
    RawQuery(query): RawQuery,
    Extension(session): Extension<BrowserSession>,
    atlas_link: Option<Extension<AtlasLink>>,
) -> Result<(StatusCode, Html<String>), StatusCode> {
    let locale = Locale::parse(&lang)?;
    no_filters(query)?;
    let account = owner(&session).await?;
    let preference = store.preference_editor(account, account).await?;
    let (participating, revision) = preference.unwrap_or_default();
    Action::PlacesRead
        .charge(store.pool(), account, &session)
        .await?;
    let (status, available, rows) = match store.daily(account).await {
        Ok(rows) => (StatusCode::OK, true, rows),
        // An unresolved contribution source must still leave privacy controls usable.
        Err(Error::Disabled) => (StatusCode::OK, false, Vec::new()),
        Err(Error::Unavailable | Error::Database(_)) => {
            (StatusCode::SERVICE_UNAVAILABLE, false, Vec::new())
        }
        Err(error) => return Err(error.into()),
    };
    let view = Page {
        lang: locale.0,
        rows,
        available,
        unavailable: locale.text("unavailable"),
        participating,
        can_participate: preference.is_some(),
        revision,
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        title: locale.text("title"),
        help: locale.text("help"),
        privacy: locale.text("privacy"),
        enabled: locale.text("enabled"),
        excluded: locale.text("excluded"),
        save: locale.text("save"),
        level: locale.text("level"),
        vocation: locale.text("vocation"),
        day: locale.text("day"),
        experience: locale.text("experience"),
        profit: locale.text("profit"),
        count: locale.text("count"),
        empty: locale.text("empty"),
        back: locale.text("back"),
        atlas_viewer_mounted: atlas_link.is_some_and(|Extension(link)| link.0),
        participation: locale.text("participation"),
        provenance: locale.text("provenance"),
        world: locale.text("world"),
    };
    Ok((
        status,
        Html(
            view.render()
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        ),
    ))
}
