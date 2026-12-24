//! Client directory v1. Only explicit public labels and the current owner's roster reach the wire.
use super::{
    Api, MAX_DIRECTORY_CHANNELS, MAX_DIRECTORY_WORLDS, MAX_OWNER_CHARACTERS, bearer, failure,
    no_store, projected_characters, recheck_owner, refused,
};
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use oteryn_gameauth::{
    refusal_log,
    tickets::{Error, Principal},
};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, types::Json};

const MAX_BODY: usize = 1_048_576;
const MAX_CHARACTER_NAME: usize = 96;
const MAX_UUID_LEN: usize = 36;
// Quotes and backslashes can occupy two bytes each. Include one separator per
// character, which also bounds a roster split across several worlds.
const MAX_OWNER_BYTES: usize = MAX_OWNER_CHARACTERS
    * (br#"{"id":"","name":""}"#.len() + MAX_UUID_LEN + 2 * MAX_CHARACTER_NAME + 1);
pub const MAX_PUBLIC_DIRECTORY_BYTES: usize = MAX_BODY - MAX_OWNER_BYTES;

#[derive(Clone)]
struct Directory {
    api: Api,
    pool: PgPool,
}

enum DirectoryError {
    ReadUnavailable,
    Other(Error),
}

impl From<Error> for DirectoryError {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

#[derive(Serialize)]
struct Snapshot {
    epoch: u64,
    worlds: Vec<World>,
}
#[derive(Serialize)]
struct World {
    id: String,
    name: String,
    channels: Vec<Channel>,
    characters: Vec<Character>,
}
#[derive(Deserialize, Serialize)]
struct Channel {
    id: String,
    name: String,
    pvp_type: String,
    region: String,
}
#[derive(Serialize)]
struct Character {
    id: String,
    name: String,
}

pub(super) fn router(api: Api, pool: PgPool) -> Router {
    Router::new()
        .route("/v1/client/directory", get(get_directory))
        .layer(DefaultBodyLimit::max(2048))
        .layer(axum::middleware::from_fn(private_headers))
        .with_state(Directory { api, pool })
}

async fn private_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut response = no_store(request, next).await;
    response.headers_mut().append(
        header::VARY,
        header::HeaderValue::from_static("Authorization"),
    );
    response
}

async fn get_directory(
    State(directory): State<Directory>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !directory.api.tickets.available() {
        refusal_log::warn("directory", "native_login_disabled", None);
        return StatusCode::NOT_FOUND.into_response();
    }
    if uri.query().is_some() || !body.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match directory.response(&headers).await {
        Ok(body) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(DirectoryError::ReadUnavailable) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::RETRY_AFTER, "60"),
            ],
            r#"{"error":"directory_unavailable","retryable":true}"#,
        )
            .into_response(),
        Err(DirectoryError::Other(Error::RateLimited)) => {
            (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")]).into_response()
        }
        Err(DirectoryError::Other(error)) => failure(error),
    }
}

