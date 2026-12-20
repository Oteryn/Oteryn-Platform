//! Owner journal sections for the account-export consumer.
//!
//! The consumer resolves the account from fresh authentication and applies
//! CSRF, the account-wide quota, audit and private delivery. Assemble on each
//! request so the family readers prove their current cuts and retention floors.
use crate::{
    authority::{self, DbClock, JournalLoginAuthority, progress_read::read_character_progress},
    hunts::{Filter, JOURNAL_PAGE_SIZE, MAX_HUNT_OFFSET, Source, journal::Journal},
    logins::{self, Logins},
    store::{self, Freshness, TrustedTime, http::Clock},
};
use oteryn_identity::AccountId;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{collections::BTreeMap, fmt, sync::Arc};
use uuid::Uuid;

pub const ENABLED: &str = "OTERYN_PLAYERDATA_JOURNAL_EXPORT_ENABLED";

const CHARACTER_LIMIT: i64 = 16;
const CHARACTER_FAMILIES: [&str; 4] = ["skill_history", "stamina", "pvp", "skull"];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("journal export disabled")]
    Disabled,
    #[error("journal export denied")]
    Denied,
    #[error("journal export unavailable")]
    Unavailable,
}

struct Settings {
    enabled: bool,
    hunts_read: bool,
    hunts_source: String,
    progress_read: bool,
    login_read: bool,
    progress: crate::journal::Settings,
    /// Serialized bytes the hunt and rare-drop records may use in one export.
    hunts_budget: usize,
}

/// Half of the identity download limit (16 MiB), so the other families still fit.
const HUNTS_EXPORT_BYTES: usize = 8 * 1024 * 1024;

impl Settings {
    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let enabled = |name| get(name).as_deref() == Some("true");
        Self {
            enabled: enabled(ENABLED),
            hunts_read: enabled("OTERYN_PLAYERDATA_HUNTS_READ"),
            hunts_source: crate::sessions::Settings::from_lookup(&get).source,
            progress_read: enabled("OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED"),
            login_read: enabled("OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED"),
            progress: crate::journal::Settings::from_lookup(&get),
            hunts_budget: HUNTS_EXPORT_BYTES,
        }
    }
}

#[derive(Clone, Copy, Default, Serialize)]
#[serde(rename_all = "snake_case")]
enum Availability {
    Available,
    Stale,
    Gap,
    Partial,
    #[default]
    Unavailable,
}

#[derive(Default, Serialize)]
struct Section {
    availability: Availability,
    records: Vec<Value>,
}

type Families = BTreeMap<&'static str, Section>;

/// Bounded owner projections with an explicit availability label per family.
#[derive(Serialize)]
pub struct JournalExport {
    schema_version: u8,
    g9: Families,
    g10: Families,
    g11: Families,
}

impl fmt::Debug for JournalExport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JournalExport").finish_non_exhaustive()
    }
}

fn unavailable(families: impl IntoIterator<Item = &'static str>) -> Families {
    families
        .into_iter()
        .map(|name| (name, Section::default()))
        .collect()
}

/// Build the journal section for the consumer's authenticated owner account.
/// Family readers use their own transactions. Call before acquiring owner or
/// journal locks for the consumer's delivery transaction.
/// Uses the recent owner pages for G-9 and logins, and at most 16 roster
/// candidates with up to 200 published observations per character and family.
pub async fn assemble(pool: &PgPool, owner: AccountId) -> Result<JournalExport, Error> {
    assemble_from_lookup(pool, owner, |key| std::env::var(key).ok()).await
}

