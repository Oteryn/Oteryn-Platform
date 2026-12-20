use std::path::Path;

use sqlx::{PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use crate::{
    Entity, ImportConfig, ImportIssue, ImportMapping, ImportReport, VersionStatus, WorldError,
    WorldOptions,
    import::{self, Document},
    types::validate_label,
};

/// Trusted service API for world data. Callers authorize import, rollback and
/// visibility management; public readers use only the allow-listed methods here.
#[derive(Debug, Clone)]
pub struct WorldStore {
    pool: PgPool,
    options: WorldOptions,
}

#[derive(sqlx::FromRow)]
struct SnapshotRow {
    version_id: Uuid,
    kind: Option<String>,
    key: Option<String>,
    data: Option<serde_json::Value>,
    vetoed: bool,
}

#[derive(Debug)]
pub struct NpcMarkerSnapshot {
    pub version_id: Uuid,
    pub public_entities: Vec<Entity>,
    /// Server-side veto data. An active placement includes its declaration so
    /// older Atlas manifests without placement keys can match the same cell.
    pub placement_vetoes: Vec<(String, Option<serde_json::Value>)>,
}

impl WorldStore {
    pub fn new(pool: PgPool, options: WorldOptions) -> Self {
        Self { pool, options }
    }

    fn check_enabled(&self) -> Result<(), WorldError> {
        if self.options.enabled {
            Ok(())
        } else {
            Err(WorldError::Disabled)
        }
    }

    /// Imports a caller-provided immutable local checkout. The caller is responsible
    /// for verifying that its bytes belong to the full supplied commit hash.
    /// Every JSON file under content must have exactly one configured mapping.
    pub async fn import_directory(
        &self,
        root: impl AsRef<Path>,
        source_commit: &str,
        mappings: Vec<ImportMapping>,
    ) -> Result<ImportReport, WorldError> {
        self.import_configured_directory(
            root,
            source_commit,
            ImportConfig {
                mappings,
                ..ImportConfig::default()
            },
        )
        .await
    }

    /// Imports using explicit schema URI aliases and exact file exclusions.
    /// Excluded files are outside the configured data surface and never stored.
    pub async fn import_configured_directory(
        &self,
        root: impl AsRef<Path>,
        source_commit: &str,
        config: ImportConfig,
    ) -> Result<ImportReport, WorldError> {
        self.check_enabled()?;
        validate_source_commit(source_commit)?;
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO world_versions (id, source_commit) VALUES ($1, $2)")
            .bind(id)
            .bind(source_commit)
            .execute(&self.pool)
            .await?;
        let root = root.as_ref().to_owned();
        let documents = match tokio::task::spawn_blocking(move || {
            import::validate_config(root, config)
        })
        .await
        {
            Ok(Ok(documents)) => documents,
            Ok(Err(issues)) => {
                self.record_failure(id, &issues).await?;
                return Err(WorldError::ImportFailed {
                    version_id: id,
                    issues,
                });
            }
            Err(error) => {
                self.record_failure(
                    id,
                    &[ImportIssue {
                        file: String::new(),
                        pointer: String::new(),
                        message: "validation task failed".into(),
                    }],
                )
                .await?;
                return Err(error.into());
            }
        };
        let count = documents.len() as i64;
        if let Err(error) = self.publish(id, documents).await {
            self.record_failure(
                id,
                &[ImportIssue {
                    file: String::new(),
                    pointer: String::new(),
                    message: "database publication failed; transaction rolled back".into(),
                }],
            )
            .await?;
            return Err(error);
        }
        Ok(ImportReport {
            version_id: id,
            source_commit: source_commit.into(),
            status: VersionStatus::Ready,
            document_count: count,
            errors: Vec::new(),
        })
    }

    async fn record_failure(&self, id: Uuid, issues: &[ImportIssue]) -> Result<(), WorldError> {
        sqlx::query("UPDATE world_versions SET status = 'failed', errors = $2, updated_at = now() WHERE id = $1 AND status = 'importing'")
            .bind(id).bind(sqlx::types::Json(issues)).execute(&self.pool).await?;
        Ok(())
    }

    async fn publish(&self, id: Uuid, documents: Vec<Document>) -> Result<(), WorldError> {
        let mut tx = self.pool.begin().await?;
        // Acquire the singleton lock before reading its predecessor. Import and
        // rollback share this lock, including when no active version exists yet.
        let (previous, _) = lock_active(&mut tx).await?;
        Self::write_publication(&mut tx, id, previous, &documents).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Ensures an initial catalog and its explicit visibility grants together.
    /// The trusted caller supplies immutable validated source bytes. An active
    /// catalog from a different revision is never replaced.
    pub async fn ensure_directory_with_visibility(
        &self,
        root: impl AsRef<Path>,
        source_commit: &str,
        mappings: Vec<ImportMapping>,
        allowed: &[(&str, &str)],
    ) -> Result<Uuid, WorldError> {
        self.check_enabled()?;
        validate_source_commit(source_commit)?;
        let root = root.as_ref().to_owned();
        let id = Uuid::now_v7();
        let documents = tokio::task::spawn_blocking(move || {
            import::validate_config(
                root,
                ImportConfig {
                    mappings,
                    ..ImportConfig::default()
                },
            )
        })
        .await?
        .map_err(|issues| WorldError::ImportFailed {
            version_id: id,
            issues,
        })?;

        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let (active, _) = lock_active(&mut tx).await?;
        let version = if let Some(active) = active {
            let revision: String =
                sqlx::query_scalar("SELECT source_commit FROM world_versions WHERE id = $1")
                    .bind(active)
                    .fetch_one(&mut *tx)
                    .await?;
            if revision != source_commit {
                return Err(WorldError::InvalidInput(
                    "another world catalog is active".into(),
                ));
            }
            active
        } else {
            sqlx::query("INSERT INTO world_versions (id, source_commit) VALUES ($1, $2)")
                .bind(id)
                .bind(source_commit)
                .execute(&mut *tx)
                .await?;
            Self::write_publication(&mut tx, id, None, &documents).await?;
            id
        };
        for &(kind, key) in allowed {
            let kind = crate::canonical_kind(kind);
            validate_label(kind, "kind")?;
            validate_label(key, "key")?;
            let valid: bool = sqlx::query_scalar(
                "WITH entity AS (
                    SELECT kind, key FROM world_entities
                    WHERE version_id = $1 AND kind = $2 AND key = $3 AND publishable
                 ), granted AS (
                    INSERT INTO world_visibility (kind, key, allowed)
                    SELECT kind, key, true FROM entity
                    ON CONFLICT (kind, key) DO UPDATE SET allowed = true, updated_at = now()
                    WHERE NOT world_visibility.allowed
                 )
                 SELECT EXISTS (SELECT 1 FROM entity)",
            )
            .bind(version)
            .bind(kind)
            .bind(key)
            .fetch_one(&mut *tx)
            .await?;
            if !valid {
                return Err(WorldError::InvalidInput(
                    "visibility grant has no publishable entity".into(),
                ));
            }
        }
        tx.commit().await?;
        Ok(version)
    }

    async fn write_publication(
        tx: &mut Transaction<'_, Postgres>,
        id: Uuid,
        previous: Option<Uuid>,
        documents: &[Document],
    ) -> Result<(), WorldError> {
        Self::write_ready(tx, id, documents).await?;
        switch_active(tx, id, previous).await?;
        Ok(())
    }

    pub(crate) async fn record_staff_import_failure(
        pool: &PgPool,
        id: Uuid,
        source_commit: &str,
        issues: &[ImportIssue],
    ) -> Result<(), WorldError> {
        sqlx::query(
            "INSERT INTO world_versions (id, source_commit, status, errors)
             VALUES ($1, $2, 'failed', $3) ON CONFLICT (id) DO NOTHING",
        )
        .bind(id)
        .bind(source_commit)
        .bind(sqlx::types::Json(issues))
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Write a ready version inside the staff caller's authorized audit transaction.
    pub(crate) async fn stage_directory(
        tx: &mut Transaction<'_, Postgres>,
        id: Uuid,
        source_commit: &str,
        documents: &[Document],
    ) -> Result<ImportReport, WorldError> {
        validate_source_commit(source_commit)?;
        sqlx::query("INSERT INTO world_versions (id, source_commit) VALUES ($1, $2)")
            .bind(id)
            .bind(source_commit)
            .execute(&mut **tx)
            .await?;
        Self::write_ready(tx, id, documents).await?;
        Ok(ImportReport {
            version_id: id,
            source_commit: source_commit.into(),
            status: VersionStatus::Ready,
            document_count: documents.len() as i64,
            errors: Vec::new(),
        })
    }

    async fn write_ready(
        tx: &mut Transaction<'_, Postgres>,
        id: Uuid,
        documents: &[Document],
    ) -> Result<(), WorldError> {
        for batch in documents.chunks(500) {
            let mut query = QueryBuilder::new(
                "INSERT INTO world_entities (version_id, kind, key, data, publishable) ",
            );
            query.push_values(batch, |mut row, document| {
                row.push_bind(id)
                    .push_bind(&document.kind)
                    .push_bind(&document.key)
                    .push_bind(&document.data)
                    .push_bind(document.publishable);
            });
            query.build().execute(&mut **tx).await?;
        }
        sqlx::query("UPDATE world_versions SET status = 'ready', document_count = $2, updated_at = now() WHERE id = $1")
            .bind(id).bind(documents.len() as i64).execute(&mut **tx).await?;
        Ok(())
    }

    /// Swaps active and previous versions under the publication lock. Documents
    /// are never deleted by a switch, a failed import or a rollback.
    pub async fn rollback(&self) -> Result<Uuid, WorldError> {
        self.check_enabled()?;
        let mut tx = self.pool.begin().await?;
        let (active, previous) = lock_active(&mut tx).await?;
        let previous = previous.ok_or(WorldError::NoPreviousVersion)?;
        switch_active(&mut tx, previous, active).await?;
        tx.commit().await?;
        Ok(previous)
    }

    pub async fn active_version_id(&self) -> Result<Option<Uuid>, WorldError> {
        self.check_enabled()?;
        Ok(
            sqlx::query_scalar("SELECT version_id FROM world_active_version WHERE singleton")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Diagnostic API for trusted import/admin callers; no entity data is returned.
    pub async fn import_report(&self, id: Uuid) -> Result<Option<ImportReport>, WorldError> {
        self.import_report_on(&self.pool, id).await
    }

    /// Read provenance on the same connection as a downstream publication.
    pub async fn import_report_on<'e>(
        &self,
        executor: impl sqlx::PgExecutor<'e>,
        id: Uuid,
    ) -> Result<Option<ImportReport>, WorldError> {
        self.check_enabled()?;
        let row: Option<(String, String, i64, sqlx::types::Json<Vec<ImportIssue>>)> = sqlx::query_as(
            "SELECT source_commit, status, document_count, errors FROM world_versions WHERE id = $1"
        ).bind(id).fetch_optional(executor).await?;
        row.map(|(source_commit, status, document_count, errors)| {
            let status = match status.as_str() {
                "importing" => VersionStatus::Importing,
                "ready" => VersionStatus::Ready,
                "failed" => VersionStatus::Failed,
                _ => {
                    return Err(WorldError::InvalidInput(
                        "unknown stored import status".into(),
                    ));
                }
            };
            Ok(ImportReport {
                version_id: id,
                source_commit,
                status,
                document_count,
                errors: errors.0,
            })
        })
        .transpose()
    }

    pub async fn allow(&self, kind: &str, key: &str) -> Result<(), WorldError> {
        self.set_visibility(kind, key, true).await
    }

    pub async fn deny(&self, kind: &str, key: &str) -> Result<(), WorldError> {
        self.set_visibility(kind, key, false).await
    }

    async fn set_visibility(&self, kind: &str, key: &str, allowed: bool) -> Result<(), WorldError> {
        self.check_enabled()?;
        let kind = crate::canonical_kind(kind);
        validate_label(kind, "kind")?;
        validate_label(key, "key")?;
        sqlx::query("INSERT INTO world_visibility (kind, key, allowed) VALUES ($1, $2, $3) ON CONFLICT (kind, key) DO UPDATE SET allowed = EXCLUDED.allowed, updated_at = now()")
            .bind(kind).bind(key).bind(allowed).execute(&self.pool).await?;
        Ok(())
    }

    /// Hidden, missing and inactive entities all return None. Each read joins
    /// the active pointer and allow-list in the same database statement.
    pub async fn get_entity(&self, kind: &str, key: &str) -> Result<Option<Entity>, WorldError> {
        self.get_entity_using(&self.pool, kind, key).await
    }

    /// Resolve visible data on the caller's already-budgeted connection.
    pub async fn get_entity_using<'e>(
        &self,
        executor: impl sqlx::PgExecutor<'e>,
        kind: &str,
        key: &str,
    ) -> Result<Option<Entity>, WorldError> {
        validate_label(key, "key")?;
        Ok(self.get_entities_using(executor, kind, &[key]).await?.pop())
    }

    /// Resolve a batch using the same pointer and visibility check as a detail read.
    pub async fn get_entities(&self, kind: &str, keys: &[&str]) -> Result<Vec<Entity>, WorldError> {
        self.get_entities_using(&self.pool, kind, keys).await
    }

    async fn get_entities_using<'e>(
        &self,
        executor: impl sqlx::PgExecutor<'e>,
        kind: &str,
        keys: &[&str],
    ) -> Result<Vec<Entity>, WorldError> {
        self.check_enabled()?;
        let kind = crate::canonical_kind(kind);
        validate_label(kind, "kind")?;
        Ok(sqlx::query_as(
            "SELECT e.version_id, e.kind, e.key, e.data FROM world_entities e
             JOIN world_active_version a ON a.version_id = e.version_id
             JOIN world_visibility v ON v.kind = e.kind AND v.key = e.key AND v.allowed
             WHERE e.kind = $1 AND e.key = ANY($2) AND e.publishable",
        )
        .bind(kind)
        .bind(keys)
        .fetch_all(executor)
        .await?)
    }

    /// Check every requested identity against one active pointer and allow-list snapshot.
    pub async fn all_entities_visible(&self, sources: &[(&str, &str)]) -> Result<bool, WorldError> {
        self.all_entities_visible_using(&self.pool, sources).await
    }

    /// Use the caller's connection for the same single-snapshot check.
    pub async fn all_entities_visible_using<'e>(
        &self,
        executor: impl sqlx::PgExecutor<'e>,
        sources: &[(&str, &str)],
    ) -> Result<bool, WorldError> {
        self.check_enabled()?;
        let mut kinds = Vec::with_capacity(sources.len());
        let mut keys = Vec::with_capacity(sources.len());
        for &(kind, key) in sources {
            let kind = crate::canonical_kind(kind);
            validate_label(kind, "kind")?;
            validate_label(key, "key")?;
            kinds.push(kind);
            keys.push(key);
        }
        Ok(sqlx::query_scalar(
            "SELECT count(*) = cardinality($1::text[])
             FROM unnest($1::text[], $2::text[]) AS source(kind, key)
             JOIN world_active_version a ON a.singleton
             JOIN world_entities e ON e.version_id = a.version_id
                AND e.kind = source.kind AND e.key = source.key AND e.publishable
             JOIN world_visibility v ON v.kind = e.kind AND v.key = e.key AND v.allowed",
        )
        .bind(kinds)
        .bind(keys)
        .fetch_one(executor)
        .await?)
    }

    /// Validate on the caller's mutation transaction. Share locks retain the
    /// active publication pointer and allow-list decision through commit.
    pub async fn get_entity_locked(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        kind: &str,
        key: &str,
    ) -> Result<Option<Entity>, WorldError> {
        self.check_enabled()?;
        let kind = crate::canonical_kind(kind);
        validate_label(kind, "kind")?;
        validate_label(key, "key")?;
        Ok(sqlx::query_as(
            "SELECT e.version_id,e.kind,e.key,e.data FROM world_entities e
             JOIN world_active_version a ON a.version_id=e.version_id
             JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed
             WHERE e.kind=$1 AND e.key=$2 AND e.publishable FOR SHARE OF a,v,e",
        )
        .bind(kind)
        .bind(key)
        .fetch_optional(&mut **tx)
        .await?)
    }

    /// Check a target in the same ready, approved publication used by public snapshots.
    pub async fn public_snapshot_contains(
        &self,
        kind: &str,
        key: &str,
    ) -> Result<bool, WorldError> {
        self.check_enabled()?;
        let kind = crate::canonical_kind(kind);
        validate_label(kind, "kind")?;
        validate_label(key, "key")?;
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM world_active_version a
                JOIN world_versions w ON w.id=a.version_id AND w.status='ready'
                JOIN world_entities e ON e.version_id=w.id
                JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed
                WHERE a.singleton AND e.kind=$1 AND e.key=$2 AND e.publishable
            )",
        )
        .bind(kind)
        .bind(key)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Read several approved families from one active version and visibility cut.
    pub async fn public_snapshot(
        &self,
        kinds: &[&str],
    ) -> Result<Option<(Uuid, Vec<Entity>)>, WorldError> {
        self.snapshot(kinds, None)
            .await
            .map(|snapshot| snapshot.map(|s| (s.version_id, s.public_entities)))
    }

    /// Read approved NPC data and release-placement vetoes in a single publication cut.
    pub async fn npc_marker_snapshot(
        &self,
        release_keys: &[&str],
    ) -> Result<Option<NpcMarkerSnapshot>, WorldError> {
        self.snapshot(&["npc-placements", "NPC"], Some(release_keys))
            .await
    }

    async fn snapshot(
        &self,
        kinds: &[&str],
        release_keys: Option<&[&str]>,
    ) -> Result<Option<NpcMarkerSnapshot>, WorldError> {
        self.check_enabled()?;
        let kinds: Vec<_> = kinds.iter().map(|k| crate::canonical_kind(k)).collect();
        let rows: Vec<SnapshotRow> = sqlx::query_as(
            "SELECT a.version_id,e.kind,e.key,e.data,COALESCE(e.vetoed,false) AS vetoed
                 FROM world_active_version a
                 JOIN world_versions version ON version.id=a.version_id AND version.status='ready'
                 LEFT JOIN LATERAL (
                   SELECT w.kind,w.key,w.data,false AS vetoed FROM world_entities w
                   JOIN world_visibility v ON v.kind=w.kind AND v.key=w.key AND v.allowed
                   WHERE w.version_id=a.version_id AND w.kind=ANY($1) AND w.publishable
                   UNION ALL
                   SELECT w.kind,w.key,w.data,true FROM world_entities w
                   LEFT JOIN world_visibility v ON v.kind=w.kind AND v.key=w.key
                   WHERE $2::text[] IS NOT NULL AND w.version_id=a.version_id
                     AND w.kind='npc-placements' AND (NOT w.publishable OR NOT v.allowed)
                   UNION ALL
                   SELECT v.kind,v.key,NULL,true FROM world_visibility v
                   WHERE v.kind='npc-placements' AND NOT v.allowed AND v.key=ANY($2)
                     AND NOT EXISTS (SELECT 1 FROM world_entities w
                       WHERE w.version_id=a.version_id AND w.kind=v.kind AND w.key=v.key)
                   LIMIT 200001
                 ) e ON TRUE
                 WHERE a.singleton",
        )
        .bind(kinds)
        .bind(release_keys)
        .fetch_all(&self.pool)
        .await?;
        if rows.len() > 200_000 {
            return Err(WorldError::InvalidInput(
                "world projection exceeds the read limit".into(),
            ));
        }
        let Some(version_id) = rows.first().map(|row| row.version_id) else {
            return Ok(None);
        };
        let mut snapshot = NpcMarkerSnapshot {
            version_id,
            public_entities: Vec::new(),
            placement_vetoes: Vec::new(),
        };
        for row in rows {
            if row.vetoed {
                if let Some(key) = row.key {
                    snapshot.placement_vetoes.push((key, row.data));
                }
            } else if let (Some(kind), Some(key), Some(data)) = (row.kind, row.key, row.data) {
                snapshot.public_entities.push(Entity {
                    version_id,
                    kind,
                    key,
                    data,
                });
            }
        }
        Ok(Some(snapshot))
    }

    /// Keyset pagination, ordered by bytewise key. Limits must be 1..=1000.
    pub async fn list_by_kind(
        &self,
        kind: &str,
        after_key: Option<&str>,
        limit: u32,
    ) -> Result<Vec<Entity>, WorldError> {
        self.check_enabled()?;
        let kind = crate::canonical_kind(kind);
        validate_label(kind, "kind")?;
        if let Some(key) = after_key {
            validate_label(key, "after_key")?;
        }
        if !(1..=1000).contains(&limit) {
            return Err(WorldError::InvalidInput(
                "limit must be between 1 and 1000".into(),
            ));
        }
        Ok(sqlx::query_as(
            "SELECT e.version_id, e.kind, e.key, e.data FROM world_entities e
             JOIN world_active_version a ON a.version_id = e.version_id
             JOIN world_visibility v ON v.kind = e.kind AND v.key = e.key AND v.allowed
             WHERE e.kind = $1 AND e.publishable AND ($2::text IS NULL OR e.key COLLATE \"C\" > $2)
             ORDER BY e.key COLLATE \"C\" LIMIT $3",
        )
        .bind(kind)
        .bind(after_key)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?)
    }
}

