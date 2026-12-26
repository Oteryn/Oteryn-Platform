//! Catalogue publications from the running game servers (testing and
//! pre-production only): who may publish, and the one verify, record and
//! activate step. Nothing here depends on how the bytes arrived.
use super::{
    Candidate, Error, Fence, MAX_FILE_BYTES, Provenance, Result, SOURCE_SETTINGS, Source,
    arm_statement_timeout, key, publication::WikiProjection, review, sha, token, verify_provenance,
};
use oteryn_admin::audit::{self, AuditContext, Entry};
use oteryn_internal_api::guard::Identity;
use serde::Deserialize;
use serde_json::json;
use sqlx::{PgExecutor, PgPool};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

mod http;
pub use http::{ROUTE, configured_router};
#[cfg(test)]
mod tests;

/// The identity group of the publication route and of nothing else.
pub const GROUP: &str = "world-catalog-publisher";
const ENABLED: &str = "OTERYN_WORLD_CATALOG_PUSH_ENABLED";
const PUBLISHERS: &str = "OTERYN_WORLD_CATALOG_PUBLISHERS";
const PRIMARY_WORLD: &str = "OTERYN_WORLD_CATALOG_PRIMARY_WORLD";
const MAX_BYTES: &str = "OTERYN_WORLD_CATALOG_PUSH_MAX_BYTES";
/// Test only: admits the epoch that grants no activation authority.
const ALLOW_UNALLOCATED: &str = "OTERYN_WORLD_CATALOG_PUSH_ALLOW_UNALLOCATED_EPOCH";
const UNALLOCATED_EPOCH: &str = "preproduction-unallocated";
const DEFAULT_MAX_BYTES: usize = 67_108_864;
const MAX_FUTURE_SECONDS: i64 = 300;
/// Candidates received last are kept even when nothing refers to them.
const KEPT_CANDIDATES: i64 = 5;
/// Dropped per publication, more than one arrives: a backlog shrinks without one
/// long transaction.
const PRUNED_PER_RUN: i64 = 2;

#[derive(Debug, thiserror::Error)]
#[error("world catalogue push configuration: {0}")]
pub struct ConfigError(&'static str);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublisherEntry {
    publisher_id: String,
    san: String,
    worlds: Vec<String>,
    authority_epoch: String,
    ruleset_id: String,
    content_profile_id: String,
}

/// The fence that a publisher's artifacts must declare.
#[derive(Debug, Clone)]
pub(crate) struct Scope {
    pub authority_epoch: String,
    pub ruleset_id: String,
    pub content_profile_id: String,
}

/// One server: its certificate identity and the only worlds it may speak for.
#[derive(Debug, Clone)]
pub struct Publisher {
    pub(crate) publisher_id: String,
    identity: Identity,
    pub(crate) worlds: Vec<Uuid>,
    scope: Scope,
}
impl Publisher {
    pub fn identity(&self) -> Identity {
        self.identity.clone()
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    publishers: Vec<Publisher>,
    pub(crate) primary: Uuid,
    primary_scope: Scope,
    pub(crate) max_bytes: usize,
    publication: bool,
}

fn world(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == value)
}

