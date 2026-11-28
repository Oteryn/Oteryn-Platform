//! Watch observations from the normalized G-4 death feed.
use super::{Delivery, Event, EventKind, Locale, Notifications, Result, TargetKind, Uuid};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, types::Json};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(super) struct Source {
    pub(super) game: String,
    pub(super) ownership: String,
}

impl Source {
    pub(super) fn configured() -> Option<(Self, oteryn_notify::Unsubscribe)> {
        let on = |key| std::env::var(key).as_deref() == Ok("true");
        if !oteryn_core::restricted_environment(|key| std::env::var(key).ok())
            || ![
                "PORTAL_STATS_WATCHES_ENABLED",
                "PORTAL_STATS_WATCHES_G4_QUALIFIED",
                "PORTAL_PUBLIC_PROJECTIONS_ENABLED",
                "PORTAL_DEATHS_V2_INGEST_ENABLED",
                "OTERYN_CHARACTER_PROFILES_ENABLED",
                "OTERYN_LCFA_ENABLED",
            ]
            .into_iter()
            .all(on)
        {
            return None;
        }
        let game = std::env::var("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").ok()?;
        let ownership = std::env::var("OTERYN_LCFA_SOURCE_AUTHORITY").ok()?;
        let valid = |value: &str| {
            (1..=128).contains(&value.len())
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        };
        if !valid(&game) || !valid(&ownership) || game == "staging-sample" {
            return None;
        }
        let unsubscribe = oteryn_notify::Unsubscribe::configured().ok()?;
        Some((Self { game, ownership }, unsubscribe))
    }
}

#[derive(Debug)]
pub(super) struct Job {
    pub(super) notify: Notifications,
    pub(super) source: Source,
}
/// Wire the job only when watches and independently qualified G-4 output are enabled.
pub fn register(
    pool: &PgPool,
    schedule: impl FnOnce(Arc<dyn oteryn_db::outbox::Cleanup>) -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    let Some((source, unsubscribe)) = Source::configured() else {
        return Ok(());
    };
    let notify = Notifications {
        pool: pool.clone(),
        accounts: Arc::new(Recipients(pool.clone())),
        unsubscribe,
    };
    schedule(Arc::new(Job { notify, source }))
}

#[derive(Debug)]
pub(super) struct Recipients(pub(super) PgPool);

async fn recipient<'e>(
    db: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    id: Uuid,
) -> oteryn_notify::Result<Option<oteryn_notify::Account>> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT email,locale FROM accounts WHERE id=$1 AND status='active'
         AND email_verified_at IS NOT NULL AND locale IN ('en','pl')",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(email, locale)| oteryn_notify::Account {
        email,
        locale: if locale == "pl" {
            Locale::Pl
        } else {
            Locale::En
        },
    }))
}

impl oteryn_notify::AccountState for Recipients {
    fn active_verified(
        &self,
        id: Uuid,
    ) -> oteryn_notify::NotifyFuture<'_, Option<oteryn_notify::Account>> {
        Box::pin(recipient(&self.0, id))
    }

    fn active_verified_in<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        id: Uuid,
    ) -> oteryn_notify::NotifyFuture<'a, Option<oteryn_notify::Account>> {
        Box::pin(recipient(&mut **tx, id))
    }
}

#[derive(Clone, Copy)]
pub(super) enum Clock {
    Database,
    #[cfg(test)]
    Fixed(i64),
}

impl Clock {
    async fn now(self, db: &mut PgConnection) -> Result<i64> {
        match self {
            Self::Database => db_now(db).await,
            #[cfg(test)]
            Self::Fixed(now) => Ok(now),
        }
    }
}

impl Job {
    pub(super) async fn poll(&self, clock: Clock) -> Result<()> {
        let targets: Vec<Uuid> = sqlx::query_scalar(
            "SELECT c.character_id FROM stats_watch_death_cursors c
             WHERE EXISTS (SELECT 1 FROM stats_watches w WHERE w.event_kind='death'
                           AND w.target_kind='character' AND w.target_id=c.character_id)
             ORDER BY c.checked_at,c.character_id LIMIT 64",
        )
        .fetch_all(&self.notify.pool)
        .await?;
        let mut failed = false;
        for character in targets {
            if self.process(character, clock).await.is_err() {
                // Keep a failing target from monopolizing the head of the poll.
                // Its source checkpoint remains intact for the next attempt.
                sqlx::query("UPDATE stats_watch_death_cursors SET checked_at=clock_timestamp() WHERE character_id=$1")
                    .bind(character).execute(&self.notify.pool).await?;
                failed = true;
            }
        }
        if failed {
            return Err("watch transition transaction failed".into());
        }
        Ok(())
    }

