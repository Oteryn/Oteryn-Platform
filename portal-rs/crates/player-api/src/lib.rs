//! Private native bootstrap routes for the game client.
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use oteryn_characters::lcfa::{
    AccountId, AccountStateLookup, Availability, CharacterSummary, Projection, ReadState,
};
use oteryn_gameauth::{
    refusal_log,
    tickets::{Error, OAuthAuthority, Principal, Settings, Tickets},
};
use serde::{Deserialize, Serialize};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

mod directory;
pub use directory::{MAX_PUBLIC_DIRECTORY_BYTES, public_directory_size};

pub const MAX_DIRECTORY_WORLDS: u16 = 256;
pub const MAX_DIRECTORY_CHANNELS: u16 = 128;
const MAX_OWNER_CHARACTERS: usize = 64;

#[derive(Debug, Clone)]
pub struct Api {
    pub tickets: Tickets,
    pub projection: Option<Projection>,
}
/// Production composition. `PORTAL_GAME_TICKETS_ENABLED=true` with `OTERYN_ENV`
/// `testing` or `preprod` enables the native bootstrap routes; otherwise they
/// deny. The caller supplies the OAuth authority (suspension-guarded in the
/// binary) and the LCFA account lookup; the projection keeps its own flags.
pub fn configured_router(
    pool: sqlx::PgPool,
    oauth: Arc<dyn OAuthAuthority>,
    accounts: Arc<dyn AccountStateLookup>,
) -> Router {
    let api = Api {
        tickets: Tickets::new(
            pool.clone(),
            Settings::configured(|key| std::env::var(key).ok()),
            oauth,
        ),
        projection: Some(Projection::new(
            pool.clone(),
            oteryn_characters::overview::configured_projection(),
            accounts,
        )),
    };
    let native = router(api.clone());
    let native = match oteryn_characters::overview::configured_profiles() {
        Some(authority) => native.layer(axum::Extension(ProfileAuthority(authority))),
        None => native,
    };
    native.merge(directory::router(api, pool))
}
pub fn router(api: Api) -> Router {
    Router::new()
        .route("/api/v1/game-auth/tickets", post(issue))
        .route("/api/v1/game-auth/native-characters", get(characters))
        .layer(DefaultBodyLimit::max(2048))
        .layer(axum::middleware::from_fn(no_store))
        .with_state(api)
}
async fn no_store(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store, private"),
    );
    response
        .headers_mut()
        .insert(header::PRAGMA, header::HeaderValue::from_static("no-cache"));
    response
}
fn bearer(headers: &HeaderMap) -> Result<&str, Error> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or(Error::Unauthorized)?;
    if values.next().is_some() {
        return Err(Error::Unauthorized);
    }
    let (scheme, token) = value.split_once(' ').ok_or(Error::Unauthorized)?;
    if !scheme.eq_ignore_ascii_case("bearer")
        || token.is_empty()
        || token.len() > 8192
        || !token.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(Error::Unauthorized);
    }
    Ok(token)
}
fn unauthorized(reason: &'static str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({"error": reason})),
    )
        .into_response()
}
fn failure(error: Error) -> Response {
    match error {
        Error::Unauthorized => unauthorized("unauthenticated"),
        Error::Unavailable => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        // The native picker and ticket wire fixtures pin this retry hint.
        Error::RateLimited => {
            (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "30")]).into_response()
        }
    }
}
fn error_reason(error: Error) -> &'static str {
    match error {
        Error::Unauthorized => "native_bearer_unauthenticated",
        Error::Unavailable => "native_auth_unavailable",
        Error::RateLimited => "native_rate_limited",
    }
}
/// Logs a bearer, account or budget refusal; the answer stays with the caller.
fn refused(surface: &'static str, error: Error) {
    refusal_log::warn(surface, error_reason(error), None);
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketRequest {
    protocol_version: u8,
}
async fn issue(State(api): State<Api>, headers: HeaderMap, body: Bytes) -> Response {
    let token = match bearer(&headers) {
        Ok(token) => token,
        Err(error) => {
            refused("ticket", error);
            return failure(error);
        }
    };
    if !api.tickets.available() {
        refusal_log::warn("ticket", "native_login_disabled", None);
        return unauthorized("game_login_unavailable");
    }
    if let Err(error) = api.tickets.account(token).await {
        refused("ticket", error);
        return failure(error);
    }
    if let Err(error) = api.tickets.budget(token, true).await {
        refused("ticket", error);
        return failure(error);
    }
    let request = serde_json::from_slice::<TicketRequest>(&body);
    if !matches!(
        request,
        Ok(TicketRequest {
            protocol_version: 1
        })
    ) {
        refusal_log::warn("ticket", "ticket_invalid_request", None);
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(serde_json::json!({"error":"invalid_request"})),
        )
            .into_response();
    }
    match api.tickets.issue(token).await {
        Ok(issued) => axum::Json(issued).into_response(),
        Err(error) => {
            refused("ticket", error);
            failure(error)
        }
    }
}
#[derive(Clone)]
struct ProfileAuthority(String);

