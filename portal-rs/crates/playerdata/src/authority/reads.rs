//! Read-side consumers of the T72 journal: the G-11 login cut and promotion,
//! and the G-10 item-read evidence. Each re-proves ownership in its own
//! transaction with [`super::ownership`]; journal rows are never ownership.
use super::{
    LiveFeed, Ownership, OwnershipCut, account, account_epoch_with_feed, live_feed, ownership,
    ownership_with_feed, restore_generation, shared_issuance_fence, shared_restore_fence,
};
use crate::items::{
    model::{self as item_model, Cut as ItemCut, Item},
    store::{Access, Definition, Evidence, Proof, Scope as ItemScope},
};
use crate::logins::{self, AuthorityFuture, Cut, Login, Logins, PromotedLogin};
use crate::store::{self, Consumer, ConsumerFuture, Error};
use async_trait::async_trait;
use oteryn_internal_api::playerdata::{Record, Scope};
use sqlx::{PgConnection, Postgres, Row, Transaction};
use std::collections::{HashMap, hash_map::Entry};
use uuid::Uuid;

fn login_error(e: Error) -> logins::Error {
    match e {
        Error::Invalid => logins::Error::Invalid,
        Error::Denied => logins::Error::Denied,
        Error::Conflict => logins::Error::Conflict,
        Error::Unavailable => logins::Error::Unavailable,
    }
}
fn from_login(e: logins::Error) -> Error {
    match e {
        logins::Error::Invalid => Error::Invalid,
        logins::Error::Denied => Error::Denied,
        logins::Error::Conflict => Error::Conflict,
        logins::Error::Unavailable | logins::Error::Database(_) => Error::Unavailable,
    }
}
fn item_error(e: Error) -> item_model::Error {
    match e {
        Error::Invalid => item_model::Error::Invalid,
        Error::Denied => item_model::Error::Denied,
        Error::Conflict => item_model::Error::Conflict,
        Error::Unavailable => item_model::Error::Unavailable,
    }
}

/// The receipt cut of a current owner as the login projection's character cut.
fn floor_ms(cut: &OwnershipCut) -> Result<i64, Error> {
    i64::try_from(cut.decided_at)
        .ok()
        .and_then(|s| s.checked_mul(1000))
        .ok_or(Error::Unavailable)
}

