//! Transactional editorial storage. Every staff operation rechecks current grants.
use crate::domain::{self, Action, Error, Translation};
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    rbac::{AccountStateReader, Authorizer, CheckContext, Permission},
};
use serde_json::json;
use sqlx::types::time::OffsetDateTime;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Guide {
    pub id: Uuid,
    pub status: String,
    pub version: i64,
    pub revision_version: i64,
    pub entity_key: Option<String>,
}

impl Guide {
    pub(crate) fn can_restore(&self) -> bool {
        self.is_editable() || self.status == "archived"
    }

    pub(crate) fn is_editable(&self) -> bool {
        matches!(self.status.as_str(), "draft" | "in_review")
    }
}

pub(crate) const STAFF_PAGE_SIZE: usize = 100;

#[derive(sqlx::FromRow)]
pub(crate) struct StaffGuide {
    #[sqlx(flatten)]
    pub guide: Guide,
    pub updated_at: OffsetDateTime,
}

/// History pages contain whole snapshots (at most two locale rows each).
pub const HISTORY_PAGE_VERSIONS: i64 = 10;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Revision {
    pub version: i64,
    pub locale: String,
    pub title: String,
    pub slug: String,
    pub summary: String,
    pub markdown: String,
    pub editor: Uuid,
    pub change_note: String,
    pub source_version: Option<i64>,
    pub entity_binding: Option<String>,
}
#[derive(Debug)]
pub struct Repository<A> {
    pool: PgPool,
    auth: Authorizer<A>,
}
impl<A: AccountStateReader> Repository<A> {
    pub fn new(pool: PgPool, accounts: A) -> Self {
        Self {
            auth: Authorizer::new(pool.clone(), accounts),
            pool,
        }
    }
    pub async fn authorize(
        &self,
        context: CheckContext,
        permission: Permission,
    ) -> Result<(), Error> {
        if !context.require_staff_mfa || !context.mfa_verified {
            return Err(Error::Denied);
        }
        for required in [Permission::Access, Permission::WikiAccess, permission] {
            if let Err(error) = self.auth.check(context, required).await {
                if matches!(error, oteryn_admin::rbac::Error::Denied) && !context.account.is_nil() {
                    let mut tx = self.pool.begin().await?;
                    audit::append(
                        &mut tx,
                        Entry {
                            context: AuditContext {
                                actor: Some(context.account),
                                request_id: Uuid::now_v7(),
                            },
                            action: "wiki.access.denied",
                            target: required.as_str(),
                            before: json!(null),
                            after: json!({"allowed":false}),
                        },
                    )
                    .await?;
                    tx.commit().await?;
                }
                return Err(error.into());
            }
        }
        Ok(())
    }
    async fn authorize_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        permission: Permission,
    ) -> Result<(), Error> {
        oteryn_admin::rbac::authorize_mutation(
            tx,
            &[context.account],
            &self.auth,
            context,
            &[Permission::Access, Permission::WikiAccess, permission],
        )
        .await?;
        for required in [Permission::Access, Permission::WikiAccess, permission] {
            self.auth.check_in(tx, context, required).await?;
        }
        Ok(())
    }
    pub async fn list(&self, context: CheckContext) -> Result<Vec<Guide>, Error> {
        let mut rows = self.list_page(context, None).await?;
        rows.truncate(STAFF_PAGE_SIZE);
        Ok(rows.into_iter().map(|row| row.guide).collect())
    }

    pub(crate) async fn list_page(
        &self,
        context: CheckContext,
        before: Option<(OffsetDateTime, Uuid)>,
    ) -> Result<Vec<StaffGuide>, Error> {
        self.authorize(context, Permission::WikiAccess).await?;
        Ok(sqlx::query_as(
            "SELECT id,status,version,revision_version,
                    COALESCE(entity_key_extended,entity_key) AS entity_key,updated_at
             FROM wiki_guides
             WHERE $1::timestamptz IS NULL OR updated_at < $1 OR (updated_at=$1 AND id>$2)
             ORDER BY updated_at DESC,id LIMIT $3",
        )
        .bind(before.map(|(updated_at, _)| updated_at))
        .bind(before.map(|(_, id)| id))
        .bind(STAFF_PAGE_SIZE as i64 + 1)
        .fetch_all(&self.pool)
        .await?)
    }
    pub async fn get(
        &self,
        context: CheckContext,
        id: Uuid,
    ) -> Result<(Guide, Vec<Translation>), Error> {
        self.authorize(context, Permission::WikiAccess).await?;
        let mut tx = self.pool.begin().await?;
        let guide = lock(&mut tx, id).await?;
        let values = values(&mut tx, id, guide.revision_version).await?;
        tx.commit().await?;
        Ok((guide, values))
    }
    pub async fn history(
        &self,
        context: CheckContext,
        id: Uuid,
        before: Option<i64>,
    ) -> Result<Vec<Revision>, Error> {
        self.authorize(context, Permission::ManageWikiArticles)
            .await?;
        Ok(sqlx::query_as(
            "SELECT version,locale,title,slug,summary,markdown,editor,change_note,
                    source_version,entity_binding
             FROM wiki_revisions
             WHERE guide_id=$1 AND version IN (
                 SELECT DISTINCT version FROM wiki_revisions
                 WHERE guide_id=$1 AND ($2::bigint IS NULL OR version<$2)
                 ORDER BY version DESC LIMIT $3
             )
             ORDER BY version DESC,locale",
        )
        .bind(id)
        .bind(before)
        .bind(HISTORY_PAGE_VERSIONS)
        .fetch_all(&self.pool)
        .await?)
    }
    pub(crate) async fn can_publish(&self, context: CheckContext) -> bool {
        // Callers already authorize the staff editor before rendering actions.
        self.auth
            .check(context, Permission::PublishWiki)
            .await
            .is_ok()
    }
    pub async fn create(
        &self,
        context: CheckContext,
        values: &[Translation],
        entity: Option<&str>,
        note: &str,
    ) -> Result<Uuid, Error> {
        self.authorize(context, Permission::ManageWikiArticles)
            .await?;
        domain::translations(values, false)?;
        if note.chars().count() > domain::NOTE_CHARS {
            return Err(Error::Invalid);
        }
        domain::binding(entity)?;
        let mut tx = self.pool.begin().await?;
        oteryn_admin::rbac::authorize_mutation_with_resources(
            &mut tx,
            &[context.account],
            |connection| {
                Box::pin(async move {
                    slug_lock(connection).await?;
                    Ok(())
                })
            },
            &self.auth,
            context,
            &[
                Permission::Access,
                Permission::WikiAccess,
                Permission::ManageWikiArticles,
            ],
        )
        .await?;
        reserve(&mut tx, values, None).await?;
        self.authorize_in(&mut tx, context, Permission::ManageWikiArticles)
            .await?;
        let id = Uuid::now_v7();
        let (short, extended) = entity_columns(entity);
        sqlx::query("INSERT INTO wiki_guides(id,entity_key,entity_key_extended) VALUES($1,$2,$3)")
            .bind(id)
            .bind(short)
            .bind(extended)
            .execute(&mut *tx)
            .await?;
        append(
            &mut tx,
            id,
            1,
            values,
            context.account,
            RevisionChange {
                note,
                source: None,
                binding: entity,
            },
        )
        .await?;
        record(
            &mut tx,
            context,
            id,
            "wiki.created",
            json!(null),
            json!({"version":1}),
        )
        .await?;
        self.authorize_in(&mut tx, context, Permission::ManageWikiArticles)
            .await?;
        tx.commit().await?;
        Ok(id)
    }
    pub async fn edit(
        &self,
        context: CheckContext,
        id: Uuid,
        expected: i64,
        input: &[Translation],
        note: &str,
    ) -> Result<(), Error> {
        self.edit_with_entity(context, id, expected, input, note, None)
            .await
    }

    /// An omitted field preserves the binding. An empty field clears it.
    pub(crate) async fn edit_with_entity(
        &self,
        context: CheckContext,
        id: Uuid,
        expected: i64,
        input: &[Translation],
        note: &str,
        entity_field: Option<&str>,
    ) -> Result<(), Error> {
        let entity = entity_field.filter(|key| !key.is_empty());
        self.authorize(context, Permission::ManageWikiArticles)
            .await?;
        domain::translations(input, false)?;
        if note.chars().count() > domain::NOTE_CHARS {
            return Err(Error::Invalid);
        }
        domain::binding(entity)?;
        let mut tx = self.pool.begin().await?;
        oteryn_admin::rbac::authorize_mutation_with_resources(
            &mut tx,
            &[context.account],
            |connection| {
                Box::pin(async move {
                    slug_lock(connection).await?;
                    sqlx::query("SELECT id FROM wiki_guides WHERE id=$1 FOR UPDATE")
                        .bind(id)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            },
            &self.auth,
            context,
            &[
                Permission::Access,
                Permission::WikiAccess,
                Permission::ManageWikiArticles,
            ],
        )
        .await?;
        // Same lock ordering for every slug reservation, including restore.
        slug_lock(&mut tx).await?;
        let guide = lock(&mut tx, id).await?;
        self.authorize_in(&mut tx, context, Permission::ManageWikiArticles)
            .await?;
        editable(&guide, expected)?;
        let reason = if guide.status == "in_review" {
            Some(change_reason(note)?)
        } else {
            None
        };
        reserve(&mut tx, input, Some(id)).await?;
        let next = guide.version.checked_add(1).ok_or(Error::Conflict)?;
        let binding = match entity_field {
            Some(_) => entity,
            None => guide.entity_key.as_deref(),
        };
        domain::binding(binding)?;
        append(
            &mut tx,
            id,
            next,
            input,
            context.account,
            RevisionChange {
                note,
                source: None,
                binding,
            },
        )
        .await?;
        update_revision(&mut tx, id, next, binding).await?;
        record(
            &mut tx,
            context,
            id,
            "wiki.updated",
            json!({"version":expected,"status":guide.status}),
            json!({"version":next,"status":"draft","reason":reason}),
        )
        .await?;
        self.authorize_in(&mut tx, context, Permission::ManageWikiArticles)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    /// Restore appends a new snapshot and invalidates review; source rows never change.
    pub async fn restore(
        &self,
        context: CheckContext,
        id: Uuid,
        expected: i64,
        source: i64,
        reason: &str,
    ) -> Result<(), Error> {
        self.restore_with_binding(context, id, expected, source, None, reason)
            .await
    }

    /// An explicit empty choice clears the binding on a historical restore.
    pub(crate) async fn restore_with_binding(
        &self,
        context: CheckContext,
        id: Uuid,
        expected: i64,
        source: i64,
        historical_binding: Option<&str>,
        reason: &str,
    ) -> Result<(), Error> {
        self.authorize(context, Permission::PublishWiki).await?;
        let reason = change_reason(reason)?;
        let mut tx = self.pool.begin().await?;
        oteryn_admin::rbac::authorize_mutation_with_resources(
            &mut tx,
            &[context.account],
            |connection| {
                Box::pin(async move {
                    slug_lock(connection).await?;
                    sqlx::query("SELECT id FROM wiki_guides WHERE id=$1 FOR UPDATE")
                        .bind(id)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            },
            &self.auth,
            context,
            &[
                Permission::Access,
                Permission::WikiAccess,
                Permission::PublishWiki,
            ],
        )
        .await?;
        slug_lock(&mut tx).await?;
        let guide = lock(&mut tx, id).await?;
        self.authorize_in(&mut tx, context, Permission::PublishWiki)
            .await?;
        if guide.version != expected || !guide.can_restore() {
            return Err(Error::Conflict);
        }
        let input = values(&mut tx, id, source).await?;
        domain::translations(&input, false)?;
        reserve(&mut tx, &input, Some(id)).await?;
        let recorded: Option<String> = sqlx::query_scalar(
            "SELECT entity_binding FROM wiki_revisions
             WHERE guide_id=$1 AND version=$2 ORDER BY locale LIMIT 1",
        )
        .bind(id)
        .bind(source)
        .fetch_one(&mut *tx)
        .await?;
        let binding = recorded
            .as_deref()
            .or(historical_binding)
            .ok_or(Error::BindingChoiceRequired)?;
        let binding = Some(binding).filter(|key| !key.is_empty());
        domain::binding(binding)?;
        let next = expected.checked_add(1).ok_or(Error::Conflict)?;
        append(
            &mut tx,
            id,
            next,
            &input,
            context.account,
            RevisionChange {
                note: reason,
                source: Some(source),
                binding,
            },
        )
        .await?;
        update_revision(&mut tx, id, next, binding).await?;
        record(
            &mut tx,
            context,
            id,
            "wiki.restored",
            json!({"status":guide.status,"version":expected}),
            json!({"status":"draft","version":next,"source":source,"reason":reason}),
        )
        .await?;
        self.authorize_in(&mut tx, context, Permission::PublishWiki)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    /// Programmatic workflow callers use the current revision's recorded change note.
    pub async fn transition(
        &self,
        context: CheckContext,
        id: Uuid,
        expected: i64,
        action: Action,
    ) -> Result<(), Error> {
        self.transition_status(context, id, expected, action, None)
            .await
    }

    pub async fn transition_with_reason(
        &self,
        context: CheckContext,
        id: Uuid,
        expected: i64,
        action: Action,
        reason: &str,
    ) -> Result<(), Error> {
        self.transition_status(context, id, expected, action, Some(reason))
            .await
    }

    async fn transition_status(
        &self,
        context: CheckContext,
        id: Uuid,
        expected: i64,
        action: Action,
        reason: Option<&str>,
    ) -> Result<(), Error> {
        let permission = if action.publisher() {
            Permission::PublishWiki
        } else {
            Permission::ManageWikiArticles
        };
        self.authorize(context, permission).await?;
        let mut tx = self.pool.begin().await?;
        oteryn_admin::rbac::authorize_mutation_with_resources(
            &mut tx,
            &[context.account],
            move |connection| {
                Box::pin(async move {
                    if action == Action::Publish {
                        // Same lock order as edits. Two reviews of the same binding
                        // must see each other's committed publication.
                        slug_lock(connection).await?;
                    }
                    sqlx::query("SELECT id FROM wiki_guides WHERE id=$1 FOR UPDATE")
                        .bind(id)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            },
            &self.auth,
            context,
            &[Permission::Access, Permission::WikiAccess, permission],
        )
        .await?;
        let guide = lock(&mut tx, id).await?;
        for required in [Permission::Access, Permission::WikiAccess, permission] {
            self.auth.check_in(&mut tx, context, required).await?;
        }
        if guide.version != expected {
            return Err(Error::Conflict);
        }
        let target = action.target(&guide.status)?;
        let reason_source = if reason.is_some() {
            "staff_form"
        } else {
            "revision_note"
        };
        let recorded_note: String;
        let reason = change_reason(match reason {
            Some(reason) => reason,
            None => {
                recorded_note = sqlx::query_scalar(
                    "SELECT change_note FROM wiki_revisions WHERE guide_id=$1 AND version=$2
                     ORDER BY locale LIMIT 1",
                )
                .bind(id)
                .bind(guide.revision_version)
                .fetch_one(&mut *tx)
                .await?;
                &recorded_note
            }
        })?;
        if action == Action::Publish {
            domain::translations(&values(&mut tx, id, guide.revision_version).await?, true)?;
            let submitted: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM wiki_reviews WHERE guide_id=$1 AND revision_version=$2 AND action='submit-review')").bind(id).bind(guide.revision_version).fetch_one(&mut *tx).await?;
            if !submitted {
                return Err(Error::Conflict);
            }
            let binding = guide.entity_key.as_deref();
            domain::binding(binding)?;
            if let Some(binding) = binding {
                let occupied: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM wiki_guides
                     WHERE status='published' AND id<>$1
                       AND COALESCE(entity_key_extended,entity_key)=$2)",
                )
                .bind(id)
                .bind(binding)
                .fetch_one(&mut *tx)
                .await?;
                if occupied {
                    return Err(Error::BindingConflict);
                }
            }
        }
        sqlx::query("INSERT INTO wiki_reviews(id,guide_id,revision_version,actor,action) VALUES($1,$2,$3,$4,$5)").bind(Uuid::now_v7()).bind(id).bind(guide.revision_version).bind(context.account).bind(action.name()).execute(&mut *tx).await?;
        sqlx::query("UPDATE wiki_guides SET status=$2,version=version+1,published_at=CASE WHEN $2='published' THEN now() ELSE NULL END,updated_at=now() WHERE id=$1").bind(id).bind(target).execute(&mut *tx).await?;
        record(
            &mut tx,
            context,
            id,
            &format!("wiki.{}", action.name()),
            json!({"status":guide.status,"version":guide.version}),
            json!({"status":target,"version":guide.version+1,"reason":reason,"reason_source":reason_source}),
        )
        .await?;
        self.authorize_in(&mut tx, context, permission).await?;
        tx.commit().await?;
        Ok(())
    }
}
fn change_reason(reason: &str) -> Result<&str, Error> {
    let reason = reason.trim();
    if !(1..=domain::NOTE_CHARS).contains(&reason.chars().count())
        || reason.chars().any(char::is_control)
    {
        return Err(Error::Invalid);
    }
    Ok(reason)
}

const LEGACY_BINDING_BYTES: usize = 256;

fn entity_columns(entity: Option<&str>) -> (Option<&str>, Option<&str>) {
    match entity {
        Some(value) if value.len() > LEGACY_BINDING_BYTES => (None, Some(value)),
        _ => (entity, None),
    }
}

fn editable(guide: &Guide, expected: i64) -> Result<(), Error> {
    if guide.version != expected || !guide.is_editable() {
        return Err(Error::Conflict);
    }
    Ok(())
}
async fn lock(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Guide, Error> {
    sqlx::query_as("SELECT id,status,version,revision_version,COALESCE(entity_key_extended,entity_key) AS entity_key FROM wiki_guides WHERE id=$1 FOR UPDATE").bind(id).fetch_optional(&mut **tx).await?.ok_or(Error::NotFound)
}
async fn values(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    version: i64,
) -> Result<Vec<Translation>, Error> {
    Ok(sqlx::query_as("SELECT locale,title,slug,summary,markdown FROM wiki_revisions WHERE guide_id=$1 AND version=$2 ORDER BY locale").bind(id).bind(version).fetch_all(&mut **tx).await?)
}
async fn slug_lock(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(20261105220206)")
        .execute(connection)
        .await?;
    Ok(())
}
async fn reserve(
    tx: &mut Transaction<'_, Postgres>,
    input: &[Translation],
    id: Option<Uuid>,
) -> Result<(), Error> {
    slug_lock(tx).await?;
    for value in input {
        if matches!(value.slug.as_str(), "search" | "calculators" | "places")
            || domain::ENTITY_KINDS.contains(&value.slug.as_str())
        {
            // Fixed routes own these aliases. Preserve editions that already used
            // the slug, including when staff restore a historical revision.
            let historical: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM wiki_revisions WHERE guide_id=$1 AND locale=$2 AND slug=$3)",
            )
            .bind(id)
            .bind(&value.locale)
            .bind(&value.slug)
            .fetch_one(&mut **tx)
            .await?;
            if !historical {
                return Err(Error::Conflict);
            }
        }
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM wiki_revisions WHERE locale=$1 AND slug=$2 AND ($3::uuid IS NULL OR guide_id<>$3))").bind(&value.locale).bind(&value.slug).bind(id).fetch_one(&mut **tx).await?;
        if exists {
            return Err(Error::Conflict);
        }
    }
    Ok(())
}
struct RevisionChange<'a> {
    note: &'a str,
    source: Option<i64>,
    binding: Option<&'a str>,
}

async fn append(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    version: i64,
    input: &[Translation],
    editor: Uuid,
    change: RevisionChange<'_>,
) -> Result<(), Error> {
    for value in input {
        sqlx::query(
            "INSERT INTO wiki_revisions(id,guide_id,version,locale,title,slug,summary,markdown,
                                        editor,change_note,source_version,entity_binding)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
        )
        .bind(Uuid::now_v7())
        .bind(id)
        .bind(version)
        .bind(&value.locale)
        .bind(&value.title)
        .bind(&value.slug)
        .bind(&value.summary)
        .bind(&value.markdown)
        .bind(editor)
        .bind(change.note)
        .bind(change.source)
        .bind(change.binding.unwrap_or_default())
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}
async fn update_revision(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    next: i64,
    entity: Option<&str>,
) -> Result<(), Error> {
    let (short, extended) = entity_columns(entity);
    sqlx::query("UPDATE wiki_guides SET version=$2,revision_version=$2,status='draft',published_at=NULL,updated_at=now(),entity_key=$3,entity_key_extended=$4 WHERE id=$1").bind(id).bind(next).bind(short).bind(extended).execute(&mut **tx).await?;
    Ok(())
}
async fn record(
    tx: &mut Transaction<'_, Postgres>,
    context: CheckContext,
    id: Uuid,
    action: &str,
    before: serde_json::Value,
    after: serde_json::Value,
) -> Result<(), Error> {
    audit::append(
        tx,
        Entry {
            context: AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            action,
            target: &id.to_string(),
            before,
            after,
        },
    )
    .await?;
    Ok(())
}
/// Public queries share the exact publication boundary and never expose draft source.
#[derive(Debug, Clone)]
pub struct PublicRepository {
    pool: PgPool,
}
/// Match filtered guides through the public projection for this selection.
#[derive(Clone, Copy)]
pub(crate) struct GuideEntityFilters<'a> {
    pub version: Uuid,
    pub kinds: &'a [&'a str],
    pub category: &'a str,
    pub classification: &'a str,
}

