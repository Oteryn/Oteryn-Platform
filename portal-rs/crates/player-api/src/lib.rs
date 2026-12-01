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
use oteryn_gameauth::tickets::{Error, OAuthAuthority, Principal, Settings, Tickets};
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
    router(api.clone()).merge(directory::router(api, pool))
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
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketRequest {
    protocol_version: u8,
}
async fn issue(State(api): State<Api>, headers: HeaderMap, body: Bytes) -> Response {
    let token = match bearer(&headers) {
        Ok(token) => token,
        Err(error) => return failure(error),
    };
    if !api.tickets.available() {
        return unauthorized("game_login_unavailable");
    }
    if let Err(error) = api.tickets.account(token).await {
        return failure(error);
    }
    if let Err(error) = api.tickets.budget(token, true).await {
        return failure(error);
    }
    let request = serde_json::from_slice::<TicketRequest>(&body);
    if !matches!(
        request,
        Ok(TicketRequest {
            protocol_version: 1
        })
    ) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(serde_json::json!({"error":"invalid_request"})),
        )
            .into_response();
    }
    match api.tickets.issue(token).await {
        Ok(issued) => axum::Json(issued).into_response(),
        Err(error) => failure(error),
    }
}
#[derive(Serialize)]
struct Character {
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
async fn characters(State(api): State<Api>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    if uri.query().is_some() || !body.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let token = match bearer(&headers) {
        Ok(token) => token,
        Err(error) => return failure(error),
    };
    let result = async {
        let principal = api.tickets.account(token).await?;
        api.tickets.budget(token, false).await?;
        let characters = projected_characters(&api, principal).await?;
        recheck_owner(&api, token, principal).await?;
        Ok(characters)
    }
    .await;
    let characters = match result {
        Ok(characters) => characters,
        Err(error) => return failure(error),
    };
    let payload = CharacterList {
        protocol_version: 2,
        characters: characters
            .into_iter()
            .map(|item| Character {
                character_id: item.character_id.to_string(),
                world_id: item.world_id.to_string(),
                name: item.name,
                availability: match item.availability {
                    Availability::Available => "AVAILABLE",
                    Availability::Unavailable => "UNAVAILABLE",
                },
            })
            .collect(),
    };
    match serde_json::to_vec(&payload) {
        Ok(body) if body.len() <= 16384 => {
            ([(header::CONTENT_TYPE, "application/json")], body).into_response()
        }
        _ => failure(Error::Unavailable),
    }
}

async fn projected_characters(
    api: &Api,
    principal: Principal,
) -> Result<Vec<CharacterSummary>, Error> {
    let projection = api.projection.as_ref().ok_or(Error::Unavailable)?;
    let account =
        AccountId::parse(&principal.account_id.to_string()).map_err(|_| Error::Unauthorized)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| i64::try_from(time.as_secs()).ok())
        .ok_or(Error::Unavailable)?;
    let view = projection
        .list_unique_characters(account, now)
        .await
        .map_err(|_| Error::Unavailable)?;
    if view.characters.len() > MAX_OWNER_CHARACTERS
        || !matches!(view.state, ReadState::Ready | ReadState::Missing)
    {
        return Err(Error::Unavailable);
    }
    Ok(view.characters)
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
mod tests;