/// The G-11 `game_login` cut of one account (and optionally one character):
/// the published watermark of the account's stream at its current epoch, and
/// the transfer-receipt cut of a character the account owns now.
#[derive(Debug, Clone)]
pub struct JournalLoginAuthority {
    /// The configured G-11 source authority (`PORTAL_PLAYERDATA_PROGRESS_SOURCE_AUTHORITY`).
    pub source: String,
}
impl JournalLoginAuthority {
    async fn cut(
        &self,
        tx: &mut PgConnection,
        account_id: Uuid,
        character: Option<Uuid>,
        feed: Option<&LiveFeed>,
    ) -> Result<Option<Cut>, Error> {
        // Watermark promotion already holds these fences through admission.
        // Standalone history reads acquire them before loading the feed.
        shared_restore_fence(tx).await?;
        account(tx, account_id).await?;
        shared_issuance_fence(tx).await?;
        let restored = restore_generation(tx).await?;
        let promoting = feed.is_some();
        let checked_feed;
        let feed = match feed {
            Some(feed) => feed,
            None => {
                checked_feed = live_feed(tx).await?;
                &checked_feed
            }
        };
        // A character the account does not own now is denied before any stream.
        let owned = match character {
            None => None,
            Some(character) => {
                let Ownership::Owner(owned) =
                    ownership_with_feed(tx, account_id, character, feed).await?
                else {
                    return Ok(None);
                };
                let account = account_id.to_string();
                let character = character.to_string();
                let deleted = if promoting {
                    store::character_deleted(
                        tx,
                        &account,
                        &character,
                        Some(owned.character_revision),
                    )
                    .await?
                } else {
                    store::login_character_deleted(
                        tx,
                        &account,
                        &character,
                        owned.character_revision,
                    )
                    .await?
                };
                if deleted {
                    return Err(Error::Denied);
                }
                Some(owned)
            }
        };
        let epoch = account_epoch_with_feed(tx, account_id, feed).await?;
        let key = store::stream_key(&Scope {
            authority: self.source.clone(),
            account: account_id.to_string(),
            world: None,
            character: None,
            character_revision: None,
            projection_revision: None,
            from_projection_revision: None,
            epoch: Some(epoch.to_string()),
            recovery: String::new(),
            family: "game_login".to_owned(),
        });
        let row = sqlx::query("SELECT published_through::text AS through,observed_ms,baseline_complete,watermark_recovery::text AS recovery,erased FROM pd_streams WHERE stream_key=$1 FOR SHARE")
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Unavailable)?;
        // A baseline counts only once a watermark proved it, never from silence.
        let recovery = row
            .try_get::<Option<String>, _>("recovery")?
            .ok_or(Error::Unavailable)?;
        let recovery = super::counter(&recovery)?;
        if row.try_get::<bool, _>("erased")? || recovery < restored {
            return Err(Error::Unavailable);
        }
        let mut cut = Cut {
            epoch,
            recovery_generation: recovery,
            complete_through: super::counter(&row.try_get::<String, _>("through")?)?,
            observed_at_ms: row.try_get("observed_ms")?,
            // The store refused every watermark whose trusted time was more
            // than 5 s uncertain; nothing larger can reach this row.
            time_uncertainty_ms: 0,
            baseline_complete: row.try_get("baseline_complete")?,
            visibility_floor_ms: 0,
            projection_revision: None,
            ownership_character_revision: None,
            world_id: None,
        };
        if let Some(owned) = owned {
            // The stream uses the live LCFA epoch. The receipt identifies the
            // ownership period and still sets its revision and visibility floors.
            cut.projection_revision = Some(owned.to_projection_revision);
            cut.ownership_character_revision = Some(owned.character_revision);
            cut.world_id = Some(owned.world);
            cut.visibility_floor_ms = floor_ms(&owned)?;
        }
        Ok(Some(cut))
    }
}
impl logins::Authority for JournalLoginAuthority {
    fn current<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
        character: Option<Uuid>,
    ) -> AuthorityFuture<'a> {
        Box::pin(async move {
            self.cut(tx, account, character, None)
                .await
                .map_err(login_error)?
                .ok_or(logins::Error::Denied)
        })
    }
}

/// Promotes `game_login` records into the login projection when a watermark
/// with a proven baseline publishes them, in the watermark's transaction.
#[derive(Debug, Clone)]
pub struct LoginPromoter {
    pub logins: Logins,
    pub(crate) authority: JournalLoginAuthority,
}
#[cfg(test)]
pub(super) static PROMOTION_BATCH_MAX: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl LoginPromoter {
    async fn run(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        key: &str,
        scope: &Scope,
        after: u64,
        through: u64,
    ) -> Result<(), Error> {
        if scope.family != "game_login" {
            return Ok(());
        }
        let account_id = Uuid::parse_str(&scope.account).map_err(|_| Error::Invalid)?;
        // The locked feed cannot advance during promotion. Check freshness once.
        let feed = live_feed(tx).await?;
        let mut cuts = HashMap::new();
        let mut after = after;
        loop {
            let rows = sqlx::query("SELECT source_revision::text AS revision,kind,entity_key,character_id,payload FROM pd_records WHERE stream_key=$1 AND source_revision>$2::numeric AND source_revision<=$3::numeric ORDER BY source_revision LIMIT 128")
            .bind(key)
            .bind(after.to_string())
            .bind(through.to_string())
            .fetch_all(&mut **tx)
            .await?;
            #[cfg(test)]
            PROMOTION_BATCH_MAX.fetch_max(rows.len(), std::sync::atomic::Ordering::Relaxed);
            if rows.is_empty() {
                break;
            }
            let exhausted = rows.len() < 128;
            for row in rows {
                after = super::counter(&row.try_get::<String, _>("revision")?)?;
                let entity: String = row.try_get("entity_key")?;
                // Expiry and erasure retain the revision but remove the entity.
                if entity.is_empty() {
                    continue;
                }
                let character = row
                    .try_get::<Option<String>, _>("character_id")?
                    .map(|c| Uuid::parse_str(&c))
                    .transpose()
                    .map_err(|_| Error::Unavailable)?;
                if row.try_get::<String, _>("kind")? == "REMOVE" {
                    let id = Uuid::parse_str(&entity).map_err(|_| Error::Unavailable)?;
                    Logins::remove(tx, account_id, character, id)
                        .await
                        .map_err(from_login)?;
                    continue;
                }
                // Expired payloads and terminal refusals project nothing.
                let Some(payload) = row.try_get::<Option<Vec<u8>>, _>("payload")? else {
                    continue;
                };
                let cut = match cuts.entry(character) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(
                        self.authority
                            .cut(tx, account_id, character, Some(&feed))
                            .await?,
                    ),
                };
                // A character sold since the record stays out of the seller's view.
                let Some(cut) = cut else { continue };
                let record = PromotedLogin {
                    account: account_id,
                    character,
                    // The fence admitted the record at or above the ownership cut.
                    character_revision: cut.ownership_character_revision,
                    cut: cut.clone(),
                    source_revision: after,
                    login: Login::parse(&payload).map_err(from_login)?,
                };
                match self.logins.apply_with_cut(tx, &record, Some(cut)).await {
                    // Before the transfer floor or ahead of the trusted clock: not shown.
                    Err(logins::Error::Denied) => continue,
                    other => other.map_err(from_login)?,
                }
            }
            if exhausted {
                break;
            }
        }
        Ok(())
    }
}
impl Consumer for LoginPromoter {
    fn record<'a>(
        &'a self,
        _: &'a mut Transaction<'static, Postgres>,
        _: &'a Record,
    ) -> ConsumerFuture<'a> {
        Box::pin(async { Ok(()) })
    }
    fn promote<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        stream_key: &'a str,
        scope: &'a Scope,
        after: u64,
        through: u64,
    ) -> ConsumerFuture<'a> {
        Box::pin(self.run(tx, stream_key, scope, after, through))
    }
}

