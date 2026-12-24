//! Public wiki projection of verified complete capabilities. This does not activate
//! maps or grant the independent Platform world_visibility approval.
use super::{Candidate, Error, Fence, Result, Source, push, review, verify};
use crate::Entity;
use oteryn_admin::audit::{self, AuditContext, Entry};
use serde_json::json;
use sqlx::{PgExecutor, PgPool, Postgres, QueryBuilder, Transaction};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

const KINDS: [(&str, &str); 8] = [
    ("item", "Item"),
    ("creature", "Creature"),
    ("npc", "NPC"),
    ("spell", "Spell"),
    ("quest", "Quest"),
    ("achievement", "Achievement"),
    ("creature_loot", "Loot"),
    ("town", "Town"),
];
fn label(value: Option<&serde_json::Value>, max: usize) -> bool {
    value
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control))
}
/// Minimum current wiki presentation, not a replacement native payload schema.
/// No unknown field, guessed display name, unit or relation formula is promoted.
fn presentation(capability: &str, data: &serde_json::Value) -> bool {
    let body = data
        .get("definition")
        .or_else(|| data.get("declaration"))
        .or_else(|| data.pointer("/bundle/spell"))
        .unwrap_or(data);
    let authoring = label(data.pointer("/authoring/profile/details/display_name"), 256);
    let plain = ["display_name", "name"]
        .iter()
        .any(|field| label(body.get(field), 256));
    let known = body
        .pointer("/semantics/presentation/state")
        .and_then(|v| v.as_str())
        == Some("KNOWN")
        && body
            .pointer("/semantics/presentation/value/name/state")
            .and_then(|v| v.as_str())
            == Some("KNOWN")
        && label(
            body.pointer("/semantics/presentation/value/name/value"),
            256,
        );
    let named = ["pl", "en"].iter().all(|lang| {
        let localized = body.get("names").and_then(|names| names.get(lang));
        authoring
            || known
            || match localized.and_then(|v| v.as_str()) {
                Some(_) => label(localized, 256),
                None => plain,
            }
    });
    named && (capability != "quest" || label(body.get("classification"), 80))
}
// PostgreSQL JSONB cannot represent NUL, including object keys. The immutable
// byte cache remains the authoritative artifact; withhold the whole capability.
fn jsonb_compatible(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => !s.contains('\0'),
        serde_json::Value::Array(a) => a.iter().all(jsonb_compatible),
        serde_json::Value::Object(o) => o
            .iter()
            .all(|(k, v)| !k.contains('\0') && jsonb_compatible(v)),
        _ => true,
    }
}
pub(super) struct WikiProjection {
    categories: Vec<String>,
    entities: Vec<(&'static str, String, serde_json::Value)>,
}
impl WikiProjection {
    /// No category can be shown, so selecting it creates no wiki version.
    pub(super) fn is_empty(&self) -> bool {
        self.categories.is_empty()
    }
}

impl Candidate {
    /// Trusted projection API for injected callers responsible for authorization.
    /// Configured refresh uses the staff-approved publication path below.
    pub async fn publish(&self, db: &PgPool) -> Result<()> {
        self.publish_if_current(db, None).await
    }

    pub(super) async fn wiki_projection(&self, db: &PgPool) -> Result<WikiProjection> {
        let mut categories = Vec::new();
        let mut entities = Vec::new();
        for (capability, kind) in KINDS {
            if self.require_complete(&[capability]).is_err() {
                continue;
            }
            let mut records = Vec::new();
            for entity in self.cached_entities(db, capability).await? {
                records.push((kind, entity.content_key, entity.data));
            }
            if capability == "creature_loot" {
                records.extend(
                    self.cached_loot_relations(db)
                        .await?
                        .into_iter()
                        .map(|(key, data)| ("Loot", key, data)),
                );
            }
            // Complete transport inventory does not supply a missing wiki field.
            // Refuse that category rather than inventing a name from its key.
            if records.iter().any(|(_, key, data)| {
                key.len() > 512 || !presentation(capability, data) || !jsonb_compatible(data)
            }) {
                continue;
            }
            categories.push(capability.to_owned());
            entities.extend(records);
        }
        Ok(WikiProjection {
            categories,
            entities,
        })
    }