impl PublicRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
    pub(crate) async fn published_locale(
        &self,
        slug: &str,
        preferred: &str,
    ) -> Result<String, Error> {
        if !domain::slug(slug) {
            return Err(Error::NotFound);
        }
        sqlx::query_scalar(
            "SELECT r.locale FROM wiki_revisions r
             JOIN wiki_guides g ON g.id=r.guide_id AND g.revision_version=r.version
             WHERE r.slug=$1 AND g.status='published' AND g.published_at<=now()
             ORDER BY (r.locale=$2) DESC LIMIT 1",
        )
        .bind(slug)
        .bind(preferred)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::NotFound)
    }

    pub async fn article(&self, locale: &str, slug: &str) -> Result<Translation, Error> {
        self.article_with_alternate(locale, slug, false)
            .await
            .map(|(article, _)| article)
    }
    pub(crate) async fn article_with_alternate(
        &self,
        locale: &str,
        slug: &str,
        allow_other_locale: bool,
    ) -> Result<(Translation, Option<String>), Error> {
        if !matches!(locale, "pl" | "en") || !domain::slug(slug) {
            return Err(Error::NotFound);
        }
        #[derive(sqlx::FromRow)]
        struct Edition {
            #[sqlx(flatten)]
            article: Translation,
            alternate_slug: Option<String>,
        }
        // A slug is reserved per locale. Keep the preferred-locale match when
        // two guides use the same slug, then load editions from that guide's
        // current published snapshot in the same statement.
        let edition: Edition = sqlx::query_as(
            "WITH matched AS (
                 SELECT s.guide_id,s.version
                 FROM wiki_revisions s
                 JOIN wiki_guides g ON g.id=s.guide_id AND g.revision_version=s.version
                 WHERE g.status='published' AND g.published_at<=now() AND s.slug=$2
                   AND (s.locale=$1 OR ($3 AND s.locale=CASE $1 WHEN 'en' THEN 'pl' ELSE 'en' END))
                 ORDER BY (s.locale=$1) DESC
                 LIMIT 1
             )
             SELECT r.locale,r.title,r.slug,r.summary,r.markdown,a.slug AS alternate_slug
             FROM matched m
             JOIN wiki_revisions r ON r.guide_id=m.guide_id AND r.version=m.version
             LEFT JOIN wiki_revisions a ON a.guide_id=r.guide_id AND a.version=r.version
               AND a.locale=CASE r.locale WHEN 'en' THEN 'pl' ELSE 'en' END
             ORDER BY (r.locale=$1) DESC
             LIMIT 1",
        )
        .bind(locale)
        .bind(slug)
        .bind(allow_other_locale)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::NotFound)?;
        Ok((edition.article, edition.alternate_slug))
    }
    pub async fn search(
        &self,
        locale: &str,
        query: &str,
        page: i64,
        browse: bool,
    ) -> Result<Vec<Translation>, Error> {
        self.search_scoped(locale, query, page, browse, None).await
    }

    pub(crate) async fn search_scoped(
        &self,
        locale: &str,
        query: &str,
        page: i64,
        browse: bool,
        filters: Option<GuideEntityFilters<'_>>,
    ) -> Result<Vec<Translation>, Error> {
        if !matches!(locale, "pl" | "en") {
            return Err(Error::Invalid);
        }
        let query = domain::search(query, page)?;
        if query.is_empty() && !browse {
            return Ok(Vec::new());
        }
        let mut sql = sqlx::QueryBuilder::new(
            "SELECT r.locale,r.title,r.slug,r.summary,''::text AS markdown
             FROM wiki_revisions r
             JOIN wiki_guides g ON g.id=r.guide_id AND g.revision_version=r.version
             WHERE g.status='published' AND g.published_at<=now() AND r.locale=",
        );
        sql.push_bind(locale);
        sql.push(" AND (")
            .push_bind(&query)
            .push("='' OR r.search_document @@ plainto_tsquery('simple',")
            .push_bind(&query)
            .push("))");
        if let Some(filters) = filters {
            sql.push(
                " AND EXISTS (
                    SELECT 1 FROM world_entities e
                    JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed
                    CROSS JOIN LATERAL (SELECT COALESCE(g.entity_key_extended,g.entity_key) AS binding) b
                    CROSS JOIN LATERAL (
                        SELECT COALESCE(e.data->'definition', e.data->'declaration', e.data#>'{bundle,spell}', e.data) AS body
                    ) d
                    WHERE e.publishable
                      AND strpos(b.binding, ':') > 0
                      AND e.key=substr(b.binding, strpos(b.binding, ':')+1)
                      AND e.kind=world_canonical_kind(split_part(b.binding, ':', 1))
                      AND e.version_id=",
            ).push_bind(filters.version)
                .push(" AND split_part(b.binding, ':', 1)=ANY(").push_bind(filters.kinds).push(")");
            if !filters.category.is_empty() {
                sql.push(" AND d.body->'category'=to_jsonb(")
                    .push_bind(filters.category)
                    .push("::text)");
            }
            if !filters.classification.is_empty() {
                sql.push(" AND d.body->'classification'=to_jsonb(")
                    .push_bind(filters.classification)
                    .push("::text)");
            }
            sql.push(")");
        }
        sql.push(" ORDER BY ts_rank(r.search_document,plainto_tsquery('simple',")
            .push_bind(&query)
            .push(")) DESC,r.title,g.id LIMIT 12 OFFSET ")
            .push_bind((page - 1) * 12);
        Ok(sql.build_query_as().fetch_all(&self.pool).await?)
    }
}