impl Settings {
    /// `None` unless the deployment is testing or pre-production and the flag is on.
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> std::result::Result<Option<Self>, ConfigError> {
        if !oteryn_core::restricted_environment(&lookup)
            || lookup(ENABLED).as_deref() != Some("true")
        {
            return Ok(None);
        }
        if SOURCE_SETTINGS.iter().any(|name| lookup(name).is_some()) {
            return Err(ConfigError(
                "the pinned catalogue source is also configured; keep one source",
            ));
        }
        let allow_unallocated = lookup(ALLOW_UNALLOCATED).as_deref() == Some("true");
        let entries: Vec<PublisherEntry> =
            serde_json::from_str(&lookup(PUBLISHERS).unwrap_or_default())
                .map_err(|_| ConfigError("the publisher list is not the expected JSON array"))?;
        if entries.is_empty() {
            return Err(ConfigError("the publisher list is empty"));
        }
        let (mut ids, mut sans, mut worlds) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        let mut publishers = Vec::with_capacity(entries.len());
        for entry in entries {
            let identity = Identity::dns_san(&entry.san)
                .ok()
                .filter(|_| entry.san == entry.san.to_ascii_lowercase())
                .ok_or(ConfigError("a SAN is not a lowercase DNS name"))?;
            if !token(&entry.publisher_id, 128, false)
                || !token(&entry.authority_epoch, 128, false)
                || !key(&entry.ruleset_id)
                || !key(&entry.content_profile_id)
            {
                return Err(ConfigError("a publisher entry has an invalid value"));
            }
            if entry.authority_epoch == UNALLOCATED_EPOCH && !allow_unallocated {
                return Err(ConfigError("an unallocated authority epoch cannot publish"));
            }
            if !ids.insert(entry.publisher_id.clone()) || !sans.insert(entry.san) {
                return Err(ConfigError("a publisher id or SAN is repeated"));
            }
            let mut own = Vec::with_capacity(entry.worlds.len());
            for value in &entry.worlds {
                let id = world(value).ok_or(ConfigError("a world id is not a canonical UUID"))?;
                if !worlds.insert(id) {
                    return Err(ConfigError("a world is listed twice"));
                }
                own.push(id);
            }
            if own.is_empty() {
                return Err(ConfigError("a publisher has no world"));
            }
            publishers.push(Publisher {
                publisher_id: entry.publisher_id,
                identity,
                worlds: own,
                scope: Scope {
                    authority_epoch: entry.authority_epoch,
                    ruleset_id: entry.ruleset_id,
                    content_profile_id: entry.content_profile_id,
                },
            });
        }
        let primary = lookup(PRIMARY_WORLD)
            .as_deref()
            .and_then(world)
            .ok_or(ConfigError("the primary world is missing or invalid"))?;
        let primary_scope = publishers
            .iter()
            .find(|publisher| publisher.worlds.contains(&primary))
            .map(|publisher| publisher.scope.clone())
            .ok_or(ConfigError("the primary world belongs to no publisher"))?;
        let max_bytes = match lookup(MAX_BYTES) {
            None => DEFAULT_MAX_BYTES,
            Some(value) => value
                .parse::<usize>()
                .ok()
                .filter(|bytes| (1..=MAX_FILE_BYTES).contains(bytes))
                .ok_or(ConfigError("the body limit is out of range"))?,
        };
        Ok(Some(Self {
            publishers,
            primary,
            primary_scope,
            max_bytes,
            publication: lookup("OTERYN_WORLD_CATALOG_PUBLICATION_ENABLED").as_deref()
                == Some("true"),
        }))
    }

    pub fn configured() -> std::result::Result<Option<Self>, ConfigError> {
        Self::from_lookup(|name| {
            std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
        })
    }

    pub fn publishers(&self) -> &[Publisher] {
        &self.publishers
    }

    pub(crate) fn primary_scope(&self) -> &Scope {
        &self.primary_scope
    }
}

/// What a publisher declares about the bytes it hands over.
#[derive(Debug, Clone)]
pub(crate) struct Declared {
    pub worlds: Vec<Uuid>,
    pub source_revision: String,
    pub artifact_sha256: String,
    /// Unix seconds of the deployment. Orders declarations per world.
    pub sequence: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    Invalid,
    ForeignWorld,
}

impl Declared {
    /// Everything that can be refused before the bytes are read.
    pub(crate) fn admit(&self, publisher: &Publisher) -> std::result::Result<(), Refusal> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
            .ok_or(Refusal::Invalid)?;
        let unique: BTreeSet<_> = self.worlds.iter().collect();
        if self.worlds.is_empty()
            || unique.len() != self.worlds.len()
            || !sha(&self.source_revision, 40)
            || !sha(&self.artifact_sha256, 64)
            || self.sequence <= 0
            || self.sequence > now.saturating_add(MAX_FUTURE_SECONDS)
        {
            return Err(Refusal::Invalid);
        }
        if self.worlds.iter().any(|id| !publisher.worlds.contains(id)) {
            return Err(Refusal::ForeignWorld);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The wiki now shows this snapshot.
    Activated,
    /// Stored, and the wiki was not moved.
    Recorded,
    /// This declaration was already stored.
    Unchanged,
    /// A later deployment is already stored for one of the worlds.
    Superseded,
}
impl Outcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Activated => "activated",
            Self::Recorded => "recorded",
            Self::Unchanged => "unchanged",
            Self::Superseded => "superseded",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    Newer,
    Repeat,
    Superseded,
}