/// G-10 item-read evidence. Reads need the current owner at the current cut
/// and a verified baseline; no G-10 baseline verification exists yet, so after
/// the ownership proof every read and the projection's own ingest stay
/// unavailable, and definitions wait for the accepted catalog mapping.
#[derive(Debug, Clone)]
pub struct JournalEvidence {
    /// The configured G-10 source authority (`PORTAL_PLAYERDATA_G10_SOURCE_AUTHORITY`).
    pub source: String,
}
impl JournalEvidence {
    async fn current(
        &self,
        db: &mut PgConnection,
        actor: Uuid,
        world: Uuid,
        character: Option<Uuid>,
        family: &str,
    ) -> Result<ItemScope, Error> {
        shared_restore_fence(db).await?;
        account(db, actor).await?;
        shared_issuance_fence(db).await?;
        let restored = restore_generation(db).await?;
        let cut = match character {
            None => None,
            Some(character) => {
                let Ownership::Owner(cut) = ownership(db, actor, character).await? else {
                    return Err(Error::Denied);
                };
                if crate::store::character_deleted(
                    db,
                    &actor.to_string(),
                    &character.to_string(),
                    Some(cut.character_revision),
                )
                .await?
                {
                    return Err(Error::Denied);
                }
                if cut.world != world {
                    return Err(Error::Denied);
                }
                Some(cut)
            }
        };
        let recovery = cut.as_ref().map_or(restored, |c| c.recovery.max(restored));
        Ok(ItemScope {
            source_authority: self.source.clone(),
            account_id: actor.to_string(),
            world_id: world.to_string(),
            character_id: character.map(|c| c.to_string()),
            cut: cut.map(|c| ItemCut {
                character_revision: c.character_revision.to_string(),
                from_projection_revision: c.from_projection_revision.to_string(),
                to_projection_revision: c.to_projection_revision.to_string(),
                projection_epoch: c.epoch.to_string(),
                recovery_generation: c.recovery.to_string(),
            }),
            family: family.to_owned(),
            recovery_generation: recovery.to_string(),
        })
    }
    async fn prove(
        &self,
        db: &mut PgConnection,
        scope: &ItemScope,
        access: Access,
    ) -> Result<Proof, Error> {
        let Access::Read(actor) = access else {
            // The T72 store is the only ingest; the T76 projection ingest stays off.
            return Err(Error::Unavailable);
        };
        if scope.account_id != actor.to_string() || scope.source_authority != self.source {
            return Err(Error::Denied);
        }
        let world = Uuid::parse_str(&scope.world_id).map_err(|_| Error::Denied)?;
        let character = scope
            .character_id
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|_| Error::Denied)?;
        // The buyer's scope is the new cut only; an older cut is no longer current.
        let now = self
            .current(db, actor, world, character, &scope.family)
            .await?;
        if now.cut != scope.cut {
            return Err(Error::Denied);
        }
        Err(Error::Unavailable)
    }
}
#[async_trait]
impl Evidence for JournalEvidence {
    async fn authorize(
        &self,
        db: &mut PgConnection,
        scope: &ItemScope,
        access: Access,
    ) -> item_model::Result<Proof> {
        self.prove(db, scope, access).await.map_err(item_error)
    }
    async fn definition(&self, _: &mut PgConnection, _: &Item) -> item_model::Result<Definition> {
        Err(item_model::Error::Unavailable)
    }
    async fn resolve(
        &self,
        db: &mut PgConnection,
        actor: Uuid,
        world: Uuid,
        character: Option<Uuid>,
        family: &str,
    ) -> item_model::Result<ItemScope> {
        self.current(db, actor, world, character, family)
            .await
            .map_err(item_error)
    }
}

