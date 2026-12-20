use super::{
    Definition, Error, Flags, Kind, Media, Puzzles,
    http::{configured_flags_from, configured_world, status},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    http::{Extensions, StatusCode, header},
    response::IntoResponse,
    routing::post,
};
use oteryn_world::{WorldStore, sprites};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use std::{future::Future, path::PathBuf, sync::Arc};
use time::Date;
use uuid::Uuid;

const MAX_BODY_BYTES: usize = 16 * 1024;

/// Request authority supplied by the binary's staff guard, never from the JSON body.
pub trait PublicationAuthority: Send + Sync {
    fn account(&self) -> Uuid;

    /// Recheck the live staff session and editorial grant after resource locks.
    fn authorize(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Append evidence for a new publication within its write transaction.
    fn audit(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        publication: &Publication,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Audit metadata omitting the clue, correct choice, and media locator.
#[derive(Debug)]
pub struct Publication {
    pub id: Uuid,
    pub day: Date,
    pub kind: Kind,
    pub world_version: Uuid,
}

#[derive(Debug, Clone, Default)]
pub struct PublicationDirectories {
    pub atlas: Option<PathBuf>,
    pub sprites: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Input {
    day: String,
    definition: Definition,
    media: Option<MediaSelection>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum MediaSelection {
    Atlas {
        floor: u8,
        zoom: u32,
        x: u32,
        y: u32,
    },
    Monster {
        manifest_sha256: String,
        appearance_id: u32,
        pattern: Option<[u32; 3]>,
    },
}

impl MediaSelection {
    fn kind(&self) -> Kind {
        match self {
            Self::Atlas { .. } => Kind::Atlas,
            Self::Monster { .. } => Kind::Monster,
        }
    }

    fn load(self, directories: PublicationDirectories, commit: &str) -> Result<Media, Error> {
        match self {
            Self::Atlas { floor, zoom, x, y } => Media::atlas_tile(
                &directories.atlas.ok_or(Error::Unavailable)?,
                commit,
                floor,
                &format!("{zoom}/{x}/{y}.webp"),
            ),
            Self::Monster {
                manifest_sha256,
                appearance_id,
                pattern,
            } => Media::monster_thumbnail(
                &directories.sprites.ok_or(Error::Unavailable)?,
                commit,
                &manifest_sha256,
                sprites::Request {
                    kind: sprites::Kind::Creature,
                    appearance_id,
                    pattern,
                },
            ),
        }
    }
}

struct Editorial<A> {
    pool: PgPool,
    puzzles: Puzzles,
    directories: PublicationDirectories,
    from_guard: fn(&Extensions) -> Option<A>,
}

/// Mount underneath the binary staff host, session, MFA, editorial and CSRF guard.
/// Only trusted guard extensions may be used by `from_guard` to produce authority.
pub fn publication_router<A: PublicationAuthority + 'static>(
    pool: PgPool,
    world: WorldStore,
    flags: Flags,
    directories: PublicationDirectories,
    from_guard: fn(&Extensions) -> Option<A>,
) -> Router {
    if !flags.daily_puzzles {
        return Router::new();
    }
    Router::new()
        .route("/admin/puzzles/publish", post(publish::<A>))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            MAX_BODY_BYTES,
        ))
        .layer(axum::middleware::from_fn(crate::browser::deadline))
        .with_state(Arc::new(Editorial {
            puzzles: Puzzles::new(pool.clone(), world, flags),
            pool,
            directories,
            from_guard,
        }))
}

/// Apply the binary's staff guard only when the route is enabled.
pub fn configured_publication_router<A: PublicationAuthority + 'static, E>(
    pool: PgPool,
    from_guard: fn(&Extensions) -> Option<A>,
    guard: impl FnOnce(Router, PgPool) -> Result<Router, E>,
) -> Result<Router, E> {
    let flags = configured_flags_from(&|key| std::env::var(key).ok());
    if !flags.daily_puzzles {
        return Ok(Router::new());
    }
    guard(
        publication_router(
            pool.clone(),
            configured_world(pool.clone(), flags.daily_puzzles),
            flags,
            PublicationDirectories {
                atlas: std::env::var_os("OTERYN_ATLAS_DIRECTORY")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from),
                sprites: std::env::var_os("OTERYN_PUZZLE_SPRITES_DIRECTORY")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from),
            },
            from_guard,
        ),
        pool,
    )
}