    async fn process(&self, character: Uuid, clock: Clock) -> Result<()> {
        let mut tx = self.notify.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let previous = sqlx::query_scalar::<_, Option<Json<Checkpoint>>>(
            "SELECT checkpoint FROM stats_watch_death_cursors
             WHERE character_id=$1 FOR UPDATE SKIP LOCKED",
        )
        .bind(character)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(previous) = previous else {
            return Ok(());
        };
        let privacy = lock_evidence(&mut tx).await?;
        let now = clock.now(&mut tx).await?;
        let evidence = self
            .source
            .current(&mut tx, character, now, privacy, true)
            .await?;
        let fresh_through = evidence.as_ref().map(|cut| cut.through);
        let checkpoint = match evidence {
            Some(cut) if cut.observed <= cut.through => {
                let continuous = previous.as_ref().filter(|p| {
                    p.stamp == cut.stamp && (p.through..=p.through + 29).contains(&cut.through)
                });
                let since = continuous.map_or(now, |p| p.since);
                if let Some(prior) = continuous {
                    for death in cut.deaths.0 {
                        let occurred_at: i64 = death.occurred_at.parse()?;
                        if occurred_at <= prior.through
                            || occurred_at <= since + 1
                            || occurred_at > cut.observed
                        {
                            continue;
                        }
                        let event = Event {
                            id: occurrence_key(character, death.death_occurrence_id),
                            character,
                            guild: None,
                            kind: EventKind::Death,
                        };
                        super::dispatch_in(
                            &mut tx,
                            &self.notify,
                            event,
                            Delivery::Death { occurred_at },
                        )
                        .await?;
                    }
                }
                Some(Json(Checkpoint {
                    through: cut.through,
                    since,
                    stamp: cut.stamp,
                }))
            }
            // A snapshot ahead of its watermark is pending. Keep the previous
            // qualified checkpoint until completeness catches up.
            Some(cut) => previous.filter(|p| p.stamp == cut.stamp),
            None => None,
        };
        validate_privacy(&mut tx, privacy).await?;
        if let Some(through) = fresh_through
            && clock.now(&mut tx).await? - through > 29
        {
            return Err(super::invalid());
        }
        sqlx::query("UPDATE stats_watch_death_cursors SET checkpoint=$2,checked_at=clock_timestamp() WHERE character_id=$1")
            .bind(character).bind(checkpoint).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}
impl oteryn_db::outbox::Cleanup for Job {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async {
            self.poll(Clock::Database)
                .await
                .map_err(|_| "watch transition poll failed".into())
        })
    }
}

fn occurrence_key(character: Uuid, occurrence: Uuid) -> Uuid {
    // Occurrence IDs are unique within a character, including across epochs.
    let mut digest = Sha256::new();
    digest.update(b"stats-watches:g4:death");
    digest.update(character.as_bytes());
    digest.update(occurrence.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest.finalize()[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

#[derive(Deserialize, Serialize)]
struct Checkpoint {
    through: i64,
    since: i64,
    stamp: serde_json::Value,
}

#[derive(Deserialize)]
struct Death {
    death_occurrence_id: Uuid,
    occurred_at: String,
}

#[derive(sqlx::FromRow)]
struct Cut {
    through: i64,
    observed: i64,
    stamp: serde_json::Value,
    deaths: Json<Vec<Death>>,
}

pub(super) async fn db_now(db: &mut PgConnection) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(db)
            .await?,
    )
}

pub(super) async fn lock_evidence(db: &mut PgConnection) -> Result<i64> {
    // Character commands hold the exclusive ownership fence. LCFA and public
    // projection writers serialize on their respective feed rows.
    sqlx::query("SELECT pg_advisory_xact_lock_shared(22005160000)")
        .execute(&mut *db)
        .await?;
    sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR SHARE")
        .fetch_one(&mut *db)
        .await?;
    sqlx::query("SELECT id FROM public_projection_state WHERE id=1 FOR SHARE")
        .fetch_one(&mut *db)
        .await?;
    Ok(
        sqlx::query_scalar("SELECT revision FROM community_privacy_revision WHERE id=1")
            .fetch_one(db)
            .await?,
    )
}

pub(super) async fn validate_privacy(db: &mut PgConnection, expected: i64) -> Result<()> {
    // Take this last: preference writers acquire their account and ownership
    // locks before advancing the revision. A changed cut rolls back all effects.
    let actual: i64 =
        sqlx::query_scalar("SELECT revision FROM community_privacy_revision WHERE id=1 FOR SHARE")
            .fetch_one(db)
            .await?;
    if actual != expected {
        return Err(super::invalid());
    }
    Ok(())
}

impl Source {
    pub(super) async fn visible(
        &self,
        db: &mut PgConnection,
        watch: super::Subscription,
        now: i64,
        privacy: i64,
    ) -> Result<bool> {
        Ok(watch.target_kind == TargetKind::Character
            && watch.event_kind == EventKind::Death
            && self
                .current(db, watch.target_id, now, privacy, false)
                .await?
                .is_some())
    }

    async fn current(
        &self,
        db: &mut PgConnection,
        character: Uuid,
        now: i64,
        privacy: i64,
        include_deaths: bool,
    ) -> Result<Option<Cut>> {
        Ok(sqlx::query_as(include_str!("death_source.sql"))
            .bind(character)
            .bind(&self.game)
            .bind(&self.ownership)
            .bind(now)
            .bind(privacy)
            .bind(include_deaths)
            .fetch_optional(db)
            .await?)
    }
}