#[derive(Serialize)]
struct Character {
    #[serde(skip_serializing_if = "Option::is_none")]
    level: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vocation: Option<&'static str>,
    character_id: String,
    world_id: String,
    name: String,
    availability: &'static str,
}
#[derive(Serialize)]
struct CharacterList {
    protocol_version: u8,
    characters: Vec<Character>,
}
async fn characters(
    State(api): State<Api>,
    authority: Option<axum::Extension<ProfileAuthority>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if uri.query().is_some() || !body.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let token = match bearer(&headers) {
        Ok(token) => token,
        Err(error) => {
            refused("characters", error);
            return failure(error);
        }
    };
    let log = |error: &Error| refused("characters", *error);
    let result = async {
        let principal = api.tickets.account(token).await.inspect_err(log)?;
        api.tickets.budget(token, false).await.inspect_err(log)?;
        let characters = projected_characters(&api, principal, "characters").await?;
        let details = match (
            headers.get("x-oteryn-roster"),
            authority,
            api.projection.as_ref(),
        ) {
            (Some(value), Some(axum::Extension(authority)), Some(projection))
                if value == "profile-v1" =>
            {
                let account = AccountId::parse(&principal.account_id.to_string())
                    .map_err(|_| Error::Unauthorized)?;
                projection
                    .roster_details(account, &characters, &authority.0)
                    .await
            }
            _ => Default::default(),
        };
        recheck_owner(&api, token, principal)
            .await
            .inspect_err(log)?;
        Ok((characters, details))
    }
    .await;
    let (characters, details) = match result {
        Ok(characters) => characters,
        Err(error) => return failure(error),
    };
    let payload = CharacterList {
        protocol_version: 2,
        characters: characters
            .into_iter()
            .map(|item| {
                let (level, vocation) =
                    details.get(&item.character_id).copied().unwrap_or_default();
                Character {
                    level,
                    vocation,
                    character_id: item.character_id.to_string(),
                    world_id: item.world_id.to_string(),
                    name: item.name,
                    availability: match item.availability {
                        Availability::Available => "AVAILABLE",
                        Availability::Unavailable => "UNAVAILABLE",
                    },
                }
            })
            .collect(),
    };
    match serde_json::to_vec(&payload) {
        Ok(body) if body.len() <= 16384 => {
            ([(header::CONTENT_TYPE, "application/json")], body).into_response()
        }
        _ => {
            refusal_log::warn("characters", "roster_response_rejected", None);
            failure(Error::Unavailable)
        }
    }
}

async fn projected_characters(
    api: &Api,
    principal: Principal,
    surface: &'static str,
) -> Result<Vec<CharacterSummary>, Error> {
    let log = |reason| refusal_log::warn(surface, reason, None);
    let projection = api
        .projection
        .as_ref()
        .ok_or(Error::Unavailable)
        .inspect_err(|_| log("roster_projection_unconfigured"))?;
    let account = AccountId::parse(&principal.account_id.to_string())
        .map_err(|_| Error::Unauthorized)
        .inspect_err(|_| log("roster_account_invalid"))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| i64::try_from(time.as_secs()).ok())
        .ok_or(Error::Unavailable)
        .inspect_err(|_| log("roster_read_failed"))?;
    let view = projection
        .list_unique_characters(account, now)
        .await
        .map_err(|_| Error::Unavailable)
        .inspect_err(|_| log("roster_read_failed"))?;
    if view.characters.len() > MAX_OWNER_CHARACTERS
        || !matches!(view.state, ReadState::Ready | ReadState::Missing)
    {
        let age = view
            .verified_through_utc
            .as_deref()
            .and_then(|watermark| age_seconds(watermark, now));
        refusal_log::warn(surface, roster_reason(view.state), age);
        return Err(Error::Unavailable);
    }
    Ok(view.characters)
}

/// The log code of a refused roster. A readable state is refused only for size.
fn roster_reason(state: ReadState) -> &'static str {
    match state {
        ReadState::Ready | ReadState::Missing => "roster_oversize",
        ReadState::Invalid => "roster_invalid",
        ReadState::Stale => "roster_stale",
        ReadState::Unavailable => "roster_unavailable",
        ReadState::Denied => "roster_denied",
    }
}

/// Seconds from the projection's `YYYY-MM-DD HH:MM:SS UTC` watermark to `now`.
fn age_seconds(watermark: &str, now: i64) -> Option<i64> {
    let (date, time) = watermark.strip_suffix(" UTC")?.split_once(' ')?;
    let fields = |text: &str, separator| -> Option<[i64; 3]> {
        let mut parts = text.split(separator).map(|part| part.parse::<i64>().ok());
        let found = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(found)
    };
    let [year, month, day] = fields(date, '-')?;
    let [hour, minute, second] = fields(time, ':')?;
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..61).contains(&second)
    {
        return None;
    }
    // Days since 1970-01-01, counting years from March so the leap day is last.
    let year = if month <= 2 { year - 1 } else { year };
    let of_era = year % 400;
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = year / 400 * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    Some(now.saturating_sub(days * 86_400 + hour * 3_600 + minute * 60 + second))
}

async fn recheck_owner(api: &Api, token: &str, principal: Principal) -> Result<(), Error> {
    // Recheck authorization after waiting on projection locks; reads never consume access.
    if api.tickets.account(token).await? != principal {
        return Err(Error::Unauthorized);
    }
    Ok(())
}

pub mod account_feed;
#[cfg(test)]
mod client_fixtures_tests;
#[cfg(test)]
mod refusal_tests;
#[cfg(test)]
mod tests;