/// Metadata for the collection sources at the current ownership cut. The
/// candidate catalogue mapping does not authorize interpreting either payload.
/// Callers must supply the authenticated account as the actor.
#[derive(Debug)]
pub struct CollectionEvidence {
    pub inventory_updated_ms: Option<i64>,
    pub bestiary_feed_updated_ms: Option<i64>,
}

impl CollectionEvidence {
    pub fn bestiary_mapping_accepted() -> bool {
        !super::UNPROVEN_PROGRESS.contains(&"bestiary")
    }

    pub async fn characters(
        tx: Transaction<'_, Postgres>,
        actor: Uuid,
    ) -> Result<Vec<(Uuid, String)>, Error> {
        Ok(Self::owned_characters(tx, actor)
            .await?
            .into_iter()
            .map(|(id, name, _)| (id, name))
            .collect())
    }

    pub(crate) async fn owned_characters(
        mut tx: Transaction<'_, Postgres>,
        actor: Uuid,
    ) -> Result<Vec<(Uuid, String, Uuid)>, Error> {
        store::lock_account(&mut tx, &actor.to_string()).await?;
        shared_restore_fence(&mut tx).await?;
        collection_account(&mut tx, actor).await?;
        shared_issuance_fence(&mut tx).await?;
        restore_generation(&mut tx).await?;
        let feed = live_feed(&mut tx).await?;
        account_epoch_with_feed(&mut tx, actor, &feed).await?;
        let characters: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT character_id,name FROM account_characters WHERE account_id=$1 ORDER BY character_id",
        )
        .bind(actor)
        .fetch_all(&mut *tx)
        .await?;
        let mut owned = Vec::new();
        for (id, name) in characters {
            match collection_cut(&mut tx, actor, id, &feed).await {
                Ok(cut) => owned.push((id, name, cut.world)),
                Err(Error::Denied | Error::Unavailable) => continue,
                Err(e) => return Err(e),
            }
        }
        tx.commit().await?;
        Ok(owned)
    }

    /// Acquire the journal locks before any account row lock. They are held
    /// through commit, including when called from a collection mutation.
    pub async fn lock_bestiary(
        tx: &mut Transaction<'_, Postgres>,
        actor: Uuid,
        source: &str,
    ) -> Result<(), Error> {
        store::lock_account(tx, &actor.to_string()).await?;
        store::shared_authority(tx, source).await
    }

    /// Read only the latest published bestiary values from the current
    /// custody cut. The T72 admission policy still decides which Game values
    /// can reach this store.
    pub async fn bestiary(
        tx: &mut Transaction<'_, Postgres>,
        actor: Uuid,
        character: Uuid,
        source: &str,
    ) -> Result<Vec<crate::progress::Payload>, Error> {
        if character.get_version_num() != 7 || character.get_variant() != uuid::Variant::RFC4122 {
            return Err(Error::Invalid);
        }
        Self::lock_bestiary(tx, actor, source).await?;
        shared_restore_fence(tx).await?;
        collection_account(tx, actor).await?;
        shared_issuance_fence(tx).await?;
        let restored = restore_generation(tx).await?;
        let feed = live_feed(tx).await?;
        let epoch = account_epoch_with_feed(tx, actor, &feed).await?;
        require_listed_collection_character(tx, actor, character).await?;
        let cut = collection_cut(tx, actor, character, &feed).await?;
        if source.is_empty() {
            return Err(Error::Unavailable);
        }
        let mut scope = Scope {
            authority: source.to_owned(),
            account: actor.to_string(),
            world: Some(cut.world.to_string()),
            character: Some(character.to_string()),
            character_revision: None,
            projection_revision: Some(cut.to_projection_revision.to_string()),
            from_projection_revision: None,
            epoch: Some(epoch.to_string()),
            recovery: String::new(),
            family: "bestiary".to_owned(),
        };
        let key = store::stream_key(&scope);
        let (through, recovery, observed): (String, String, i64) = sqlx::query_as(
            "SELECT published_through::text, watermark_recovery::text, observed_ms
             FROM pd_streams WHERE stream_key=$1 AND progress AND NOT erased
               AND baseline_complete AND watermark_recovery >= $2::numeric
               AND watermark_recovery >= COALESCE(recovery_high_water, watermark_recovery)
             FOR SHARE",
        )
        .bind(&key)
        .bind(restored.max(cut.recovery).to_string())
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::Unavailable)?;
        let now: i64 =
            sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp())*1000)::bigint")
                .fetch_one(&mut **tx)
                .await?;
        if observed <= 0 || observed > now || now - observed > 10_000 || observed < floor_ms(&cut)?
        {
            return Err(Error::Unavailable);
        }
        scope.recovery = recovery;
        // Retention strips the race key from expired records. A redacted row
        // could have replaced any earlier race in this subject.
        let rows = sqlx::query(
            "SELECT DISTINCT ON (entity_key) entity_key,kind,payload,expires_ms,occurred_ms,ownership_revision
             FROM pd_records WHERE stream_key=$1 AND scope_key=$2
               AND source_revision <= $3::numeric
               AND source_revision > COALESCE((
                   SELECT max(source_revision) FROM pd_records
                   WHERE stream_key=$1 AND scope_key=$2 AND entity_key=''
                     AND source_revision <= $3::numeric
               ),0)
             ORDER BY entity_key,source_revision DESC LIMIT 4097",
        )
        .bind(&key)
        .bind(store::subject_key(&scope))
        .bind(through)
        .fetch_all(&mut **tx)
        .await?;
        if rows.len() > 4096 {
            return Err(Error::Unavailable);
        }
        let mut values = Vec::new();
        let visible_from = floor_ms(&cut)?;
        let ownership_revision = cut.character_revision.to_string();
        for row in rows {
            if row.try_get::<i64, _>("occurred_ms")? < visible_from
                || row
                    .try_get::<Option<String>, _>("ownership_revision")?
                    .as_ref()
                    != Some(&ownership_revision)
            {
                return Err(Error::Unavailable);
            }
            let kind: String = row.try_get("kind")?;
            if kind == "REMOVE" || row.try_get::<i64, _>("expires_ms")? <= now {
                continue;
            }
            if kind != "UPSERT" {
                return Err(Error::Unavailable);
            }
            let bytes: Vec<u8> = row
                .try_get::<Option<_>, _>("payload")?
                .ok_or(Error::Unavailable)?;
            let value = serde_json::from_slice(&bytes).map_err(|_| Error::Unavailable)?;
            let payload = crate::progress::Payload::decode("bestiary", value, false)
                .map_err(|_| Error::Unavailable)?;
            if !matches!(&payload, crate::progress::Payload::Bestiary(b)
                if b.race_key == row.try_get::<String, _>("entity_key")?)
            {
                return Err(Error::Unavailable);
            }
            values.push(payload);
        }
        Ok(values)
    }

    pub async fn read(
        mut tx: Transaction<'_, Postgres>,
        actor: Uuid,
        character: Uuid,
        inventory_source: &str,
        progress_source: &str,
    ) -> Result<Self, Error> {
        if character.get_version_num() != 7 || character.get_variant() != uuid::Variant::RFC4122 {
            return Err(Error::Invalid);
        }
        store::lock_account(&mut tx, &actor.to_string()).await?;
        shared_restore_fence(&mut tx).await?;
        collection_account(&mut tx, actor).await?;
        shared_issuance_fence(&mut tx).await?;
        let restored = restore_generation(&mut tx).await?;
        let feed = live_feed(&mut tx).await?;
        let epoch = account_epoch_with_feed(&mut tx, actor, &feed).await?;
        require_listed_collection_character(&mut tx, actor, character).await?;
        let cut = collection_cut(&mut tx, actor, character, &feed).await?;
        let mut scope = Scope {
            authority: inventory_source.to_owned(),
            account: actor.to_string(),
            world: Some(cut.world.to_string()),
            character: Some(character.to_string()),
            character_revision: Some(cut.character_revision.to_string()),
            projection_revision: Some(cut.to_projection_revision.to_string()),
            from_projection_revision: Some(cut.from_projection_revision.to_string()),
            epoch: Some(cut.epoch.to_string()),
            recovery: cut.recovery.to_string(),
            family: "ITEMS".to_owned(),
        };
        let inventory_updated_ms = if cut.recovery >= restored {
            sqlx::query_scalar(
                "SELECT h.occurred_ms FROM pd_item_heads h JOIN pd_streams s USING(stream_key)
                 WHERE stream_key=$1 AND NOT s.erased",
            )
            .bind(store::stream_key(&scope))
            .fetch_optional(&mut *tx)
            .await?
        } else {
            None
        };
        scope.authority = progress_source.to_owned();
        scope.epoch = Some(epoch.to_string());
        scope.family = "bestiary".to_owned();
        // G-11 watermarks are account-wide, so this is a feed timestamp.
        let bestiary_feed_updated_ms = sqlx::query_scalar(
            "SELECT observed_ms FROM pd_streams WHERE stream_key=$1 AND NOT erased
             AND observed_ms > 0 AND watermark_recovery >= $2::numeric
             AND watermark_recovery >= COALESCE(recovery_high_water, watermark_recovery)",
        )
        .bind(store::stream_key(&scope))
        .bind(restored.max(cut.recovery).to_string())
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Self {
            inventory_updated_ms,
            bestiary_feed_updated_ms,
        })
    }
}