    pub(super) async fn publish_if_current(
        &self,
        db: &PgPool,
        observed: Option<&review::Cut>,
    ) -> Result<()> {
        let projection = self.wiki_projection(db).await?;
        let mut tx = db.begin().await.map_err(|_| Error::Unavailable)?;
        // One publication lock orders switches, including unsupported replacements.
        let current_cut = review::cut(&mut *tx, true)
            .await
            .map_err(|_| Error::Unavailable)?;
        // A rollback pauses unreviewed publication. A reviewed refresh must
        // present the exact cut (including the rollback token) locked above.
        if current_cut.rollback_selected && observed.is_none() {
            return if current_cut.configured.as_deref() == Some(self.snapshot_id()) {
                Ok(())
            } else {
                Err(Error::ProvenanceConflict)
            };
        }
        let pin = review::Pin::from(self);
        let approval = if let Some(observed) = observed {
            if &current_cut != observed {
                if !current_cut.rollback_selected
                    && current_cut.active.as_deref() == Some(self.snapshot_id())
                    && current_cut.configured.as_deref() == Some(self.snapshot_id())
                {
                    // An equivalent authorized refresh already committed.
                    return Ok(());
                }
                return Err(Error::ProvenanceConflict);
            }
            let approval = review::approval(&mut *tx, &pin, observed)
                .await
                .map_err(|_| Error::Unavailable)?
                .ok_or(Error::ProvenanceConflict)?;
            self.pin_configured(&mut tx).await?;
            Some(approval)
        } else {
            if current_cut
                .configured
                .as_deref()
                .is_some_and(|id| id != self.snapshot_id())
            {
                return Err(Error::ProvenanceConflict);
            }
            None
        };
        let projected = self.switch(&mut tx, &projection).await?;
        if let Some(approval) = approval {
            audit::append(
                &mut tx,
                Entry {
                    context: AuditContext {
                        actor: Some(approval.actor),
                        request_id: Uuid::now_v7(),
                    },
                    action: "world.catalog.activated",
                    target: self.snapshot_id(),
                    before: json!(current_cut),
                    after: json!({"candidate": pin, "authorization_id": approval.id,
                                  "published": projected}),
                },
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        }
        tx.commit().await.map_err(|_| Error::Unavailable)
    }

    /// Select a snapshot that a deployment declared to run. Only a newer
    /// deployment sequence reaches this, so it may return to a retained snapshot
    /// that an earlier switch retired. The retired epoch fence stays. The caller
    /// holds the publication lock and no staff rollback is selected.
    pub(super) async fn activate_pushed(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        projection: &WikiProjection,
    ) -> Result<bool> {
        sqlx::query("DELETE FROM world_catalog_retired_snapshots WHERE snapshot_id=$1")
            .bind(self.snapshot_id())
            .execute(&mut **tx)
            .await
            .map_err(|_| Error::Unavailable)?;
        self.pin_configured(tx).await?;
        self.switch(tx, projection).await
    }

    async fn pin_configured(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        sqlx::query("INSERT INTO world_catalog_retired_snapshots(snapshot_id) SELECT configured_snapshot_id FROM world_catalog_publication WHERE singleton AND configured_snapshot_id<>$1 ON CONFLICT DO NOTHING")
            .bind(self.snapshot_id()).execute(&mut **tx).await.map_err(|_| Error::Unavailable)?;
        sqlx::query(
            "UPDATE world_catalog_publication SET configured_snapshot_id=$1 WHERE singleton",
        )
        .bind(self.snapshot_id())
        .execute(&mut **tx)
        .await
        .map_err(|_| Error::Unavailable)?;
        Ok(())
    }

    /// The one pointer switch, under the caller's publication lock. Returns
    /// whether any wiki category could be projected.
    async fn switch(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        projection: &WikiProjection,
    ) -> Result<bool> {
        let WikiProjection {
            categories,
            entities,
        } = projection;
        let epoch = &self.snapshot.authority_epoch;
        let retired: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM world_catalog_retired_epochs WHERE authority_epoch=$1)",
        )
        .bind(epoch)
        .fetch_one(&mut **tx)
        .await
        .map_err(|_| Error::Unavailable)?;
        if retired {
            return Err(Error::ProvenanceConflict);
        }
        let current: Option<String> = sqlx::query_scalar(
            "SELECT authority_epoch FROM world_catalog_publication WHERE singleton",
        )
        .fetch_one(&mut **tx)
        .await
        .map_err(|_| Error::Unavailable)?;
        if current.as_ref().is_some_and(|e| e != epoch) {
            sqlx::query("INSERT INTO world_catalog_retired_epochs(authority_epoch) VALUES($1) ON CONFLICT DO NOTHING")
                .bind(&current).execute(&mut **tx).await.map_err(|_| Error::Unavailable)?;
        }
        let replay: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM world_catalog_retired_snapshots WHERE snapshot_id=$1)",
        )
        .bind(self.snapshot_id())
        .fetch_one(&mut **tx)
        .await
        .map_err(|_| Error::Unavailable)?;
        if replay {
            return Err(Error::ProvenanceConflict);
        }
        sqlx::query("INSERT INTO world_catalog_retired_snapshots(snapshot_id) SELECT snapshot_id FROM world_catalog_publication WHERE singleton AND snapshot_id IS NOT NULL AND snapshot_id<>$1 ON CONFLICT DO NOTHING")
            .bind(self.snapshot_id()).execute(&mut **tx).await.map_err(|_| Error::Unavailable)?;
        sqlx::query("UPDATE world_catalog_publication SET authority_epoch=$1 WHERE singleton")
            .bind(epoch)
            .execute(&mut **tx)
            .await
            .map_err(|_| Error::Unavailable)?;
        if categories.is_empty() {
            sqlx::query("UPDATE world_catalog_publication SET snapshot_id=NULL,rollback_selected=false WHERE singleton")
                .execute(&mut **tx)
                .await
                .map_err(|_| Error::Unavailable)?;
        } else {
            let existing: Option<Uuid> = sqlx::query_scalar(
                "SELECT version_id FROM world_catalog_versions WHERE snapshot_id=$1",
            )
            .bind(self.snapshot_id())
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| Error::Unavailable)?;
            let version = existing.unwrap_or_else(Uuid::now_v7);
            if existing.is_none() {
                sqlx::query("INSERT INTO world_versions(id,source_commit,status,document_count) VALUES($1,$2,'ready',$3)")
                    .bind(version).bind(&self.snapshot.source_revision).bind(entities.len() as i64)
                    .execute(&mut **tx).await.map_err(|_| Error::Unavailable)?;
                sqlx::query("INSERT INTO world_catalog_versions(snapshot_id,version_id,capabilities) VALUES($1,$2,$3)")
                    .bind(self.snapshot_id()).bind(version).bind(categories)
                    .execute(&mut **tx).await.map_err(|_| Error::Unavailable)?;
            }
            // Rebuild the derived presentation cache idempotently; no hand edits survive refresh.
            sqlx::query("DELETE FROM world_entities WHERE version_id=$1")
                .bind(version)
                .execute(&mut **tx)
                .await
                .map_err(|_| Error::Unavailable)?;
            for chunk in entities.chunks(500) {
                let mut query = QueryBuilder::<Postgres>::new(
                    "INSERT INTO world_entities(version_id,kind,key,data,publishable) ",
                );
                query.push_values(chunk, |mut row, (kind, key, data)| {
                    row.push_bind(version)
                        .push_bind(kind)
                        .push_bind(key)
                        .push_bind(data)
                        .push_bind(true);
                });
                query
                    .build()
                    .execute(&mut **tx)
                    .await
                    .map_err(|_| Error::Unavailable)?;
            }
            sqlx::query("UPDATE world_catalog_publication SET snapshot_id=$1,rollback_selected=false WHERE singleton")
                .bind(self.snapshot_id())
                .execute(&mut **tx)
                .await
                .map_err(|_| Error::Unavailable)?;
        }
        Ok(!categories.is_empty())
    }
}

