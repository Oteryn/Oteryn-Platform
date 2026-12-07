use super::*;
use oteryn_identity::accounts::Accounts;
use oteryn_playerdata::{
    authority::CollectionEvidence,
    progress::{Actor, Payload, ProgressStore, ReadScope},
};
use oteryn_world::WorldStore;
use sqlx::{PgPool, Row};

#[derive(Debug, Clone)]
pub struct Collection {
    pool: PgPool,
    world: WorldStore,
    source: BestiarySource,
    flags: Flags,
}
#[derive(Debug, Clone)]
enum BestiarySource {
    Projection(ProgressStore, Option<Ownership>),
    Journal(Option<String>),
}

impl Collection {
    pub fn new(
        pool: PgPool,
        world: WorldStore,
        progress: ProgressStore,
        flags: Flags,
        ownership: Option<Ownership>,
    ) -> Self {
        Self {
            pool,
            world,
            source: BestiarySource::Projection(progress, ownership),
            flags,
        }
    }

    pub(crate) fn with_journal(
        pool: PgPool,
        world: WorldStore,
        source: Option<String>,
        flags: Flags,
    ) -> Self {
        Self {
            pool,
            world,
            source: BestiarySource::Journal(source),
            flags,
        }
    }

    pub(crate) fn with_ownership(mut self, ownership: Ownership) -> Self {
        if let BestiarySource::Projection(_, current) = &mut self.source {
            *current = Some(ownership);
        }
        self
    }

    pub(crate) fn has_bestiary_source(&self) -> bool {
        self.flags.collection
            && match &self.source {
                BestiarySource::Projection(_, authority) => authority.is_some(),
                BestiarySource::Journal(source) => {
                    source.as_ref().is_some_and(|source| !source.is_empty())
                }
            }
    }

    async fn progress(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        account: Uuid,
        character: Uuid,
        now: u64,
    ) -> Result<Vec<Payload>> {
        match &self.source {
            BestiarySource::Journal(Some(source)) => {
                CollectionEvidence::bestiary(tx, account, character, source)
                    .await
                    .map_err(journal_error)
            }
            BestiarySource::Journal(None) | BestiarySource::Projection(_, None) => {
                Err(Error::Unavailable)
            }
            BestiarySource::Projection(store, Some(authority)) => store
                .read_locked(
                    tx,
                    Actor::Owner(account),
                    &ReadScope {
                        account,
                        character: Some(character),
                        family: "bestiary",
                    },
                    authority,
                    now,
                )
                .await
                .map_err(|e| match e {
                    oteryn_playerdata::progress::Error::Denied => Error::Denied,
                    _ => Error::Unavailable,
                }),
        }
    }

