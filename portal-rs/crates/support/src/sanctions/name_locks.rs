//! `POST /internal/v1/support/character-name-locks/stream/read`: the Platform's name
//! lock decisions in publication order, for the game to pull. The contract is the
//! game's `OTERYN_GAME_NAME_LOCK_STREAM_V1`; its fixtures are in
//! `docs/contracts/fixtures/character-name-lock-stream-v1/`.
//!
//! The whole journal is served, so a read from the beginning returns every revision,
//! including the latest of every stream. Mount only behind the verified TLS 1.3 /
//! HTTP/1.1 internal listener.
use super::enforcement::{
    self, Budget, Error, TIMEOUT, admitted, answer, exact, integer, object, policy, probe, string,
    text,
};
use axum::{
    Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
    routing::post,
};
use oteryn_admin::name_locks::FLAG;
pub use oteryn_admin::name_locks::IDENTITY;
use oteryn_internal_api::{
    canonical::{self, Value},
    guard::{self, IdentityMap, JsonRule},
};
use sqlx::{FromRow, PgPool};
use std::sync::Arc;
use uuid::Uuid;

pub const PATH: &str = "/internal/v1/support/character-name-locks/stream/read";
pub const GROUP: &str = "support-name-lock-stream";
const REQUESTS_PER_MINUTE: u32 = 1200;
const MAX_PAGE: usize = 262_144;

/// Whether the route answers. The caller also requires valid internal identities.
pub fn enabled(lookup: impl Fn(&str) -> Option<String>) -> bool {
    lookup(FLAG).as_deref() == Some("true")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Page {
    /// Any cursor the contract allows; one this journal did not give is unknown.
    after: Option<String>,
    limit: i64,
}
impl Page {
    fn decode(value: &Value) -> Result<Self, Error> {
        exact(value, &["schema", "after", "limit"])?;
        if string(value.get("schema"))? != "oteryn.character_name_lock_stream_request.v1" {
            return Err(Error::Invalid);
        }
        let after = match value.get("after") {
            Some(Value::Null) => None,
            after => {
                let cursor = string(after)?;
                if !(1..=256).contains(&cursor.len())
                    || !cursor.bytes().all(|byte| byte.is_ascii_graphic())
                {
                    return Err(Error::Invalid);
                }
                Some(cursor.to_owned())
            }
        };
        Ok(Self {
            after,
            limit: integer(value.get("limit"), 1, 500)?,
        })
    }
}

fn cursor(publication: Uuid) -> String {
    format!("n:{publication}")
}

#[derive(FromRow)]
struct Revision {
    publication_id: Uuid,
    character_id: Uuid,
    stream_id: Uuid,
    decision_revision: i64,
    state: String,
    reason_code: i32,
    expires_at_ms: Option<i64>,
}

fn encode_page(rows: &[Revision]) -> Result<Vec<u8>, Error> {
    let items = rows
        .iter()
        .map(|row| {
            object(vec![
                ("character_id", text(row.character_id)),
                ("sanction_stream_id", text(row.stream_id)),
                ("decision_revision", Value::Signed(row.decision_revision)),
                ("state", text(&row.state)),
                ("reason_code", Value::Signed(i64::from(row.reason_code))),
                (
                    "expires_at_ms",
                    row.expires_at_ms.map_or(Value::Null, Value::Signed),
                ),
            ])
        })
        .collect();
    let bytes = canonical::encode(&object(vec![
        ("schema", text("oteryn.character_name_lock_stream_page.v1")),
        ("items", Value::Array(items)),
        (
            "next_cursor",
            rows.last()
                .map_or(Value::Null, |row| text(cursor(row.publication_id))),
        ),
    ]))
    .map_err(|_| Error::Encoding)?;
    // Every member has a fixed largest size, so 500 items stay far below this.
    if bytes.len() > MAX_PAGE {
        return Err(Error::Encoding);
    }
    Ok(bytes)
}

/// `None` when this journal never gave the cursor, for example because a restore of
/// the Platform lost it. The game then reads everything again.
async fn read_page(pool: &PgPool, page: Page) -> Result<Option<Vec<u8>>, Error> {
    let position = match page.after {
        None => 0,
        Some(after) => {
            let publication = after
                .strip_prefix("n:")
                .and_then(|raw| Uuid::parse_str(raw).ok())
                .filter(|id| cursor(*id) == after);
            let known: Option<i64> = sqlx::query_scalar(
                "SELECT position FROM character_name_lock_revisions WHERE publication_id=$1",
            )
            .bind(publication)
            .fetch_optional(pool)
            .await?;
            let Some(position) = known else {
                return Ok(None);
            };
            position
        }
    };
    let rows: Vec<Revision> = sqlx::query_as(
        "SELECT publication_id,character_id,stream_id,decision_revision,state,reason_code,
                expires_at_ms
           FROM character_name_lock_revisions WHERE position>$1 ORDER BY position LIMIT $2",
    )
    .bind(position)
    .bind(page.limit)
    .fetch_all(pool)
    .await?;
    encode_page(&rows).map(Some)
}

struct Shared {
    pool: PgPool,
    budget: Budget,
    probe: Router,
}

/// `identities` is the complete process map, so this peer is part of the one overlap
/// check with every other internal purpose.
pub fn router(pool: PgPool, enabled: bool, identities: Arc<IdentityMap>) -> Router {
    let shared = Arc::new(Shared {
        pool,
        budget: Budget::new(),
        probe: probe(&identities, enabled, GROUP),
    });
    guard::protect(
        Router::new().route(PATH, post(read)),
        identities,
        policy(enabled, GROUP, 512, JsonRule::Object),
    )
    .with_state(shared.clone())
    .route_layer(middleware::from_fn_with_state(shared, peer))
    .layer(middleware::from_fn(enforcement::response_headers))
}

async fn peer(State(shared): State<Arc<Shared>>, request: Request, next: Next) -> Response {
    admitted(
        &shared.probe,
        &shared.budget,
        REQUESTS_PER_MINUTE,
        request,
        next,
    )
    .await
}

async fn read(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let page = request
        .extensions()
        .get::<Value>()
        .ok_or(Error::Invalid)
        .and_then(Page::decode);
    let read = async { read_page(&shared.pool, page?).await };
    let outcome = match tokio::time::timeout(TIMEOUT, read).await {
        Ok(Ok(None)) => return guard::failure(StatusCode::GONE),
        Ok(Ok(Some(bytes))) => Ok(Ok(bytes)),
        Ok(Err(error)) => Ok(Err(error)),
        Err(elapsed) => Err(elapsed),
    };
    answer(outcome)
}

#[cfg(test)]
mod tests;