async fn collection_account(db: &mut PgConnection, actor: Uuid) -> Result<(), Error> {
    let eligible: Option<bool> = sqlx::query_scalar(
        "SELECT status='active' AND email_verified_at IS NOT NULL
         FROM accounts WHERE id=$1 FOR SHARE",
    )
    .bind(actor)
    .fetch_optional(&mut *db)
    .await?;
    if eligible != Some(true) {
        return Err(Error::Denied);
    }
    Ok(())
}

async fn require_listed_collection_character(
    db: &mut PgConnection,
    actor: Uuid,
    character: Uuid,
) -> Result<(), Error> {
    // G-11 (accepted rev. 4), §7: "A valid source empty baseline is distinct from unavailable."
    // Collection's HTTP contract assigns 403 to refusals and 503 to unavailable sources.
    // Both callers prove the roster current under the feed lock before treating absence as
    // denial. A listed character still requires its independent custody cut (G-11 §8).
    let listed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_characters WHERE account_id=$1 AND character_id=$2)",
    )
    .bind(actor)
    .bind(character)
    .fetch_one(&mut *db)
    .await?;
    if !listed {
        return Err(Error::Denied);
    }
    Ok(())
}

async fn collection_cut(
    db: &mut PgConnection,
    actor: Uuid,
    character: Uuid,
    feed: &LiveFeed,
) -> Result<OwnershipCut, Error> {
    let Ownership::Owner(cut) = ownership_with_feed(db, actor, character, feed).await? else {
        return Err(Error::Denied);
    };
    if store::character_deleted(
        db,
        &actor.to_string(),
        &character.to_string(),
        Some(cut.character_revision),
    )
    .await?
    {
        return Err(Error::Denied);
    }
    Ok(cut)
}
