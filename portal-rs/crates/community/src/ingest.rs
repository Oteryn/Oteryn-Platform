//! Bounded, authenticated public projection ingestion. Reads return game facts only;
//! callers must apply Platform privacy policy before public presentation.
use axum::{
    Extension, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use oteryn_internal_api::{
    canonical::{self, Value},
    guard::{self, IdentityMap, JsonRule, RoutePolicy},
};
use sqlx::{PgPool, Row};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
#[path = "ingest/ingest_schema.rs"]
mod ingest_schema;
use ingest_schema::publication;
#[path = "ingest_budget.rs"]
pub(crate) mod budget;

#[derive(Debug, Clone, Copy)]
pub struct Family {
    pub name: &'static str,
    pub path: &'static str,
    pub operation: &'static str,
    pub max_bytes: usize,
}
pub const FAMILIES: &[Family] = &[
    Family {
        name: "highscores",
        path: "highscores",
        operation: "PublishWorldHighscoresV1",
        max_bytes: 262144,
    },
    Family {
        name: "character_profile",
        path: "character-profile",
        operation: "PublishCharacterProfileV1",
        max_bytes: 2048,
    },
    Family {
        name: "character_deaths",
        path: "character-deaths",
        operation: "PublishCharacterDeathsV1",
        max_bytes: 32768,
    },
    Family {
        name: "guild",
        path: "guild",
        operation: "PublishGuildV1",
        max_bytes: 262144,
    },
    Family {
        name: "house",
        path: "house",
        operation: "PublishHouseV1",
        max_bytes: 2048,
    },
    Family {
        name: "world_online",
        path: "world-online",
        operation: "PublishWorldOnlineV1",
        max_bytes: 524288,
    },
];
#[derive(Debug, Clone, Default)]
pub struct Config {
    pub enabled: bool,
    pub source_authority: String,
}
#[derive(Debug, Clone)]
struct Ingest {
    db: PgPool,
    config: Config,
    family: Option<Family>,
}
/// The TLS adapter supplies VerifiedClient; headers cannot establish identity.
pub fn router(db: PgPool, identities: Arc<IdentityMap>, config: Config) -> Router {
    let mut router = Router::new();
    for family in FAMILIES
        .iter()
        .copied()
        .map(Some)
        .chain(std::iter::once(None))
    {
        let path = family.map_or("watermark", |f| f.path);
        let policy = RoutePolicy {
            enabled: config.enabled && ingest_schema::authority(&config.source_authority),
            group: "game-public".into(),
            max_body_bytes: family.map_or(512, |f| f.max_bytes),
            max_json_depth: 6,
            json: JsonRule::Object,
        };
        let route = Router::new()
            .route(&format!("/internal/v1/game-public/{path}"), post(handle))
            .with_state(Ingest {
                db: db.clone(),
                config: config.clone(),
                family,
            });
        router = router.merge(guard::protect(route, identities.clone(), policy));
    }
    router.layer(axum::middleware::from_fn(cache_headers))
}
async fn cache_headers(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // Laravel permits media type parameters and case-insensitive identity encoding.
    for name in ["content-type", "content-encoding"] {
        if request.headers().get_all(name).iter().count() == 1 {
            let normalized = request
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|v| {
                    if name == "content-type" {
                        v.split(';')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase()
                    } else {
                        v.trim().to_ascii_lowercase()
                    }
                });
            if let Some(value) = normalized.and_then(|v| axum::http::HeaderValue::from_str(&v).ok())
            {
                request
                    .headers_mut()
                    .insert(axum::http::HeaderName::from_static(name), value);
            }
        }
    }
    let mut response = next.run(request).await;
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        *response.status_mut() = StatusCode::BAD_REQUEST;
    }
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-store, private"),
    );
    response
        .headers_mut()
        .insert("pragma", axum::http::HeaderValue::from_static("no-cache"));
    response
}
async fn handle(
    State(state): State<Ingest>,
    Extension(publisher): Extension<guard::PublisherKey>,
    Extension(value): Extension<Value>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if headers.get("content-length").is_some_and(|length| {
        length.to_str().ok().and_then(|s| s.parse::<usize>().ok()) != Some(body.len())
    }) {
        return guard::failure(StatusCode::BAD_REQUEST);
    }
    if canonical::encode(&value).ok().as_deref() != Some(body.as_ref()) {
        return guard::failure(StatusCode::BAD_REQUEST);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let publication = match publication(state.family, &value, now) {
        Ok(p) => p,
        Err(()) => return guard::failure(StatusCode::BAD_REQUEST),
    };
    if publication.authority != state.config.source_authority {
        return guard::failure(StatusCode::UNAUTHORIZED);
    }
    let route = format!("v1/{}", state.family.map_or("watermark", |f| f.path));
    if let Err(response) =
        budget::check(&state.db, &publisher, &route, budget::configured_limit()).await
    {
        return *response;
    }
    match apply(&state.db, &publication).await {
        Ok(result) => {
            axum::Json(serde_json::json!({"contract_version":1,"result":result})).into_response()
        }
        Err(ApplyError::Conflict) => guard::failure(StatusCode::CONFLICT),
        Err(ApplyError::Database) => guard::failure(StatusCode::SERVICE_UNAVAILABLE),
    }
}
#[derive(Debug)]
pub(super) struct Publication {
    family: String,
    subject: String,
    authority: String,
    epoch: String,
    revision: String,
    observed: i64,
    watermark: bool,
    payload: serde_json::Value,
}
#[derive(Debug)]
enum ApplyError {
    Conflict,
    Database,
}
impl From<sqlx::Error> for ApplyError {
    fn from(_: sqlx::Error) -> Self {
        Self::Database
    }
}
async fn apply(db: &PgPool, p: &Publication) -> Result<&'static str, ApplyError> {
    let family = if p.family == "guild" {
        "guild_v1"
    } else {
        &p.family
    };
    let mut tx = db.begin().await?;
    let highest: Option<String> = sqlx::query_scalar(
        "SELECT highest_epoch::text FROM public_projection_state WHERE id=1 FOR UPDATE",
    )
    .fetch_one(&mut *tx)
    .await?;
    if highest
        .as_ref()
        .is_some_and(|h| compare(&p.epoch, h).is_lt())
    {
        return Ok("superseded");
    }
    sqlx::query("UPDATE public_projection_state SET highest_epoch=$1::numeric WHERE id=1")
        .bind(&p.epoch)
        .execute(&mut *tx)
        .await?;
    if p.watermark
        && sqlx::query_scalar::<_, bool>("SELECT public_projection_conflicted($1)")
            .bind(family)
            .fetch_one(&mut *tx)
            .await?
    {
        return Err(ApplyError::Conflict);
    }
    let current = sqlx::query("SELECT version::text, epoch::text, watermark, payload FROM public_snapshots WHERE family=$1 AND subject=$2 AND is_watermark=$3").bind(family).bind(&p.subject).bind(p.watermark).fetch_optional(&mut *tx).await?;
    if let Some(row) = current {
        let epoch: String = row.try_get("epoch")?;
        let version: String = row.try_get("version")?;
        let payload: serde_json::Value = row.try_get("payload")?;
        let legacy_profile =
            family == "character_profile" && payload.get("source_authority").is_none();
        let watermark: i64 = row.try_get("watermark")?;
        if p.watermark {
            if epoch == p.epoch && p.observed <= watermark {
                if legacy_profile && p.observed == watermark {
                    restore_profile_provenance(&mut tx, p).await?;
                    tx.commit().await?;
                }
                return Ok("superseded");
            }
        } else {
            let order = compare(&p.epoch, &epoch).then_with(|| compare(&p.revision, &version));
            if order.is_lt() {
                return Ok("superseded");
            }
            if order.is_eq() {
                return if payload == p.payload {
                    Ok("accepted")
                } else if legacy_profile && p.observed == watermark && {
                    let mut authenticated_payload = p.payload.clone();
                    authenticated_payload.as_object_mut().is_some_and(|object| {
                        object.remove("source_authority");
                        serde_json::Value::Object(object.clone()) == payload
                    })
                } {
                    restore_profile_provenance(&mut tx, p).await?;
                    tx.commit().await?;
                    Ok("accepted")
                } else {
                    conflict(&mut tx, family, &p.subject, &p.epoch, &p.revision).await?;
                    tx.commit().await?;
                    Err(ApplyError::Conflict)
                };
            }
        }
    }
    sqlx::query("INSERT INTO public_snapshots (family,subject,is_watermark,epoch,version,watermark,payload,profile_name_observed_at) VALUES ($1,$2,$3,$4::numeric,$5::numeric,$6,$7,CASE WHEN $1='character_profile' AND NOT $3 AND jsonb_array_length($7->'profile')=1 THEN $6 END) ON CONFLICT (family,subject,is_watermark) DO UPDATE SET previous_snapshot=jsonb_build_object('epoch',public_snapshots.epoch::text,'version',public_snapshots.version::text,'watermark',public_snapshots.watermark,'payload',public_snapshots.payload),epoch=EXCLUDED.epoch,version=EXCLUDED.version,watermark=EXCLUDED.watermark,payload=EXCLUDED.payload,
     profile_name_observed_at=CASE
         WHEN EXCLUDED.profile_name_observed_at IS NOT NULL
           AND public_snapshots.epoch=EXCLUDED.epoch
           AND public_snapshots.payload->'profile'->0->>'name'=EXCLUDED.payload->'profile'->0->>'name'
           AND public_snapshots.payload->'profile'->0->>'world_id'=EXCLUDED.payload->'profile'->0->>'world_id'
         THEN COALESCE(public_snapshots.profile_name_observed_at,public_snapshots.watermark)
         ELSE EXCLUDED.profile_name_observed_at
     END")
 .bind(family).bind(&p.subject).bind(p.watermark).bind(&p.epoch).bind(&p.revision).bind(p.observed).bind(&p.payload).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok("accepted")
}
async fn restore_profile_provenance(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    publication: &Publication,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE public_snapshots SET payload=$3 WHERE family='character_profile' AND subject=$1 AND is_watermark=$2")
        .bind(&publication.subject)
        .bind(publication.watermark)
        .bind(&publication.payload)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
fn compare(a: &str, b: &str) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}
/// Latest eligible subject snapshot. Old epochs never become current after an epoch raise.
/// This API does not grant permission to expose privacy-controlled fields.
pub async fn latest(
    db: &PgPool,
    family: &str,
    subject: &str,
) -> Result<Option<serde_json::Value>, sqlx::Error> {
    // Legacy callers address either generation as "guild". Prefer V2 when
    // both exist, and check its fence before exposing the selected payload.
    if family == "guild" {
        return sqlx::query_scalar(
            "SELECT payload FROM (
                SELECT family, subject, payload FROM public_snapshots
                WHERE family IN ('guild', 'guild_v1') AND subject=$1 AND NOT is_watermark
                  AND epoch=(SELECT highest_epoch FROM public_projection_state WHERE id=1)
                ORDER BY (family='guild') DESC LIMIT 1
             ) selected WHERE NOT public_projection_conflicted(family,subject)",
        )
        .bind(subject)
        .fetch_optional(db)
        .await;
    }
    sqlx::query_scalar("SELECT payload FROM public_snapshots WHERE family=$1 AND subject=$2 AND NOT public_projection_conflicted(family,subject) AND NOT is_watermark AND epoch=(SELECT highest_epoch FROM public_projection_state WHERE id=1)").bind(family).bind(subject).fetch_optional(db).await
}
#[cfg(test)]
#[path = "ingest/ingest_tests.rs"]
mod ingest_tests;