impl Directory {
    async fn response(&self, headers: &HeaderMap) -> Result<Vec<u8>, DirectoryError> {
        let log = |error: &Error| refused("directory", *error);
        let unreadable = || refusal_log::warn("directory", "directory_read_unavailable", None);
        let rejected = || refusal_log::warn("directory", "directory_snapshot_rejected", None);
        let owner = if headers.contains_key(header::AUTHORIZATION) {
            let token = bearer(headers).inspect_err(log)?;
            let principal = self.api.tickets.account(token).await.inspect_err(log)?;
            self.api
                .tickets
                .directory_budget(token)
                .await
                .inspect_err(log)?;
            Some((token, principal))
        } else {
            None
        };
        let principal = owner.map(|(_, principal)| principal);
        let (public_revision, owner_revision, roster_size, mut worlds) = self
            .read_public(principal)
            .await
            .inspect_err(|_| unreadable())
            .map_err(|_| DirectoryError::ReadUnavailable)?;
        if worlds.len() > usize::from(MAX_DIRECTORY_WORLDS) {
            rejected();
            return Err(Error::Unavailable.into());
        }
        for world in &worlds {
            if !display_text(&world.name, 96)
                || world.channels.len() > usize::from(MAX_DIRECTORY_CHANNELS)
                || world.channels.iter().any(|channel| {
                    !display_text(&channel.name, 96) || !display_text(&channel.region, 32)
                })
            {
                rejected();
                return Err(Error::Unavailable.into());
            }
        }

        if let Some((_, principal)) = owner {
            let characters = projected_characters(&self.api, principal, "directory").await?;
            // A committed transfer can hide rows before the snapshot revision advances.
            // Wait for republication instead of serving a smaller roster at the old epoch.
            if usize::try_from(roster_size).ok() != Some(characters.len()) {
                refusal_log::warn("directory", "directory_roster_mismatch", None);
                return Err(DirectoryError::ReadUnavailable);
            }
            for character in characters {
                let world_id = character.world_id.to_string();
                if let Some(world) = worlds.iter_mut().find(|world| world.id == world_id) {
                    if !display_text(&character.name, MAX_CHARACTER_NAME) {
                        rejected();
                        return Err(Error::Unavailable.into());
                    }
                    world.characters.push(Character {
                        id: character.character_id.to_string(),
                        name: character.name,
                    });
                }
            }
        }

        // Both revisions are nonnegative signed bigints, so their sum fits u64.
        let epoch = u64::try_from(public_revision)
            .map_err(|_| Error::Unavailable)
            .inspect_err(|_| rejected())?
            + u64::try_from(owner_revision)
                .map_err(|_| Error::Unavailable)
                .inspect_err(|_| rejected())?;
        let body = serde_json::to_vec(&Snapshot { epoch, worlds })
            .map_err(|_| Error::Unavailable)
            .inspect_err(|_| rejected())?;
        if body.len() > MAX_BODY {
            rejected();
            return Err(Error::Unavailable.into());
        }

        if let Some((token, principal)) = owner {
            // A roster replacement between the public snapshot and the LCFA read
            // must not return newer characters under an earlier epoch.
            let revision = sqlx::query_scalar::<_, i64>(
                "SELECT directory_revision FROM account_character_snapshots WHERE account_id=$1",
            )
            .bind(principal.account_id)
            .fetch_optional(&self.pool)
            .await
            .inspect_err(|_| unreadable())
            .map_err(|_| DirectoryError::ReadUnavailable)?
            .unwrap_or_default();
            if revision != owner_revision {
                refusal_log::warn("directory", "directory_snapshot_changed", None);
                return Err(Error::Unavailable.into());
            }
            recheck_owner(&self.api, token, principal)
                .await
                .inspect_err(log)?;
        }
        Ok(body)
    }

    async fn read_public(
        &self,
        owner: Option<Principal>,
    ) -> Result<(i64, i64, i64, Vec<World>), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let (public, roster, roster_size) = sqlx::query_as(
            "SELECT e.revision, coalesce(s.directory_revision,0),
                    (SELECT count(*) FROM account_characters c WHERE c.account_id=s.account_id)
             FROM client_directory_epoch e
             LEFT JOIN account_character_snapshots s ON s.account_id=$1
             WHERE e.id=1",
        )
        .bind(owner.map(|principal| principal.account_id))
        .fetch_one(&mut *tx)
        .await?;
        let worlds = public_worlds(&mut tx).await?;
        tx.commit().await?;
        Ok((public, roster, roster_size, worlds))
    }
}

/// Size of the candidate public directory using the wire encoder and widest epoch.
pub async fn public_directory_size(conn: &mut PgConnection) -> Result<usize, sqlx::Error> {
    let snapshot = Snapshot {
        epoch: u64::MAX,
        worlds: public_worlds(conn).await?,
    };
    serde_json::to_vec(&snapshot)
        .map(|bytes| bytes.len())
        .map_err(|error| sqlx::Error::Encode(Box::new(error)))
}

async fn public_worlds(conn: &mut PgConnection) -> Result<Vec<World>, sqlx::Error> {
    let rows: Vec<WorldRow> = sqlx::query_as(
        "SELECT w.id::text,
                 CASE WHEN client_directory_world_name_valid(w.name) THEN w.name
                      ELSE 'World ' || w.id::text END,
                 (SELECT coalesce(jsonb_agg(jsonb_build_object(
                     'id', c.channel_id, 'name', c.directory_name,
                     'pvp_type', c.directory_pvp_type, 'region', c.directory_region
                 ) ORDER BY c.channel_id), '[]'::jsonb)
                  FROM (
                      SELECT channel_id, directory_name, directory_pvp_type, directory_region
                      FROM game_channels WHERE world_id=w.id AND directory_name IS NOT NULL
                      ORDER BY channel_id LIMIT $1
                  ) c)
             FROM (SELECT id, name FROM world_status ORDER BY id LIMIT $2) w
             ORDER BY w.id",
    )
    .bind(i64::from(MAX_DIRECTORY_CHANNELS) + 1)
    .bind(i64::from(MAX_DIRECTORY_WORLDS) + 1)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, Json(channels))| World {
            id,
            name,
            channels,
            characters: Vec::new(),
        })
        .collect())
}

type WorldRow = (String, String, Json<Vec<Channel>>);

fn display_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}