pub(crate) async fn assemble_from_lookup(
    pool: &PgPool,
    owner: AccountId,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<JournalExport, Error> {
    assemble_with(pool, owner, &Settings::from_lookup(lookup)).await
}

/// Adapt qualified owner sections to the identity download format.
pub async fn export_snapshot(
    pool: &PgPool,
    owner: AccountId,
) -> Result<oteryn_identity::export::JournalSnapshot, Error> {
    let export = assemble(pool, owner).await?;
    let sections = |families| serde_json::to_value(families).map_err(|_| Error::Unavailable);
    Ok(oteryn_identity::export::JournalSnapshot {
        g9: sections(export.g9)?,
        g10: sections(export.g10)?,
        g11: sections(export.g11)?,
    })
}

async fn assemble_with(
    pool: &PgPool,
    owner: AccountId,
    settings: &Settings,
) -> Result<JournalExport, Error> {
    if !settings.enabled {
        return Err(Error::Disabled);
    }
    check_owner(pool, owner).await?;
    let time = DbClock::new(pool.clone())
        .trusted_time()
        .await
        .ok()
        .filter(|time| time.uncertainty_ms <= 5_000);
    let g9 = sessions(pool, owner, settings, time).await;
    let g11 = progress(pool, owner, settings, time).await;
    check_owner(pool, owner).await?;
    Ok(JournalExport {
        schema_version: 1,
        g9,
        // JournalEvidence requires an accepted baseline and catalogue mapping
        // before the G-10 owner projection can expose any inventory or history.
        g10: unavailable(["items", "bank", "market", "player_trade"]),
        g11,
    })
}

async fn check_owner(pool: &PgPool, owner: AccountId) -> Result<(), Error> {
    let eligible: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND status='active'
                        AND email_verified_at IS NOT NULL)
            AND NOT EXISTS(SELECT 1 FROM pd_erasure_jobs WHERE account_id=$1::uuid::text
                           AND character_id IS NULL)
            AND NOT EXISTS(SELECT 1 FROM pd_deleted_scopes WHERE scope_digest=$2)",
    )
    .bind(owner)
    .bind(store::scope_digest(&owner.to_string(), None))
    .fetch_one(pool)
    .await
    .map_err(|_| Error::Unavailable)?;
    if !eligible {
        return Err(Error::Denied);
    }
    Ok(())
}

#[derive(PartialEq, Eq, sqlx::FromRow)]
struct SessionCut {
    stream_generation: Uuid,
    recovery: String,
    retention_floor: String,
    applied: String,
    gap: bool,
}

// Read only stream availability metadata. The hunt projection itself rechecks
// ownership and erasure and produces the facts from the reconciled prefix.
async fn session_cut(pool: &PgPool, owner: AccountId, source: &str) -> Option<SessionCut> {
    let mut tx = pool.begin().await.ok()?;
    authority::shared_restore_fence(&mut tx).await.ok()?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1,73))")
        .bind(owner.to_string())
        .execute(&mut *tx)
        .await
        .ok()?;
    let cut: SessionCut = sqlx::query_as(
        "SELECT stream_generation, recovery_generation::text AS recovery,
                retention_floor::text, applied_through::text AS applied,
                highest_seen > stored_through AS gap
         FROM pd_g9_streams WHERE source_authority=$1 AND account_id=$2 AND admitted
         AND NOT blocked AND NOT conflicted AND applied_through >= retention_floor FOR SHARE",
    )
    .bind(source)
    .bind(owner)
    .fetch_optional(&mut *tx)
    .await
    .ok()??;
    let recovery = authority::session_fence(&mut tx, owner).await.ok()?;
    if cut.recovery.parse::<u64>().ok()? < recovery {
        return None;
    }
    tx.commit().await.ok()?;
    Some(cut)
}