#[derive(sqlx::FromRow)]
struct RetainedSnapshot {
    artifact: Vec<u8>,
    artifact_sha256: String,
    source_revision: String,
    authority_epoch: String,
    ruleset_id: String,
    content_profile_id: String,
    capabilities: Vec<String>,
}

#[derive(PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct RollbackTarget {
    pub snapshot_id: String,
    pub restores_configured: bool,
    pub rollback_token: Option<Uuid>,
}

impl RollbackTarget {
    pub fn form_token(&self) -> String {
        self.rollback_token
            .map_or_else(|| "absent".into(), |token| token.to_string())
    }
}

/// Source-bound public reader. A missing/invalid configuration never falls back
/// to another revision or to the legacy world pointer.
#[derive(Debug, Clone)]
pub struct CatalogStore {
    pool: PgPool,
    source: Option<Source>,
    unconfigured: bool,
    ready: Arc<AtomicBool>,
    /// Set when the running servers publish: the primary publisher's scope is
    /// then the source fence, and there is no refresh readiness to wait for.
    pushed: Option<push::Scope>,
}
impl CatalogStore {
    pub fn new(pool: PgPool, source: Option<Source>) -> Self {
        Self {
            pool,
            unconfigured: source.is_none(),
            source,
            ready: Arc::new(AtomicBool::new(true)),
            pushed: None,
        }
    }
    pub fn with_readiness(mut self, ready: Arc<AtomicBool>) -> Self {
        self.ready = ready;
        self
    }
    pub fn configured(pool: PgPool, ready: Arc<AtomicBool>) -> Self {
        // An invalid push configuration already refused startup.
        let pushed = push::Settings::configured()
            .ok()
            .flatten()
            .map(|settings| settings.primary_scope().clone());
        let source = Source::configured();
        Self {
            pool,
            unconfigured: pushed.is_none() && matches!(source, Ok(None)),
            source: source.ok().flatten(),
            ready,
            pushed,
        }
    }
    #[cfg(test)]
    pub(super) fn published_by_push(pool: PgPool, scope: push::Scope) -> Self {
        Self {
            unconfigured: false,
            pushed: Some(scope),
            ..Self::new(pool, None)
        }
    }
    pub(crate) async fn rollback_target<'e>(
        db: impl PgExecutor<'e>,
        source: &Source,
        version: Uuid,
    ) -> Result<Option<RollbackTarget>> {
        sqlx::query_as(
            "SELECT c.snapshot_id, c.snapshot_id=pinned.snapshot_id AS restores_configured,
                    p.rollback_token FROM world_catalog_versions v
             JOIN world_versions w ON w.id=v.version_id
             JOIN world_catalog_candidates c USING(snapshot_id)
             JOIN world_catalog_publication p ON p.singleton
             JOIN world_catalog_candidates pinned
               ON pinned.snapshot_id=COALESCE(p.configured_snapshot_id,p.snapshot_id)
             WHERE pinned.snapshot_id=$1 AND pinned.artifact_sha256=$2 AND pinned.source_revision=$3
               AND pinned.authority_epoch=$4 AND pinned.ruleset_id=$5 AND pinned.content_profile_id=$6
               AND v.version_id=$7 AND w.status='ready' AND p.snapshot_id IS NOT NULL
               AND (c.snapshot_id<>p.snapshot_id OR (p.rollback_selected AND c.snapshot_id=pinned.snapshot_id))
               AND (p.rollback_selected OR p.snapshot_id=pinned.snapshot_id)
               AND c.authority_epoch=p.authority_epoch
               AND (c.authority_epoch,c.ruleset_id,c.content_profile_id)
                   = (pinned.authority_epoch,pinned.ruleset_id,pinned.content_profile_id)
               AND NOT EXISTS (SELECT 1 FROM world_catalog_retired_epochs r
                               WHERE r.authority_epoch=c.authority_epoch)",
        )
        .bind(&source.fence.snapshot_id)
        .bind(&source.expected_sha256)
        .bind(&source.fence.source_revision)
        .bind(&source.fence.authority_epoch)
        .bind(&source.fence.ruleset_id)
        .bind(&source.fence.content_profile_id)
        .bind(version)
        .fetch_optional(db)
        .await
        .map_err(|_| Error::Unavailable)
    }

    /// Reapply the current verifier and Wiki eligibility to retained immutable
    /// bytes before taking the publication lock.
    pub(crate) async fn validate_retained(db: &PgPool, snapshot_id: &str) -> Result<()> {
        let stored: RetainedSnapshot = sqlx::query_as(
            "SELECT c.artifact,c.artifact_sha256,c.source_revision,c.authority_epoch,
                    c.ruleset_id,c.content_profile_id,v.capabilities
             FROM world_catalog_candidates c JOIN world_catalog_versions v USING(snapshot_id)
             WHERE c.snapshot_id=$1",
        )
        .bind(snapshot_id)
        .fetch_optional(db)
        .await
        .map_err(|_| Error::Unavailable)?
        .ok_or(Error::ProvenanceConflict)?;
        let fence = Fence {
            source_revision: stored.source_revision,
            authority_epoch: stored.authority_epoch,
            ruleset_id: stored.ruleset_id,
            content_profile_id: stored.content_profile_id,
            snapshot_id: snapshot_id.to_owned(),
        };
        let candidate = tokio::task::spawn_blocking(move || {
            verify(
                &stored.artifact,
                format!("{}\n", stored.artifact_sha256).as_bytes(),
                &fence,
            )
        })
        .await
        .map_err(|_| Error::Unavailable)??;
        let projection = candidate.wiki_projection(db).await?;
        if stored
            .capabilities
            .iter()
            .any(|cap| !projection.categories.contains(cap))
        {
            return Err(Error::UnsupportedCapability);
        }
        Ok(())
    }

    async fn selection(&self) -> Result<Option<(Uuid, Vec<String>)>> {
        if let Some(scope) = &self.pushed {
            return sqlx::query_as(
                "SELECT v.version_id,v.capabilities FROM world_catalog_publication p
                 JOIN world_catalog_versions v USING(snapshot_id)
                 JOIN world_catalog_candidates c USING(snapshot_id)
                 JOIN world_catalog_candidates pinned
                   ON pinned.snapshot_id=COALESCE(p.configured_snapshot_id,p.snapshot_id)
                 WHERE p.singleton
                   AND (p.authority_epoch IS NULL OR p.authority_epoch=c.authority_epoch)
                   AND (p.rollback_selected OR p.snapshot_id=pinned.snapshot_id)
                   AND (c.authority_epoch,c.ruleset_id,c.content_profile_id)
                       = (pinned.authority_epoch,pinned.ruleset_id,pinned.content_profile_id)
                   AND pinned.authority_epoch=$1 AND pinned.ruleset_id=$2
                   AND pinned.content_profile_id=$3",
            )
            .bind(&scope.authority_epoch)
            .bind(&scope.ruleset_id)
            .bind(&scope.content_profile_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|_| Error::Unavailable);
        }
        if !self.ready.load(Ordering::Acquire) {
            return Err(Error::Unavailable);
        }
        let source = self.source.as_ref().ok_or(Error::Unavailable)?;
        sqlx::query_as(
            "SELECT v.version_id,v.capabilities FROM world_catalog_publication p
             JOIN world_catalog_versions v USING(snapshot_id)
             JOIN world_catalog_candidates c USING(snapshot_id)
             JOIN world_catalog_candidates pinned
               ON pinned.snapshot_id=COALESCE(p.configured_snapshot_id,p.snapshot_id)
             WHERE p.singleton
               AND (p.authority_epoch IS NULL OR p.authority_epoch=c.authority_epoch)
               AND (p.rollback_selected OR p.snapshot_id=pinned.snapshot_id)
               AND (c.authority_epoch,c.ruleset_id,c.content_profile_id)
                   = (pinned.authority_epoch,pinned.ruleset_id,pinned.content_profile_id)
               AND pinned.snapshot_id=$1 AND pinned.artifact_sha256=$2 AND pinned.source_revision=$3
               AND pinned.authority_epoch=$4 AND pinned.ruleset_id=$5 AND pinned.content_profile_id=$6",
        )
        .bind(&source.fence.snapshot_id)
        .bind(&source.expected_sha256)
        .bind(&source.fence.source_revision)
        .bind(&source.fence.authority_epoch)
        .bind(&source.fence.ruleset_id)
        .bind(&source.fence.content_profile_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| Error::Unavailable)
    }
    pub fn unconfigured(&self) -> bool {
        self.unconfigured
    }

    pub async fn active_version_id(&self) -> Result<Option<Uuid>> {
        Ok(self.selection().await?.map(|s| s.0))
    }
    /// Capabilities and the selected version from one catalogue read.
    pub async fn active_kinds(&self) -> Result<Option<(Uuid, Vec<&'static str>)>> {
        Ok(self.selection().await?.map(|(version, caps)| {
            let kinds = KINDS
                .iter()
                .filter_map(|(cap, kind)| caps.iter().any(|c| c == cap).then_some(*kind))
                .collect();
            (version, kinds)
        }))
    }

    pub async fn available(&self, kind: &str) -> Result<bool> {
        let (_, caps) = self.selection().await?.ok_or(Error::Unavailable)?;
        Ok(KINDS
            .iter()
            .any(|(cap, k)| *k == kind && caps.iter().any(|c| c == cap)))
    }
    async fn selected_kind(&self, kind: &str) -> Result<Uuid> {
        let (version, caps) = self.selection().await?.ok_or(Error::Unavailable)?;
        if !KINDS
            .iter()
            .any(|(cap, k)| *k == kind && caps.iter().any(|c| c == cap))
        {
            return Err(Error::UnsupportedCapability);
        }
        Ok(version)
    }
    pub async fn list_by_kind(
        &self,
        kind: &str,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<Entity>> {
        if !(1..=1000).contains(&limit) {
            return Err(Error::InvalidInput);
        }
        let version = self.selected_kind(kind).await?;
        let rows = sqlx::query_as("SELECT e.version_id,e.kind,e.key,e.data FROM world_entities e JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed JOIN world_catalog_versions cv ON cv.version_id=e.version_id JOIN world_catalog_publication p ON p.snapshot_id=cv.snapshot_id WHERE p.singleton AND e.version_id=$1 AND e.kind=$2 AND e.publishable AND ($3::text IS NULL OR e.key COLLATE \"C\">$3) ORDER BY e.key COLLATE \"C\" LIMIT $4")
            .bind(version).bind(kind).bind(after).bind(i64::from(limit)).fetch_all(&self.pool).await.map_err(|_|Error::Unavailable)?;
        if self.active_version_id().await? != Some(version) {
            return Err(Error::Unavailable);
        }
        Ok(rows)
    }
    /// Resolve a batch of keys through the same public selection as entity details.
    pub async fn visible_keys(&self, kind: &str, keys: &[&str]) -> Result<Vec<String>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let version = self.selected_kind(kind).await?;
        let keys = sqlx::query_scalar(
            "SELECT e.key FROM world_entities e
             JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed
             JOIN world_catalog_versions cv ON cv.version_id=e.version_id
             JOIN world_catalog_publication p ON p.snapshot_id=cv.snapshot_id
             WHERE p.singleton AND e.version_id=$1 AND e.kind=$2
               AND e.publishable AND e.key=ANY($3)",
        )
        .bind(version)
        .bind(kind)
        .bind(keys)
        .fetch_all(&self.pool)
        .await
        .map_err(|_| Error::Unavailable)?;
        if self.active_version_id().await? != Some(version) {
            return Err(Error::Unavailable);
        }
        Ok(keys)
    }

    pub async fn get_entity(&self, kind: &str, key: &str) -> Result<Option<Entity>> {
        Ok(self.get_entities(kind, &[key]).await?.pop())
    }

    pub async fn get_entities(&self, kind: &str, keys: &[&str]) -> Result<Vec<Entity>> {
        let version = self.selected_kind(kind).await?;
        let entities = sqlx::query_as("SELECT e.version_id,e.kind,e.key,e.data FROM world_entities e JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed JOIN world_catalog_versions cv ON cv.version_id=e.version_id JOIN world_catalog_publication p ON p.snapshot_id=cv.snapshot_id WHERE p.singleton AND e.version_id=$1 AND e.kind=$2 AND e.key=ANY($3) AND e.publishable")
            .bind(version).bind(kind).bind(keys).fetch_all(&self.pool).await.map_err(|_|Error::Unavailable)?;
        if self.active_version_id().await? != Some(version) {
            return Err(Error::Unavailable);
        }
        Ok(entities)
    }
}
