//! Private watch subscriptions. Canonical identities never become public lookup keys.
use oteryn_notify::{EmailTemplate, Locale, Notifications};
use sqlx::PgPool;
use std::{future::Future, pin::Pin, sync::Arc};
use uuid::Uuid;

mod access;
mod deaths;
pub use deaths::register;
pub mod http;
#[cfg(test)]
mod tests;
mod web;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub type PolicyFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Character,
    Guild,
}
impl TargetKind {
    fn key(self) -> &'static str {
        match self {
            Self::Character => "character",
            Self::Guild => "guild",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Online,
    LevelUp,
    Death,
    GuildChange,
}
impl EventKind {
    fn key(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::LevelUp => "level_up",
            Self::Death => "death",
            Self::GuildChange => "guild_change",
        }
    }
}
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    pub target_kind: TargetKind,
    pub target_id: Uuid,
    pub event_kind: EventKind,
}
/// Only accepted projection ingestion may supply event identities; never HTTP callers.
#[derive(Debug, Clone, Copy)]
pub struct Event {
    pub id: Uuid,
    pub character: Uuid,
    pub guild: Option<Uuid>,
    pub kind: EventKind,
}
/// T66 seam: decisions must use current independent privacy and source evidence.
/// Unknown, stale, hidden, ambiguous and unaccepted guild identity states return false.
/// `allowed` also verifies active recipient state, source event identity, guild membership and
/// the character's status/deaths/guild switch for the particular event field.
/// Both event-time disclosure and current disclosure must be allowed. A replay
/// must not disclose an event that was private when it occurred.
/// Implementations must serialize privacy changes with the supplied transaction.
pub trait Policy: std::fmt::Debug + Send + Sync {
    /// Validate active account, token scope, expiry and revocation on every request.
    fn owner<'a>(&'a self, bearer: &'a str) -> PolicyFuture<'a, Option<Uuid>>;
    fn allowed<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        owner: Uuid,
        subscription: Subscription,
        event: Option<Event>,
    ) -> PolicyFuture<'a, bool>;
    fn locale<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        owner: Uuid,
    ) -> PolicyFuture<'a, Locale>;
}
#[derive(Debug)]
pub struct Watches {
    pub pool: PgPool,
    pub enabled: bool,
    pub policy: Arc<dyn Policy>,
}
fn invalid() -> Box<dyn std::error::Error + Send + Sync> {
    "watch unavailable".into()
}
impl Watches {
    fn check(&self, owner: Uuid, s: Subscription) -> Result<()> {
        if !self.enabled || owner.is_nil() || s.target_id.is_nil() {
            return Err(invalid());
        }
        Ok(())
    }
    pub async fn subscribe(&self, owner: Uuid, s: Subscription) -> Result<()> {
        self.check(owner, s)?;
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        lock_subscriptions(&mut tx, owner).await?;
        if !self.policy.allowed(&mut tx, owner, s, None).await? {
            return Err(invalid());
        }
        save_subscription(&mut tx, owner, s).await?;
        tx.commit().await?;
        Ok(())
    }
    /// Removal does not require the target to remain visible.
    pub async fn unsubscribe(&self, owner: Uuid, s: Subscription) -> Result<()> {
        self.check(owner, s)?;
        delete(&self.pool, owner, s).await?;
        Ok(())
    }
    pub async fn list(&self, owner: Uuid) -> Result<Vec<Subscription>> {
        if !self.enabled || owner.is_nil() {
            return Err(invalid());
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let mut result = Vec::new();
        for s in read_subscriptions(&mut tx, owner).await? {
            if self.policy.allowed(&mut tx, owner, s, None).await? {
                result.push(s);
            }
        }
        tx.commit().await?;
        Ok(result)
    }
    /// Retry-safe event fanout. No subject name, ID, event details or link is copied
    /// into durable notifications; their content remains safe after a privacy change.
    pub async fn dispatch(&self, notify: &Notifications, event: Event) -> Result<u64> {
        if !self.enabled
            || event.id.is_nil()
            || event.character.is_nil()
            || event.guild.is_some_and(|id| id.is_nil())
        {
            return Err(invalid());
        }
        let mut tx = self.pool.begin().await?;
        let sent = dispatch_in(
            &mut tx,
            notify,
            event,
            Delivery::Policy(self.policy.as_ref()),
        )
        .await?;
        tx.commit().await?;
        Ok(sent)
    }
}
async fn save_subscription(
    db: &mut sqlx::PgConnection,
    owner: Uuid,
    s: Subscription,
) -> Result<()> {
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM stats_watches WHERE account_id=$1")
        .bind(owner)
        .fetch_one(&mut *db)
        .await?;
    if count >= 100 {
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM stats_watches WHERE account_id=$1 AND target_kind=$2 AND target_id=$3 AND event_kind=$4)")
                .bind(owner).bind(s.target_kind.key()).bind(s.target_id).bind(s.event_kind.key()).fetch_one(&mut *db).await?;
        if !exists {
            return Err(invalid());
        }
    }
    sqlx::query("INSERT INTO stats_watches(account_id,target_kind,target_id,event_kind,created_at,updated_at) VALUES($1,$2,$3,$4,statement_timestamp(),statement_timestamp()) ON CONFLICT DO NOTHING")
            .bind(owner).bind(s.target_kind.key()).bind(s.target_id).bind(s.event_kind.key()).execute(&mut *db).await?;
    Ok(())
}

