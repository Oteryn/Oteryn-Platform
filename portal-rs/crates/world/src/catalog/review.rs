//! Staff review uses persisted metadata and summaries of verified record carriers.
use super::{CAPABILITIES, Candidate, Source};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgExecutor, PgPool};
use uuid::Uuid;

pub(crate) const AUTHORIZE: &str = "world.catalog.authorized";
const RECORD_LIMIT: usize = 50;

pub(crate) fn valid_snapshot_id(id: &str) -> bool {
    id.strip_prefix("sha256:")
        .is_some_and(|digest| super::sha(digest, 64))
}

#[derive(Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub(crate) struct Cut {
    pub active: Option<String>,
    pub configured: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub rollback_selected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection_revision: Option<Uuid>,
}
impl Cut {
    pub fn paused(&self) -> bool {
        self.rollback_selected && self.active.is_some()
    }

    pub fn paused_on_pin(&self, id: &str) -> bool {
        self.paused() && self.configured.as_deref() == Some(id)
    }
}
pub(crate) async fn cut<'e>(db: impl PgExecutor<'e>, lock: bool) -> Result<Cut, sqlx::Error> {
    let query = if lock {
        "SELECT snapshot_id AS active, configured_snapshot_id AS configured, rollback_selected, selection_revision
         FROM world_catalog_publication WHERE singleton FOR UPDATE"
    } else {
        "SELECT snapshot_id AS active, configured_snapshot_id AS configured, rollback_selected, selection_revision
         FROM world_catalog_publication WHERE singleton"
    };
    sqlx::query_as(query).fetch_one(db).await
}

#[derive(Deserialize, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub(crate) struct Pin {
    pub snapshot_id: String,
    pub artifact_sha256: String,
    pub source_revision: String,
    pub authority_epoch: String,
    pub ruleset_id: String,
    pub content_profile_id: String,
}
impl From<&Source> for Pin {
    fn from(source: &Source) -> Self {
        Self {
            snapshot_id: source.fence.snapshot_id.clone(),
            artifact_sha256: source.expected_sha256.clone(),
            source_revision: source.fence.source_revision.clone(),
            authority_epoch: source.fence.authority_epoch.clone(),
            ruleset_id: source.fence.ruleset_id.clone(),
            content_profile_id: source.fence.content_profile_id.clone(),
        }
    }
}

impl From<&Candidate> for Pin {
    fn from(candidate: &Candidate) -> Self {
        let snapshot = &candidate.snapshot;
        Self {
            snapshot_id: snapshot.snapshot_id.clone(),
            artifact_sha256: candidate.artifact_sha256.clone(),
            source_revision: snapshot.source_revision.clone(),
            authority_epoch: snapshot.authority_epoch.clone(),
            ruleset_id: snapshot.ruleset_id.clone(),
            content_profile_id: snapshot.content_profile_id.clone(),
        }
    }
}

#[derive(sqlx::FromRow)]
pub(crate) struct ReviewCandidate {
    #[sqlx(flatten)]
    pub pin: Pin,
    pub retired: bool,
    pub version_id: Option<Uuid>,
}

pub(crate) async fn candidate<'e>(
    db: impl PgExecutor<'e>,
    snapshot_id: &str,
) -> Result<Option<ReviewCandidate>, sqlx::Error> {
    sqlx::query_as(
        "SELECT c.snapshot_id, artifact_sha256, source_revision, authority_epoch, ruleset_id,
                content_profile_id, v.version_id,
                (EXISTS(SELECT 1 FROM world_catalog_retired_epochs r
                        WHERE r.authority_epoch=c.authority_epoch)
                 OR EXISTS(SELECT 1 FROM world_catalog_retired_snapshots r
                           WHERE r.snapshot_id=c.snapshot_id)) AS retired
         FROM world_catalog_candidates c LEFT JOIN world_catalog_versions v USING(snapshot_id)
         WHERE c.snapshot_id=$1",
    )
    .bind(snapshot_id)
    .fetch_optional(db)
    .await
}

#[derive(sqlx::FromRow)]
pub(super) struct Approval {
    pub id: Uuid,
    pub actor: Uuid,
}

pub(super) async fn approval<'e>(
    db: impl PgExecutor<'e>,
    pin: &Pin,
    cut: &Cut,
) -> Result<Option<Approval>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, actor FROM audit_log
         WHERE target=$1 AND before=$2 AND after=$3
           AND action='world.catalog.authorized' AND actor IS NOT NULL
         ORDER BY id DESC LIMIT 1",
    )
    .bind(&pin.snapshot_id)
    .bind(json!(cut))
    .bind(json!(pin))
    .fetch_optional(db)
    .await
}