async fn publish<A: PublicationAuthority + 'static>(
    State(state): State<Arc<Editorial<A>>>,
    request: Request,
) -> impl IntoResponse {
    let result = publish_request(&state, request).await;
    (
        [(header::CACHE_CONTROL, "no-store")],
        result.map(|id| (StatusCode::CREATED, Json(serde_json::json!({ "id": id })))),
    )
}

async fn publish_request<A: PublicationAuthority>(
    state: &Editorial<A>,
    request: Request,
) -> Result<Uuid, StatusCode> {
    let authority = (state.from_guard)(request.extensions()).ok_or(StatusCode::FORBIDDEN)?;
    let Json(input) = Json::<Input>::from_request(request, &())
        .await
        .map_err(|error| error.status())?;
    let day = Date::parse(
        &input.day,
        time::macros::format_description!("[year]-[month]-[day]"),
    )
    .map_err(|_| StatusCode::BAD_REQUEST)?;
    let request_sha256: [u8; 32] =
        Sha256::digest(serde_json::to_vec(&input).map_err(|_| StatusCode::BAD_REQUEST)?).into();
    let definition = input.definition;
    definition.validate_publication().map_err(status)?;
    let kind = input
        .media
        .as_ref()
        .map_or(Kind::Quiz, MediaSelection::kind);
    if kind != definition.kind {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Load outside the lock. A committed receipt can still be returned when the
    // original artifacts or World version are no longer available.
    let load_media = async {
        if let Some(selection) = input.media {
            let commit = state
                .puzzles
                .source_commit(definition.world_version)
                .await?;
            let directories = state.directories.clone();
            tokio::task::spawn_blocking(move || selection.load(directories, &commit))
                .await
                .map_err(|_| Error::Unavailable)?
                .map(Some)
        } else {
            Ok(None)
        }
    };
    let media = load_media.await;
    let mut tx = crate::browser::begin(&state.pool)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // Keep the account → world evidence and UTC day → staff authorization lock order.
    let actor: Option<Uuid> = sqlx::query_scalar("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(authority.account())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let actor = actor.ok_or(StatusCode::FORBIDDEN)?;
    Puzzles::lock_publication_day(&mut tx, day)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let receipt: Option<Uuid> = sqlx::query_scalar(
        "SELECT puzzle_id FROM puzzle_browser_publication_receipts
         WHERE actor=$1 AND request_sha256=$2",
    )
    .bind(actor)
    .bind(request_sha256.as_slice())
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let replay = if receipt.is_some() {
        receipt
    } else if let Ok(media) = &media {
        // Older publications have ownership evidence in the audit and the
        // materialized request in the immutable slot.
        sqlx::query_scalar(
            "SELECT p.id FROM puzzles_daily p WHERE p.day=$1 AND p.kind=$2
               AND p.definition=$3 AND p.image IS NOT DISTINCT FROM $4
               AND EXISTS (SELECT 1 FROM audit_log a WHERE a.actor=$5
                   AND a.action='puzzles.daily.published' AND a.target=p.id::text
                   AND NOT EXISTS (SELECT 1 FROM puzzle_browser_publication_receipts r
                                   WHERE r.puzzle_id=p.id))",
        )
        .bind(day)
        .bind(kind.key())
        .bind(sqlx::types::Json(&definition))
        .bind(media.as_ref().map(|media| media.bytes.as_slice()))
        .bind(actor)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    } else {
        None
    };
    if let Some(id) = replay {
        authority.authorize(&mut tx).await.map_err(status)?;
        tx.commit()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        return Ok(id);
    }

    let id = state
        .puzzles
        .insert_daily(&mut tx, day, &definition, media.map_err(status)?, None)
        .await
        .map_err(status)?;
    authority.authorize(&mut tx).await.map_err(status)?;
    authority
        .audit(
            &mut tx,
            &Publication {
                id,
                day,
                kind,
                world_version: definition.world_version,
            },
        )
        .await
        .map_err(status)?;
    sqlx::query(
        "INSERT INTO puzzle_browser_publication_receipts (actor,request_sha256,puzzle_id)
         VALUES ($1,$2,$3)",
    )
    .bind(actor)
    .bind(request_sha256.as_slice())
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // Audit and receipt writes can wait past the grant's expiry.
    authority.authorize(&mut tx).await.map_err(status)?;
    // Authorization and auditing may wait across UTC midnight.
    let still_current: bool =
        sqlx::query_scalar("SELECT $1 >= (clock_timestamp() AT TIME ZONE 'UTC')::date")
            .bind(day)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if !still_current {
        return Err(StatusCode::CONFLICT);
    }
    tx.commit()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(id)
}