async fn sessions(
    pool: &PgPool,
    owner: AccountId,
    settings: &Settings,
    time: Option<TrustedTime>,
) -> Families {
    let result = async {
        let now = i64::try_from(time?.unix_ms / 1000).ok()?;
        let source = &settings.hunts_source;
        if !settings.hunts_read || source.is_empty() {
            return None;
        }
        let cut = session_cut(pool, owner, source).await?;
        let journal = Journal {
            pool: pool.clone(),
            source: source.clone(),
        };
        let mut sessions = Vec::new();
        let mut drops = Vec::new();
        let mut used = 0_usize;
        let mut filter = Filter::default();
        let truncated = 'pages: loop {
            let (page, more) = journal.read_page(owner, now, &filter, &[]).await.ok()?;
            for hunt in page {
                let (session, hunt_drops) = export_hunt(hunt);
                let size = serde_json::to_vec(&session).ok()?.len()
                    + hunt_drops
                        .iter()
                        .map(|drop| serde_json::to_vec(drop).map(|bytes| bytes.len()))
                        .sum::<Result<usize, _>>()
                        .ok()?;
                // Stop before the download limit; the section is marked partial.
                if size > settings.hunts_budget.saturating_sub(used) {
                    break 'pages true;
                }
                used += size;
                sessions.push(session);
                drops.extend(hunt_drops);
            }
            if !more {
                break false;
            }
            // Offsets count candidates, including those suppressed by ownership checks.
            let next = filter.offset.unwrap_or_default() + JOURNAL_PAGE_SIZE;
            if next > MAX_HUNT_OFFSET {
                break true;
            }
            filter.offset = Some(next);
        };
        if session_cut(pool, owner, source).await? != cut {
            return None;
        }
        Some((
            if cut.gap {
                Availability::Gap
            } else if truncated {
                Availability::Partial
            } else {
                Availability::Available
            },
            sessions,
            drops,
        ))
    }
    .await;
    let Some((availability, sessions, drops)) = result else {
        return unavailable(["hunts", "rare_drops"]);
    };
    [
        (
            "hunts",
            Section {
                availability,
                records: sessions,
            },
        ),
        (
            "rare_drops",
            Section {
                availability,
                records: drops,
            },
        ),
    ]
    .into()
}

/// One hunt as its export session record and rare-drop records.
fn export_hunt(hunt: crate::hunts::journal::Hunt) -> (Value, Vec<Value>) {
    let mut session = hunt.session;
    let session_id = session.session_id;
    for damage in session
        .damage_dealt
        .iter_mut()
        .chain(&mut session.damage_taken)
    {
        if damage.source_kind == Source::Player {
            damage.source_key = None;
        }
    }
    let record = json!({
        "session_id": session_id, "character_id": session.character_id,
        "started_at": session.started_at, "ended_at": session.ended_at,
        "duration_seconds": session.duration_seconds, "experience_gained": session.experience_gained,
        "experience_lost": session.experience_lost, "places": session.places,
        "loot": session.loot, "supplies": session.supplies, "damage_dealt": session.damage_dealt,
        "damage_taken": session.damage_taken, "healing_done": session.healing_done,
        "healing_received": session.healing_received, "monsters_killed": session.monsters_killed
    });
    let drops = hunt.drops.into_iter().flatten().map(|drop| json!({
            "session_id": session_id, "occurred_at": drop.occurred_at, "item_key": drop.item_key,
            "quantity": drop.quantity, "monster_key": drop.monster_key, "place_key": drop.place_key,
            "rarity_rule_key": drop.rarity_rule_key
        }))
    .collect();
    (record, drops)
}