async fn standing<'e>(
    db: impl PgExecutor<'e>,
    declared: &Declared,
    snapshot_id: &str,
) -> Result<Standing> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT snapshot_id,sequence FROM world_content_deployments WHERE world_id=ANY($1)",
    )
    .bind(&declared.worlds)
    .fetch_all(db)
    .await
    .map_err(|_| Error::Unavailable)?;
    if rows
        .iter()
        .any(|(id, sequence)| *sequence == declared.sequence && id != snapshot_id)
    {
        return Err(Error::ProvenanceConflict);
    }
    if rows
        .iter()
        .any(|(_, sequence)| *sequence > declared.sequence)
    {
        return Ok(Standing::Superseded);
    }
    Ok(
        if rows.len() == declared.worlds.len()
            && rows
                .iter()
                .all(|(_, sequence)| *sequence == declared.sequence)
        {
            Standing::Repeat
        } else {
            Standing::Newer
        },
    )
}

/// Whether the wiki already shows the snapshot. A configured snapshot with no
/// active one is shown only when it has no category to project: an authority
/// recovery leaves the same pointers before anything was projected.
fn wiki_shows(cut: &review::Cut, snapshot_id: &str, projection: Option<&WikiProjection>) -> bool {
    cut.configured.as_deref() == Some(snapshot_id)
        && match cut.active.as_deref() {
            Some(active) => active == snapshot_id,
            None => projection.is_some_and(WikiProjection::is_empty),
        }
}

/// Drop candidates that were never selected, that no world declares and that are
/// not among the last received, with their record cache. A snapshot with a wiki
/// version stays: other modules refer to its world version.
async fn prune_candidates(db: &PgPool) -> Result<()> {
    let mut tx = db.begin().await.map_err(|_| Error::Unavailable)?;
    arm_statement_timeout(&mut tx).await?;
    // The publication lock, so no selection changes under the choice.
    review::cut(&mut *tx, true)
        .await
        .map_err(|_| Error::Unavailable)?;
    let unused: Vec<String> = sqlx::query_scalar(
        "SELECT c.snapshot_id FROM world_catalog_candidates c
         WHERE NOT EXISTS(SELECT 1 FROM world_catalog_versions v WHERE v.snapshot_id=c.snapshot_id)
           AND NOT EXISTS(SELECT 1 FROM world_content_deployments d
                          WHERE d.snapshot_id=c.snapshot_id)
           AND NOT EXISTS(SELECT 1 FROM world_catalog_retired_snapshots r
                          WHERE r.snapshot_id=c.snapshot_id)
           AND NOT EXISTS(SELECT 1 FROM world_catalog_publication p
                          WHERE c.snapshot_id IN (p.snapshot_id,p.configured_snapshot_id))
           AND c.snapshot_id NOT IN (SELECT snapshot_id FROM world_catalog_candidates
                                     ORDER BY received_at DESC, snapshot_id LIMIT $1)
         ORDER BY c.received_at, c.snapshot_id LIMIT $2",
    )
    .bind(KEPT_CANDIDATES)
    .bind(PRUNED_PER_RUN)
    .fetch_all(&mut *tx)
    .await
    .map_err(|_| Error::Unavailable)?;
    for statement in [
        "DELETE FROM world_catalog_records WHERE snapshot_id=ANY($1)",
        "DELETE FROM world_catalog_candidates WHERE snapshot_id=ANY($1)",
    ] {
        sqlx::query(statement)
            .bind(&unused)
            .execute(&mut *tx)
            .await
            .map_err(|_| Error::Unavailable)?;
    }
    tx.commit().await.map_err(|_| Error::Unavailable)
}

async fn check_epoch<'e>(db: impl PgExecutor<'e>, primary: bool, epoch: &str) -> Result<()> {
    if primary {
        let retired: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM world_catalog_retired_epochs WHERE authority_epoch=$1)",
        )
        .bind(epoch)
        .fetch_one(db)
        .await
        .map_err(|_| Error::Unavailable)?;
        if retired {
            return Err(Error::ProvenanceConflict);
        }
    }
    Ok(())
}