fn validate_source_commit(source_commit: &str) -> Result<(), WorldError> {
    if matches!(source_commit.len(), 40 | 64)
        && source_commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(WorldError::InvalidInput(
            "a full lowercase hexadecimal commit hash is required".into(),
        ))
    }
}

async fn lock_active(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<(Option<Uuid>, Option<Uuid>), sqlx::Error> {
    sqlx::query_as("SELECT version_id, previous_version_id FROM world_active_version WHERE singleton FOR UPDATE")
        .fetch_one(&mut **tx).await
}

/// The caller holds the active-pointer row lock. Puzzle publication takes a
/// share lock on that same row before inserting its immutable definition.
/// Check against the destination so older rows still pin their world even
/// when it is no longer active. Read the UTC cutoff once, after the lock wait.
/// The admin form uses updated_at as its revision, including when a previous version becomes active again.
pub(crate) async fn switch_active(
    tx: &mut Transaction<'_, Postgres>,
    version: Uuid,
    active: Option<Uuid>,
) -> Result<(), WorldError> {
    let result = sqlx::query(
        "UPDATE world_active_version
         SET version_id=$1, previous_version_id=$2,
             updated_at=GREATEST(clock_timestamp(), updated_at + interval '1 microsecond')
         WHERE singleton AND NOT EXISTS (
            SELECT 1 FROM puzzles_daily
            WHERE day >= (SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date)
              AND world_version<>$1
         )",
    )
    .bind(version)
    .bind(active)
    .execute(&mut **tx)
    .await?;
    if result.rows_affected() == 0 {
        return Err(WorldError::ReleasedPuzzles);
    }
    Ok(())
}