pub(crate) async fn is_authorized<'e>(
    db: impl PgExecutor<'e>,
    pin: &Pin,
    cut: &Cut,
) -> Result<bool, sqlx::Error> {
    Ok(approval(db, pin, cut).await?.is_some())
}

#[derive(sqlx::FromRow)]
pub(crate) struct CapabilitySummary {
    pub capability_id: String,
    pub active_coverage: String,
    pub candidate_coverage: String,
    pub active_entities: i64,
    pub active_relations: i64,
    pub active_tombstones: i64,
    pub candidate_entities: i64,
    pub candidate_relations: i64,
    pub candidate_tombstones: i64,
}

#[derive(sqlx::FromRow)]
pub(crate) struct RecordChange {
    pub record_class: String,
    pub record_key: String,
    pub active_capability: Option<String>,
    pub candidate_capability: Option<String>,
}

pub(crate) struct Review {
    pub candidate: ReviewCandidate,
    pub cut: Cut,
    pub capabilities: Vec<CapabilitySummary>,
    pub changes: Vec<RecordChange>,
    pub truncated: bool,
    pub authorized: bool,
}
pub(crate) async fn load(pool: &PgPool, id: &str) -> Result<Option<Review>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Bound the comparison with a statement_timeout inside the consistent read.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await?;
    let Some(candidate) = candidate(&mut *tx, id).await? else {
        return Ok(None);
    };
    let cut = cut(&mut *tx, false).await?;
    let capabilities = sqlx::query_as(
        "WITH inventory AS (
            SELECT snapshot_id, capability_id,
                   count(*) FILTER (WHERE record_class='entity') AS entities,
                   count(*) FILTER (WHERE record_class='relation') AS relations,
                   count(*) FILTER (WHERE record_class='tombstone') AS tombstones
            FROM world_catalog_records WHERE snapshot_id IN ($1,$2)
            GROUP BY snapshot_id, capability_id
         )
         SELECT caps.capability_id,
                concat_ws(' / ', active_review.coverage->caps.capability_id->>0,
                                 active_review.coverage->caps.capability_id->>1) AS active_coverage,
                concat_ws(' / ', candidate_review.coverage->caps.capability_id->>0,
                                 candidate_review.coverage->caps.capability_id->>1) AS candidate_coverage,
                COALESCE(ac.entities,0) AS active_entities,
                COALESCE(ac.relations,0) AS active_relations,
                COALESCE(ac.tombstones,0) AS active_tombstones,
                COALESCE(bc.entities,0) AS candidate_entities,
                COALESCE(bc.relations,0) AS candidate_relations,
                COALESCE(bc.tombstones,0) AS candidate_tombstones
         FROM unnest($3::text[]) AS caps(capability_id)
         JOIN world_catalog_candidates b ON b.snapshot_id=$1
         LEFT JOIN world_catalog_candidates a ON a.snapshot_id=$2
         LEFT JOIN world_catalog_review_coverage active_review
           ON (active_review.snapshot_id, active_review.artifact_sha256) = (a.snapshot_id,a.artifact_sha256)
         LEFT JOIN world_catalog_review_coverage candidate_review
           ON (candidate_review.snapshot_id, candidate_review.artifact_sha256) = (b.snapshot_id,b.artifact_sha256)
         LEFT JOIN inventory ac ON ac.snapshot_id=$2 AND ac.capability_id=caps.capability_id
         LEFT JOIN inventory bc ON bc.snapshot_id=$1 AND bc.capability_id=caps.capability_id
         ORDER BY caps.capability_id",
    )
    .bind(id)
    .bind(&cut.active)
    .bind(CAPABILITIES.as_slice())
    .fetch_all(&mut *tx)
    .await?;
    let mut changes: Vec<RecordChange> = sqlx::query_as(
        "SELECT record_class, record_key, a.capability_id AS active_capability,
                b.capability_id AS candidate_capability
         FROM (SELECT * FROM world_catalog_records WHERE snapshot_id=$2) a
         FULL JOIN (SELECT * FROM world_catalog_records WHERE snapshot_id=$1) b
           USING (record_class, record_key)
         WHERE a.record IS DISTINCT FROM b.record OR a.capability_id IS DISTINCT FROM b.capability_id
         ORDER BY record_class, record_key LIMIT $3",
    )
    .bind(id)
    .bind(&cut.active)
    .bind((RECORD_LIMIT + 1) as i64)
    .fetch_all(&mut *tx)
    .await?;
    let truncated = changes.len() > RECORD_LIMIT;
    changes.truncate(RECORD_LIMIT);
    let authorized = is_authorized(&mut *tx, &candidate.pin, &cut).await?;
    tx.commit().await?;
    Ok(Some(Review {
        candidate,
        cut,
        capabilities,
        changes,
        truncated,
        authorized,
    }))
}