    pub(super) async fn published_cards(&self) -> Option<bool> {
        let active = self.world.active_version_id().await.ok().flatten()?;
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM collection_cards c
             JOIN world_entities e
               ON e.kind=c.definition->>'kind' AND e.key=c.definition->>'key'
             JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed
             WHERE e.version_id=$1 AND e.publishable AND c.definition->>'world_version'=$1::uuid::text)",
        )
        .bind(active)
        .fetch_one(&self.pool)
        .await
        .ok()
    }

    fn enabled(&self) -> Result<()> {
        if self.flags.collection {
            Ok(())
        } else {
            Err(Error::Disabled)
        }
    }
    async fn eligible(&self, account: Uuid) -> Result<()> {
        self.enabled()?;
        let account = Accounts {
            pool: self.pool.clone(),
        }
        .find_by_id(account)
        .await?;
        if account.is_some_and(|a| a.status == "active" && a.email_verified_at.is_some()) {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
    async fn lock_account(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        account: Uuid,
    ) -> Result<()> {
        self.enabled()?;
        if let BestiarySource::Journal(Some(source)) = &self.source {
            CollectionEvidence::lock_bestiary(tx, account, source)
                .await
                .map_err(journal_error)?;
        }
        let state: Option<(String, bool)> = sqlx::query_as(
            "SELECT status,email_verified_at IS NOT NULL FROM accounts WHERE id=$1 FOR UPDATE",
        )
        .bind(account)
        .fetch_optional(&mut **tx)
        .await?;
        if state.is_some_and(|(status, verified)| status == "active" && verified) {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
    async fn visible(&self, card: &Card) -> Result<()> {
        card.validate()?;
        let entity = self
            .world
            .get_entity(&card.kind, &card.key)
            .await
            .map_err(|_| Error::Unavailable)?
            .ok_or(Error::Unavailable)?;
        if entity.version_id != card.world_version {
            return Err(Error::Unavailable);
        }
        card.matches_entity(&entity)
    }
    async fn visible_locked(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        card: &Card,
    ) -> Result<()> {
        card.validate()?;
        oteryn_db::mutation_budget(tx).await?;
        let entity = self
            .world
            .get_entity_locked(tx, &card.kind, &card.key)
            .await
            .map_err(|_| Error::Unavailable)?
            .ok_or(Error::Unavailable)?;
        if entity.version_id != card.world_version {
            return Err(Error::Unavailable);
        }
        card.matches_entity(&entity)
    }
    pub(crate) async fn require_locked(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        account: Uuid,
        character: Uuid,
        ids: &[Uuid],
        now: u64,
    ) -> Result<()> {
        self.enabled()?;
        let progress = self.progress(tx, account, character, now).await?;
        // Stable UUID order for overlapping decks. Immutable publications and
        // stream/adapter fences keep all evidence valid through commit.
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        for id in ids {
            let card = self.locked_card(tx, id).await?;
            require_unlocked(card_state(&card, &progress))?;
        }
        Ok(())
    }
    pub(crate) async fn locked_card(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        id: Uuid,
    ) -> Result<Card> {
        let sqlx::types::Json(card): sqlx::types::Json<Card> =
            sqlx::query_scalar("SELECT definition FROM collection_cards WHERE id=$1 FOR SHARE")
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or(Error::Denied)?;
        if card.id != id {
            return Err(Error::Unavailable);
        }
        self.visible_locked(tx, &card).await?;
        Ok(card)
    }
    /// Trusted worker only: the caller verifies the native creature→race, revision,
    /// threshold, bilingual labels and appearance mapping. Immutable publication
    /// prevents changing a card after it has been used by a deck or battle.
    pub async fn publish(&self, card: Card, sprite: Sprite) -> Result<()> {
        self.enabled()?;
        self.visible(&card).await?;
        let report = self
            .world
            .import_report(card.world_version)
            .await
            .map_err(|_| Error::Unavailable)?
            .ok_or(Error::Unavailable)?;
        if report.source_commit != sprite.commit || card.appearance_id != sprite.appearance {
            return Err(Error::Unavailable);
        }
        let mut tx = crate::browser::begin(&self.pool).await?;
        self.visible_locked(&mut tx, &card).await?;
        sqlx::query("INSERT INTO collection_cards(id,definition,sprite) VALUES($1,$2,$3) ON CONFLICT DO NOTHING")
            .bind(card.id).bind(sqlx::types::Json(&card)).bind(&sprite.bytes).execute(&mut *tx).await?;
        let row = sqlx::query("SELECT definition,sprite FROM collection_cards WHERE id=$1")
            .bind(card.id)
            .fetch_one(&mut *tx)
            .await?;
        if row.try_get::<sqlx::types::Json<Card>, _>("definition")?.0 != card
            || row.try_get::<Vec<u8>, _>("sprite")? != sprite.bytes
        {
            return Err(Error::Conflict);
        }
        tx.commit().await?;
        Ok(())
    }
    /// Current owner-only G-11 reads, not historical unlocks retained after sale.
    /// Unknown ownership, baseline, revision, freshness or catalog state denies.
    pub async fn cards(&self, account: Uuid, character: Uuid, now: u64) -> Result<Vec<OwnedCard>> {
        let progress = self.authorized_progress(account, character, now).await?;
        let active = self
            .world
            .active_version_id()
            .await
            .map_err(|_| Error::Unavailable)?
            .ok_or(Error::Unavailable)?;
        let definitions: Vec<(
            sqlx::types::Json<Card>,
            sqlx::types::Json<oteryn_world::Entity>,
        )> = sqlx::query_as(
            "SELECT c.definition,jsonb_build_object(
                    'version_id',e.version_id,'kind',e.kind,'key',e.key,'data',e.data)
                 FROM collection_cards c
                 JOIN world_active_version a ON a.version_id=$1
                 JOIN world_entities e ON e.version_id=a.version_id
                    AND e.kind=c.definition->>'kind' AND e.key=c.definition->>'key'
                 JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed
                 WHERE e.publishable AND c.definition->>'world_version'=$1::uuid::text
                 ORDER BY c.id LIMIT 1001",
        )
        .bind(active)
        .fetch_all(&self.pool)
        .await?;
        if definitions.len() > 1000 {
            return Err(Error::Unavailable);
        }
        let mut cards = Vec::with_capacity(definitions.len());
        for (sqlx::types::Json(card), sqlx::types::Json(entity)) in definitions {
            card.validate()?;
            card.matches_entity(&entity)?;
            let state = card_state(&card, &progress);
            cards.push(OwnedCard { card, state });
        }
        if cards.is_empty() && matches!(self.source, BestiarySource::Journal(_)) {
            return Err(Error::Unavailable);
        }
        Ok(cards)
    }
    async fn authorized_progress(
        &self,
        account: Uuid,
        character: Uuid,
        now: u64,
    ) -> Result<Vec<Payload>> {
        self.eligible(account).await?;
        if character.get_version_num() != 7 {
            return Err(Error::BadInput);
        }
        match &self.source {
            BestiarySource::Projection(store, Some(authority)) => store
                .read(
                    Actor::Owner(account),
                    &ReadScope {
                        account,
                        character: Some(character),
                        family: "bestiary",
                    },
                    authority,
                    now,
                )
                .await
                .map_err(|e| match e {
                    oteryn_playerdata::progress::Error::Denied => Error::Denied,
                    _ => Error::Unavailable,
                }),
            BestiarySource::Projection(_, None) => Err(Error::Unavailable),
            BestiarySource::Journal(_) => {
                let mut tx = crate::browser::begin(&self.pool).await?;
                let progress = self.progress(&mut tx, account, character, now).await?;
                tx.commit().await?;
                Ok(progress)
            }
        }
    }
    pub(super) async fn sample_cards(&self, account: Uuid) -> Result<Vec<Card>> {
        self.eligible(account).await?;
        let definitions: Vec<sqlx::types::Json<Card>> = sqlx::query_scalar(
            "SELECT definition FROM collection_cards WHERE id IN (
                '019a0000-0000-7010-8000-000000000001', '019a0000-0000-7010-8000-000000000002'
             ) ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut cards = Vec::new();
        for sqlx::types::Json(card) in definitions {
            self.visible(&card).await?;
            cards.push(card);
        }
        Ok(cards)
    }
    pub async fn decks(&self, account: Uuid) -> Result<Vec<Deck>> {
        self.eligible(account).await?;
        let rows = sqlx::query("SELECT id,character_id,name,cards FROM collection_decks WHERE account_id=$1 ORDER BY created_at,id").bind(account).fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|r| {
                Ok(Deck {
                    id: r.try_get("id")?,
                    character: r.try_get("character_id")?,
                    name: r.try_get("name")?,
                    cards: r.try_get("cards")?,
                })
            })
            .collect()
    }
    pub async fn save_deck(&self, account: Uuid, deck: Deck, now: u64) -> Result<()> {
        self.save_deck_with_session(account, deck, now, None).await
    }

    pub(super) async fn save_deck_with_session(
        &self,
        account: Uuid,
        deck: Deck,
        now: u64,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<()> {
        self.enabled()?;
        valid_deck(&deck.name, &deck.cards)?;
        if deck.id.get_version_num() != 7 {
            return Err(Error::BadInput);
        }
        let owned = self.cards(account, deck.character, now).await?;
        require_cards(&owned, &deck.cards)?;
        let mut tx = crate::browser::begin(&self.pool).await?;
        // Lock the owning account, serializing quota checks, edits and battle starts.
        self.lock_account(&mut tx, account).await?;
        self.require_locked(&mut tx, account, deck.character, &deck.cards, now)
            .await?;
        let owner: Option<Uuid> =
            sqlx::query_scalar("SELECT account_id FROM collection_decks WHERE id=$1")
                .bind(deck.id)
                .fetch_optional(&mut *tx)
                .await?;
        if owner.is_some_and(|o| o != account) {
            return Err(Error::Denied);
        }
        if owner.is_none() {
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM collection_decks WHERE account_id=$1")
                    .bind(account)
                    .fetch_one(&mut *tx)
                    .await?;
            if count >= 5 {
                return Err(Error::Conflict);
            }
        }
        let changed = sqlx::query("INSERT INTO collection_decks(id,account_id,character_id,name,cards) VALUES($1,$2,$3,$4,$5) ON CONFLICT(id) DO UPDATE SET character_id=$3,name=$4,cards=$5,updated_at=now() WHERE collection_decks.account_id=$2")
            .bind(deck.id).bind(account).bind(deck.character).bind(deck.name).bind(deck.cards).execute(&mut *tx).await?;
        if changed.rows_affected() != 1 {
            return Err(Error::Denied);
        }
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(())
    }
    pub async fn start(&self, account: Uuid, deck_id: Uuid, now: u64) -> Result<Uuid> {
        self.start_with_session(account, deck_id, now, None).await
    }

    pub(super) async fn start_with_session(
        &self,
        account: Uuid,
        deck_id: Uuid,
        now: u64,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<Uuid> {
        self.eligible(account).await?;
        let deck = self
            .decks(account)
            .await?
            .into_iter()
            .find(|d| d.id == deck_id)
            .ok_or(Error::Denied)?;
        let cards = self.cards(account, deck.character, now).await?;
        let player = require_cards(&cards, &deck.cards)?;
        // Symmetric mirrored encounter: no purchases, loot, ratings or currency.
        let enemy = player.clone();
        let seed = getrandom::u64().map_err(|_| Error::Unavailable)?;
        let battle = Battle::new(player, enemy, seed)?;
        let id = Uuid::now_v7();
        let mut tx = crate::browser::begin(&self.pool).await?;
        self.lock_account(&mut tx, account).await?;
        let current: (Uuid,Vec<Uuid>) = sqlx::query_as("SELECT character_id,cards FROM collection_decks WHERE id=$1 AND account_id=$2 FOR UPDATE").bind(deck_id).bind(account).fetch_optional(&mut *tx).await?.ok_or(Error::Conflict)?;
        if current.0 != deck.character || current.1 != deck.cards {
            return Err(Error::Conflict);
        }
        self.require_locked(&mut tx, account, deck.character, &deck.cards, now)
            .await?;
        let recent: i64 = sqlx::query_scalar("SELECT count(*) FROM collection_battles WHERE account_id=$1 AND created_at > clock_timestamp() - interval '1 hour'").bind(account).fetch_one(&mut *tx).await?;
        if recent >= 30 {
            return Err(Error::Conflict);
        }
        let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM collection_battles WHERE account_id=$1 AND state->>'outcome'='active')").bind(account).fetch_one(&mut *tx).await?;
        if active {
            return Err(Error::Conflict);
        }
        sqlx::query("INSERT INTO collection_battles(id,account_id,character_id,deck_id,state) VALUES($1,$2,$3,$4,$5)").bind(id).bind(account).bind(deck.character).bind(deck_id).bind(sqlx::types::Json(battle)).execute(&mut *tx).await?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(id)
    }
    pub async fn battle(&self, account: Uuid, id: Uuid, now: u64) -> Result<Battle> {
        self.eligible(account).await?;
        let (character, state): (Uuid, sqlx::types::Json<Battle>) = sqlx::query_as(
            "SELECT character_id,state FROM collection_battles WHERE id=$1 AND account_id=$2",
        )
        .bind(id)
        .bind(account)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Denied)?;
        self.validate_battle(account, character, &state.0, now)
            .await?;
        Ok(state.0)
    }
    async fn validate_battle(
        &self,
        account: Uuid,
        character: Uuid,
        state: &Battle,
        now: u64,
    ) -> Result<()> {
        let cards = self.cards(account, character, now).await?;
        require_cards(
            &cards,
            &state.player.iter().map(|f| f.card).collect::<Vec<_>>(),
        )?;
        Ok(())
    }
    pub async fn turn(
        &self,
        account: Uuid,
        id: Uuid,
        expected: u32,
        action: Action,
        now: u64,
    ) -> Result<()> {
        self.turn_with_session(account, id, expected, action, now, None)
            .await
    }

    pub(super) async fn turn_with_session(
        &self,
        account: Uuid,
        id: Uuid,
        expected: u32,
        action: Action,
        now: u64,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<()> {
        // Check ownership and freshness before exposing or changing any private state.
        let checked = self.battle(account, id, now).await?;
        let mut tx = crate::browser::begin(&self.pool).await?;
        self.lock_account(&mut tx, account).await?;
        let sqlx::types::Json(mut state): sqlx::types::Json<Battle> = sqlx::query_scalar(
            "SELECT state FROM collection_battles WHERE id=$1 AND account_id=$2 FOR UPDATE",
        )
        .bind(id)
        .bind(account)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Denied)?;
        if checked.player.iter().map(|f| f.card).collect::<Vec<_>>()
            != state.player.iter().map(|f| f.card).collect::<Vec<_>>()
        {
            return Err(Error::Conflict);
        }
        let character: Uuid = sqlx::query_scalar(
            "SELECT character_id FROM collection_battles WHERE id=$1 AND account_id=$2",
        )
        .bind(id)
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
        self.require_locked(
            &mut tx,
            account,
            character,
            &state.player.iter().map(|f| f.card).collect::<Vec<_>>(),
            now,
        )
        .await?;
        state.advance(expected, action)?;
        sqlx::query(
            "UPDATE collection_battles SET state=$3,updated_at=now() WHERE id=$1 AND account_id=$2",
        )
        .bind(id)
        .bind(account)
        .bind(sqlx::types::Json(state))
        .execute(&mut *tx)
        .await?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(())
    }
    pub async fn sprite(
        &self,
        account: Uuid,
        character: Uuid,
        id: Uuid,
        now: u64,
    ) -> Result<Vec<u8>> {
        self.authorized_progress(account, character, now).await?;
        let active = self
            .world
            .active_version_id()
            .await
            .map_err(|_| Error::Unavailable)?
            .ok_or(Error::Unavailable)?;
        let (sqlx::types::Json(card), sprite): (sqlx::types::Json<Card>, Vec<u8>) = sqlx::query_as(
            "SELECT definition,sprite FROM collection_cards
                 WHERE id=$1 AND definition->>'world_version'=$2",
        )
        .bind(id)
        .bind(active.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Denied)?;
        card.validate()?;
        let entity = self
            .world
            .get_entity(&card.kind, &card.key)
            .await
            .map_err(|_| Error::Unavailable)?
            .filter(|entity| entity.version_id == card.world_version)
            .ok_or(Error::Denied)?;
        card.matches_entity(&entity)?;
        Ok(sprite)
    }
}
fn require_cards(cards: &[OwnedCard], ids: &[Uuid]) -> Result<Vec<Fighter>> {
    valid_deck("deck", ids)?;
    ids.iter()
        .map(|id| {
            let owned = cards
                .iter()
                .find(|c| c.card.id == *id)
                .ok_or(Error::Denied)?;
            require_unlocked(owned.state)?;
            Ok(owned.card.fighter())
        })
        .collect()
}
impl Collection {
    /// Private resume link; the actual battle still revalidates its source.
    pub async fn active_battle(&self, account: Uuid, character: Uuid) -> Result<Option<Uuid>> {
        self.find_active_battle(account, Some(character)).await
    }
    pub(super) async fn find_active_battle(
        &self,
        account: Uuid,
        character: Option<Uuid>,
    ) -> Result<Option<Uuid>> {
        self.eligible(account).await?;
        Ok(sqlx::query_scalar(
            "SELECT id FROM collection_battles WHERE account_id=$1
             AND ($2::uuid IS NULL OR character_id=$2) AND state->>'outcome'='active'",
        )
        .bind(account)
        .bind(character)
        .fetch_optional(&self.pool)
        .await?)
    }
    /// Owner-only cleanup remains possible after a source is retired or a
    /// character is transferred. It exposes no history and grants no rewards.
    pub async fn forfeit(&self, account: Uuid, id: Uuid) -> Result<Uuid> {
        self.forfeit_with_session(account, id, None).await
    }

    pub(super) async fn forfeit_with_session(
        &self,
        account: Uuid,
        id: Uuid,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<Uuid> {
        self.eligible(account).await?;
        let mut tx = crate::browser::begin(&self.pool).await?;
        self.lock_account(&mut tx, account).await?;
        let character = sqlx::query_scalar("UPDATE collection_battles SET state=jsonb_set(state,'{outcome}','\"defeat\"'),updated_at=now() WHERE id=$1 AND account_id=$2 AND state->>'outcome'='active' RETURNING character_id").bind(id).bind(account).fetch_optional(&mut *tx).await?.ok_or(Error::Denied)?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(character)
    }
}

impl Collection {
    pub async fn delete_deck(&self, account: Uuid, id: Uuid) -> Result<Uuid> {
        self.delete_deck_with_session(account, id, None).await
    }

    pub(super) async fn delete_deck_with_session(
        &self,
        account: Uuid,
        id: Uuid,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<Uuid> {
        self.eligible(account).await?;
        let mut tx = crate::browser::begin(&self.pool).await?;
        self.lock_account(&mut tx, account).await?;
        let character = sqlx::query_scalar(
            "DELETE FROM collection_decks WHERE id=$1 AND account_id=$2 RETURNING character_id",
        )
        .bind(id)
        .bind(account)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Denied)?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(character)
    }
    pub async fn battle_character(&self, account: Uuid, id: Uuid) -> Result<Uuid> {
        self.eligible(account).await?;
        sqlx::query_scalar(
            "SELECT character_id FROM collection_battles WHERE id=$1 AND account_id=$2",
        )
        .bind(id)
        .bind(account)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Denied)
    }
}

fn card_state(card: &Card, progress: &[Payload]) -> CardState {
    progress
        .iter()
        .find_map(|p| match p {
            Payload::Bestiary(b)
                if b.race_key == card.race_key
                    && b.race_definition_revision == card.race_revision
                    && b.final_kill_threshold == card.final_kill_threshold =>
            {
                Some(if b.kill_count >= b.final_kill_threshold {
                    CardState::Unlocked
                } else {
                    CardState::Locked
                })
            }
            _ => None,
        })
        .unwrap_or(CardState::Unavailable)
}

fn require_unlocked(state: CardState) -> Result<()> {
    match state {
        CardState::Unlocked => Ok(()),
        CardState::Locked => Err(Error::Denied),
        CardState::Unavailable => Err(Error::Unavailable),
    }
}

pub(super) fn journal_error(error: oteryn_playerdata::store::Error) -> Error {
    use oteryn_playerdata::store::Error as JournalError;
    match error {
        JournalError::Invalid => Error::BadInput,
        JournalError::Denied => Error::Denied,
        JournalError::Conflict | JournalError::Unavailable => Error::Unavailable,
    }
}