async fn progress(
    pool: &PgPool,
    owner: AccountId,
    settings: &Settings,
    time: Option<TrustedTime>,
) -> Families {
    let mut sections = unavailable(
        oteryn_internal_api::playerdata::PROGRESS_FAMILIES
            .split_whitespace()
            .chain(["house_rent"]),
    );
    let source = &settings.progress.sources.progress;
    let enabled = |family| settings.progress.families.contains(family);
    if !settings.progress_read || source.is_empty() {
        return sections;
    }

    if settings.login_read && enabled("game_login") {
        let logins = Logins {
            pool: pool.clone(),
            flags: logins::Flags {
                progress_read_enabled: true,
                game_login_history_enabled: true,
                ..logins::Flags::default()
            },
            authority: Arc::new(JournalLoginAuthority {
                source: source.clone(),
            }),
        };
        if let Ok(entries) = logins.history(owner).await {
            let availability = freshness(entries.iter().any(|entry| entry.stale));
            let records = entries
                .into_iter()
                .map(|entry| {
                    json!({
                        "login_event_id": entry.login_event_id, "character_id": entry.character,
                        "entered_at": entry.entered_at, "left_at": entry.left_at,
                        "end_reason": entry.end_reason, "stale": entry.stale
                    })
                })
                .collect();
            sections.insert(
                "game_login",
                Section {
                    availability,
                    records,
                },
            );
        }
    }

    if let Some(time) = time
        && CHARACTER_FAMILIES.into_iter().any(enabled)
    {
        // The roster supplies candidates only. The family reader authorizes
        // each character at the current cut before any ID or facts enter JSON.
        let characters: Result<Vec<Uuid>, _> = sqlx::query_scalar(
            "SELECT character_id FROM account_characters WHERE account_id=$1
             ORDER BY character_id LIMIT $2",
        )
        .bind(owner)
        .bind(CHARACTER_LIMIT + 1)
        .fetch_all(pool)
        .await;
        if let Ok(mut characters) = characters {
            let roster_truncated = characters.len() > CHARACTER_LIMIT as usize;
            characters.truncate(CHARACTER_LIMIT as usize);
            for family in CHARACTER_FAMILIES
                .into_iter()
                .filter(|family| enabled(family))
            {
                let mut section =
                    character_progress(pool, owner, source, family, &characters, time).await;
                if roster_truncated && !matches!(section.availability, Availability::Unavailable) {
                    section.availability = Availability::Partial;
                }
                sections.insert(family, section);
            }
        }
    }
    sections
}

async fn character_progress(
    pool: &PgPool,
    owner: AccountId,
    source: &str,
    family: &str,
    characters: &[Uuid],
    time: TrustedTime,
) -> Section {
    let mut section = Section::default();
    let mut qualified = 0;
    let mut stale = false;
    for &character in characters {
        let Ok((state, observations)) =
            read_character_progress(pool, owner, character, source, family, time).await
        else {
            continue;
        };
        let subject_stale = state == Freshness::Stale;
        for observation in observations {
            let Some(facts) = progress_facts(family, observation.payload) else {
                return Section::default();
            };
            section.records.push(json!({
                "character_id": character, "occurred_at_unix_ms": observation.occurred_ms,
                "stale": subject_stale, "facts": facts
            }));
        }
        qualified += 1;
        stale |= subject_stale;
    }
    section.availability = if qualified == 0 {
        Availability::Unavailable
    } else if qualified < characters.len() {
        Availability::Partial
    } else {
        freshness(stale)
    };
    section
}

fn freshness(stale: bool) -> Availability {
    if stale {
        Availability::Stale
    } else {
        Availability::Available
    }
}

fn progress_facts(family: &str, payload: oteryn_internal_api::canonical::Value) -> Option<Value> {
    let payload = serde_json::to_value(payload).ok()?;
    match family {
        "skill_history" => {
            let crate::progress::Payload::Skills(history) =
                crate::progress::Payload::decode(family, payload, false).ok()?
            else {
                return None;
            };
            Some(json!({ "skills": history.skills }))
        }
        "stamina" => {
            let minutes = payload.get("stamina_minutes")?.as_u64()?;
            (minutes <= 2520).then(|| json!({ "stamina_minutes": minutes }))
        }
        "pvp" => {
            let event: crate::deaths::Pvp = serde_json::from_value(payload).ok()?;
            Some(json!({
                "role": event.role, "justification": event.justification, "points_milli": event.points_milli
            }))
        }
        "skull" => {
            let state: crate::deaths::Skull = serde_json::from_value(payload).ok()?;
            serde_json::to_value(state).ok()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