async fn read_subscriptions(db: &mut sqlx::PgConnection, owner: Uuid) -> Result<Vec<Subscription>> {
    let rows: Vec<(String,Uuid,String)> = sqlx::query_as("SELECT target_kind,target_id,event_kind FROM stats_watches WHERE account_id=$1 ORDER BY created_at,target_id,event_kind LIMIT 100")
            .bind(owner).fetch_all(db).await?;
    rows.into_iter()
        .map(|(target, id, kind)| {
            Ok(serde_json::from_value(
                serde_json::json!({"target_kind":target,"target_id":id,"event_kind":kind}),
            )?)
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Delivery<'a> {
    Policy(&'a dyn Policy),
    /// The source has already checked subject and event evidence in this same
    /// transaction. The final privacy fence must still be validated.
    Death {
        occurred_at: i64,
    },
}

enum Recipient<'a> {
    Policy(&'a dyn Policy),
    Known(Locale),
}

impl<'a> Delivery<'a> {
    fn occurred_at(self) -> Option<i64> {
        match self {
            Self::Policy(_) => None,
            Self::Death { occurred_at } => Some(occurred_at),
        }
    }

    async fn recipient(
        self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        notify: &Notifications,
        owner: Uuid,
        subscription: Subscription,
        event: Event,
    ) -> Result<Option<Recipient<'a>>> {
        match self {
            Self::Policy(policy)
                if policy.allowed(tx, owner, subscription, Some(event)).await? =>
            {
                Ok(Some(Recipient::Policy(policy)))
            }
            Self::Policy(_) => Ok(None),
            Self::Death { .. } => Ok(notify
                .accounts
                .active_verified_in(tx, owner)
                .await?
                .map(|a| Recipient::Known(a.locale))),
        }
    }
}

async fn dispatch_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    notify: &Notifications,
    event: Event,
    delivery: Delivery<'_>,
) -> Result<u64> {
    let mut sent = 0;
    let mut cursor: Option<(Uuid, String, Uuid)> = None;
    loop {
        let rows: Vec<(Uuid,String,Uuid)> = sqlx::query_as("SELECT account_id,target_kind,target_id FROM stats_watches WHERE event_kind=$1 AND ((target_kind='character' AND target_id=$2) OR (target_kind='guild' AND target_id=$3)) AND ($4::uuid IS NULL OR (account_id,target_kind,target_id)>($4,$5,$6)) AND ($7::bigint IS NULL OR created_at < to_timestamp($7 - 1)) ORDER BY account_id,target_kind,target_id LIMIT 100 FOR UPDATE")
            .bind(event.kind.key()).bind(event.character).bind(event.guild).bind(cursor.as_ref().map(|v|v.0)).bind(cursor.as_ref().map(|v|v.1.as_str())).bind(cursor.as_ref().map(|v|v.2)).bind(delivery.occurred_at()).fetch_all(&mut **tx).await?;
        if rows.is_empty() {
            break;
        }
        for (owner, target, id) in rows {
            cursor = Some((owner, target.clone(), id));
            let s = Subscription {
                target_kind: if target == "character" {
                    TargetKind::Character
                } else {
                    TargetKind::Guild
                },
                target_id: id,
                event_kind: event.kind,
            };
            let Some(recipient) = delivery.recipient(tx, notify, owner, s, event).await? else {
                continue;
            };
            let inserted = sqlx::query("INSERT INTO stats_watch_deliveries(account_id,event_id) VALUES($1,$2) ON CONFLICT DO NOTHING")
                .bind(owner).bind(event.id).execute(&mut **tx).await?;
            if inserted.rows_affected() == 0 {
                continue;
            }
            let locale = match recipient {
                Recipient::Policy(policy) => policy.locale(tx, owner).await?,
                Recipient::Known(locale) => locale,
            };
            let (title, body) = message(locale)?;
            notify
                .enqueue(tx, owner, &EmailTemplate::News { title, body })
                .await?;
            sent += 1;
        }
    }
    Ok(sent)
}

async fn lock_subscriptions(
    db: &mut sqlx::PgConnection,
    owner: Uuid,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,70))")
        .bind(owner.to_string())
        .execute(db)
        .await?;
    Ok(())
}

async fn delete<'e>(
    db: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    owner: Uuid,
    subscription: Subscription,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM stats_watches WHERE account_id=$1 AND target_kind=$2 AND target_id=$3 AND event_kind=$4")
        .bind(owner).bind(subscription.target_kind.key()).bind(subscription.target_id)
        .bind(subscription.event_kind.key()).execute(db).await?;
    Ok(())
}

fn message(locale: Locale) -> Result<(String, String)> {
    use fluent_bundle::{FluentResource, concurrent::FluentBundle};
    let (language, source) = match locale {
        Locale::Pl => (
            "pl",
            "title = Obserwowane\nbody = Sprawdź aktualnie publiczne informacje na liście obserwowanych.",
        ),
        Locale::En => (
            "en",
            "title = Watch list\nbody = Check the currently public information in your watch list.",
        ),
    };
    let mut bundle = FluentBundle::new_concurrent(vec![language.parse()?]);
    let resource = FluentResource::try_new(source.into()).map_err(|_| invalid())?;
    bundle.add_resource(resource).map_err(|_| invalid())?;
    let render = |key| -> Result<String> {
        let pattern = bundle
            .get_message(key)
            .and_then(|m| m.value())
            .ok_or_else(invalid)?;
        let mut errors = Vec::new();
        let text = bundle
            .format_pattern(pattern, None, &mut errors)
            .into_owned();
        if !errors.is_empty() {
            return Err(invalid());
        }
        Ok(text)
    };
    Ok((render("title")?, render("body")?))
}