/// Verify the bytes against the publisher's fence, record what its worlds run and,
/// for the primary world, move the wiki. A refusal stores nothing. A selected
/// staff rollback always wins. Returns the outcome and the snapshot id.
pub(crate) async fn publish_artifact(
    db: &PgPool,
    settings: &Settings,
    publisher: &Publisher,
    artifact: Vec<u8>,
    declared: &Declared,
) -> Result<(Outcome, String)> {
    declared.admit(publisher).map_err(|refusal| match refusal {
        Refusal::Invalid => Error::InvalidInput,
        Refusal::ForeignWorld => Error::ProvenanceConflict,
    })?;
    let scope = publisher.scope.clone();
    let (revision, digest) = (
        declared.source_revision.clone(),
        declared.artifact_sha256.clone(),
    );
    let candidate = tokio::task::spawn_blocking(move || {
        let provenance = Provenance {
            source_revision: &revision,
            authority_epoch: &scope.authority_epoch,
            ruleset_id: &scope.ruleset_id,
            content_profile_id: &scope.content_profile_id,
            snapshot_id: None,
            // Settings exist only outside production.
            non_production: true,
        };
        let (snapshot, artifact_sha256) =
            verify_provenance(&artifact, digest.as_bytes(), &provenance)?;
        Ok::<_, Error>(Candidate {
            snapshot: snapshot.into(),
            artifact,
            artifact_sha256,
        })
    })
    .await
    .map_err(|_| Error::Unavailable)??;
    let id = candidate.snapshot_id().to_owned();
    let primary = declared.worlds.contains(&settings.primary);
    // A record-only push never activates, so a world whose server is on an epoch
    // that the primary world left can still report what it runs.
    check_epoch(db, primary, &publisher.scope.authority_epoch).await?;
    let before = standing(db, declared, &id).await?;
    if before == Standing::Superseded {
        return Ok((Outcome::Superseded, id));
    }
    if before == Standing::Newer {
        candidate.persist_inactive(db).await?;
    }
    let allocated = publisher.scope.authority_epoch != UNALLOCATED_EPOCH;
    let moves = allocated && settings.publication && primary;
    // Read the projection before the lock; the lock rechecks what it was read for.
    let projection = if moves {
        let cut = review::cut(db, false)
            .await
            .map_err(|_| Error::Unavailable)?;
        if cut.rollback_selected || wiki_shows(&cut, &id, None) {
            None
        } else {
            Some(candidate.wiki_projection(db).await?)
        }
    } else {
        None
    };
    let mut tx = db.begin().await.map_err(|_| Error::Unavailable)?;
    arm_statement_timeout(&mut tx).await?;
    // The same publication lock as the staff and refresh paths.
    let cut = review::cut(&mut *tx, true)
        .await
        .map_err(|_| Error::Unavailable)?;
    check_epoch(&mut *tx, primary, &publisher.scope.authority_epoch).await?;
    let locked = standing(&mut *tx, declared, &id).await?;
    if locked == Standing::Superseded {
        return Ok((Outcome::Superseded, id));
    }
    let activate = moves && !cut.rollback_selected && !wiki_shows(&cut, &id, projection.as_ref());
    sqlx::query(
        "INSERT INTO world_content_deployments(world_id,publisher_id,snapshot_id,source_revision,sequence)
         SELECT world_id,$2,$3,$4,$5 FROM unnest($1::uuid[]) AS declared(world_id)
         ON CONFLICT(world_id) DO UPDATE SET publisher_id=EXCLUDED.publisher_id,
             snapshot_id=EXCLUDED.snapshot_id, source_revision=EXCLUDED.source_revision,
             sequence=EXCLUDED.sequence, declared_at=now()
         WHERE world_content_deployments.sequence<EXCLUDED.sequence",
    )
    .bind(&declared.worlds)
    .bind(&publisher.publisher_id)
    .bind(&id)
    .bind(&declared.source_revision)
    .bind(declared.sequence)
    .execute(&mut *tx)
    .await
    .map_err(|_| Error::Unavailable)?;
    if activate {
        let projection = projection.ok_or(Error::Unavailable)?;
        let published = candidate.activate_pushed(&mut tx, &projection).await?;
        audit::append(
            &mut tx,
            Entry {
                context: AuditContext {
                    actor: None,
                    request_id: Uuid::now_v7(),
                },
                action: "world.catalog.pushed",
                target: &id,
                before: json!(cut),
                after: json!({"publisher_id": publisher.publisher_id,
                              "sequence": declared.sequence,
                              "source_revision": declared.source_revision,
                              "published": published}),
            },
        )
        .await
        .map_err(|_| Error::Unavailable)?;
    }
    tx.commit().await.map_err(|_| Error::Unavailable)?;
    // Best effort: the publication is committed whatever happens to old candidates.
    let _ = prune_candidates(db).await;
    let outcome = if activate {
        Outcome::Activated
    } else if allocated && locked == Standing::Repeat {
        Outcome::Unchanged
    } else {
        Outcome::Recorded
    };
    Ok((outcome, id))
}