/// Environment activation is limited to testing and preproduction, matching Laravel.
/// Missing or invalid configuration leaves every endpoint unavailable.
pub fn configured_router(db: PgPool) -> Router {
    let enabled = std::env::var("PORTAL_PUBLIC_PROJECTIONS_ENABLED").as_deref() == Ok("true")
        && oteryn_core::restricted_environment(|key| std::env::var(key).ok());
    let source_authority = std::env::var("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").unwrap_or_default();
    let identities = std::env::var("PORTAL_PUBLIC_PROJECTIONS_SAN")
        .ok()
        .and_then(|s| guard::Identity::san(&s).ok())
        .and_then(|identity| {
            IdentityMap::new(vec![guard::Binding {
                identity,
                group: "game-public".into(),
            }])
            .ok()
        })
        .unwrap_or_default();
    router(
        db,
        Arc::new(identities),
        Config {
            enabled,
            source_authority,
        },
    )
}

/// Persist only the first contradictory ordered reference, under the shared epoch
/// write lock. Callers commit this fence before returning the conflict refusal.
pub(crate) async fn conflict(
    db: &mut sqlx::PgConnection,
    family: &str,
    subject: &str,
    epoch: &str,
    revision: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO public_projection_conflicts(family,subject,epoch,revision) VALUES($1,$2,$3::numeric,$4::numeric) ON CONFLICT DO NOTHING")
        .bind(family).bind(subject).bind(epoch).bind(revision).execute(&mut *db).await?;
    sqlx::query("DELETE FROM public_snapshots WHERE family=$1 AND is_watermark")
        .bind(family)
        .execute(db)
        .await?;
    tracing::error!(family, "contradictory public projection quarantined");
    Ok(())
}

pub(crate) use ingest_schema::valid_projection_name;