/// The retained snapshot that the last publication selected, as the source fence
/// of the staff rollback.
pub(crate) async fn pinned_source(db: &PgPool) -> std::result::Result<Option<Source>, sqlx::Error> {
    let pin: Option<review::Pin> = sqlx::query_as(
        "SELECT c.snapshot_id,c.artifact_sha256,c.source_revision,c.authority_epoch,
                c.ruleset_id,c.content_profile_id
         FROM world_catalog_publication p
         JOIN world_catalog_candidates c
           ON c.snapshot_id=COALESCE(p.configured_snapshot_id,p.snapshot_id)
         WHERE p.singleton",
    )
    .fetch_optional(db)
    .await?;
    Ok(pin.map(|pin| {
        Source::local(
            PathBuf::new(),
            Fence {
                source_revision: pin.source_revision,
                authority_epoch: pin.authority_epoch,
                ruleset_id: pin.ruleset_id,
                content_profile_id: pin.content_profile_id,
                snapshot_id: pin.snapshot_id,
            },
            pin.artifact_sha256,
        )
    }))
}

/// Per world: what was published, what the wiki shows and what the connected
/// node reports it runs.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct WorldStatus {
    pub world_id: Uuid,
    pub publisher_id: Option<String>,
    pub published: Option<String>,
    pub wiki: Option<String>,
    #[sqlx(skip)]
    pub build: Option<String>,
}

pub(crate) async fn world_statuses(
    db: &PgPool,
    settings: &Settings,
) -> std::result::Result<Vec<WorldStatus>, sqlx::Error> {
    let (worlds, publishers): (Vec<Uuid>, Vec<String>) = settings
        .publishers
        .iter()
        .flat_map(|publisher| {
            publisher
                .worlds
                .iter()
                .map(move |world| (*world, publisher.publisher_id.clone()))
        })
        .unzip();
    let mut statuses: Vec<WorldStatus> = sqlx::query_as(
        "WITH configured AS (
             SELECT * FROM unnest($1::uuid[],$2::text[]) AS c(world_id,publisher_id)
         ), worlds AS (
             SELECT COALESCE(c.world_id,d.world_id) AS world_id,
                    COALESCE(d.publisher_id,c.publisher_id) AS publisher_id,
                    d.source_revision AS published
             FROM configured c
             FULL JOIN world_content_deployments d ON d.world_id=c.world_id
         )
         SELECT w.world_id, w.publisher_id, w.published,
                (SELECT c.source_revision FROM world_catalog_publication p
                 JOIN world_catalog_candidates c USING(snapshot_id) WHERE p.singleton) AS wiki
         FROM worlds w ORDER BY w.world_id",
    )
    .bind(worlds)
    .bind(publishers)
    .fetch_all(db)
    .await?;
    let builds = oteryn_admin::console::current_world_builds(db)
        .await
        .map_err(|error| match error {
            oteryn_admin::control::Error::Storage(source) => source,
            other => sqlx::Error::Protocol(other.to_string()),
        })?;
    for status in &mut statuses {
        status.build = builds.get(&status.world_id.to_string()).cloned();
    }
    Ok(statuses)
}
