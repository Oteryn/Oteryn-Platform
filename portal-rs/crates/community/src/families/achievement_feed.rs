//! Private application boundary for G-4. All evidence is read from Platform storage.
use super::{Family, ServingConfig, now, storage, wire};
use oteryn_playerdata::authority::{Ownership, OwnershipCut, ownership};
use serde::{Deserialize, Deserializer, Serialize, de};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

const MAX_BYTES: usize = 262_144;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "completeness", rename_all = "lowercase", deny_unknown_fields)]
pub enum ReadContract {
    Complete {
        #[serde(deserialize_with = "version")]
        contract_version: u8,
        #[serde(deserialize_with = "uuid_v7")]
        character_id: Uuid,
        #[serde(deserialize_with = "digest")]
        catalogue_revision: String,
        watermark: Watermark,
        #[serde(deserialize_with = "seconds")]
        updated_at: String,
        #[serde(deserialize_with = "coverage")]
        complete_through: String,
        #[serde(deserialize_with = "earned_rows")]
        earned: Vec<Earned>,
    },
    Partial {
        #[serde(deserialize_with = "version")]
        contract_version: u8,
        #[serde(deserialize_with = "uuid_v7")]
        character_id: Uuid,
        #[serde(deserialize_with = "digest")]
        catalogue_revision: String,
        watermark: Watermark,
        #[serde(deserialize_with = "seconds")]
        updated_at: String,
        #[serde(deserialize_with = "coverage")]
        complete_through: String,
    },
    Unavailable {
        #[serde(deserialize_with = "version")]
        contract_version: u8,
        #[serde(deserialize_with = "uuid_v7")]
        character_id: Uuid,
        #[serde(deserialize_with = "Deserialize::deserialize")]
        watermark: Option<Watermark>,
        #[serde(deserialize_with = "nullable_seconds")]
        last_updated_at: Option<String>,
    },
}

impl ReadContract {
    pub fn from_json(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        if bytes.len() > MAX_BYTES {
            return Err(de::Error::custom("achievement feed exceeds its size limit"));
        }
        serde_json::from_slice(bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Watermark {
    #[serde(deserialize_with = "counter")]
    pub epoch: String,
    #[serde(deserialize_with = "counter")]
    pub revision: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Earned {
    #[serde(deserialize_with = "key")]
    pub achievement_id: String,
    #[serde(deserialize_with = "seconds")]
    pub earned_at: String,
}

fn version<'de, D: Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    match u8::deserialize(d)? {
        1 => Ok(1),
        _ => Err(de::Error::custom("unsupported achievement feed version")),
    }
}

fn uuid_v7<'de, D: Deserializer<'de>>(d: D) -> Result<Uuid, D::Error> {
    let value = String::deserialize(d)?;
    if !wire::id(&value) {
        return Err(de::Error::custom("invalid character id"));
    }
    value.parse().map_err(de::Error::custom)
}

fn checked_string<'de, D: Deserializer<'de>>(
    d: D,
    valid: impl FnOnce(&str) -> bool,
) -> Result<String, D::Error> {
    let value = String::deserialize(d)?;
    if valid(&value) {
        Ok(value)
    } else {
        Err(de::Error::custom("invalid achievement feed field"))
    }
}

fn digest<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    checked_string(d, catalogue_digest)
}
fn catalogue_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn counter<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    checked_string(d, |s| wire::decimal(s, 1, u64::MAX).is_ok())
}
fn valid_seconds(value: &str) -> bool {
    wire::decimal(value, 1, i64::MAX as u64).is_ok()
}
fn seconds<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    checked_string(d, valid_seconds)
}
fn nullable_seconds<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(d)?;
    if value.as_deref().is_none_or(valid_seconds) {
        Ok(value)
    } else {
        Err(de::Error::custom("invalid observation time"))
    }
}
fn coverage<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    checked_string(d, |s| wire::decimal(s, 0, i64::MAX as u64).is_ok())
}
fn valid_key(value: &str) -> bool {
    wire::achievement_key(value)
        && value
            .strip_prefix("oteryn:achievement/")
            .is_some_and(|id| id.split('_').all(|part| !part.is_empty()))
}
fn key<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    checked_string(d, valid_key)
}
fn ordered<'a>(keys: impl Iterator<Item = &'a str>) -> bool {
    let mut previous = "";
    for key in keys {
        if key <= previous {
            return false;
        }
        previous = key;
    }
    true
}
fn earned_rows<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Earned>, D::Error> {
    let rows = Vec::<Earned>::deserialize(d)?;
    if rows.len() <= wire::ACHIEVEMENTS && ordered(rows.iter().map(|r| r.achievement_id.as_str())) {
        Ok(rows)
    } else {
        Err(de::Error::custom("invalid earned set"))
    }
}

/// The caller supplies the authenticated owner (or the owner resolved by upstream
/// profile privacy checks) and the server's serving configuration.
#[derive(Debug)]
pub struct ViewerScope<'a> {
    pub account: Uuid,
    pub config: &'a ServingConfig,
}

/// A refusal carries no subject or timing data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    OutsideScope,
    Unavailable,
}

impl From<sqlx::Error> for Refusal {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(Debug)]
pub struct CatalogueEntry {
    pub achievement_id: String,
    pub name: String,
    pub featureable: bool,
}

/// The catalogue and ownership evidence are available to trusted selection callers,
/// outside the serialized private contract.
#[derive(Debug)]
pub struct Evidence {
    pub contract: ReadContract,
    pub catalogue: Vec<CatalogueEntry>,
    pub ownership: OwnershipCut,
    pub last_complete_at: Option<i64>,
}

pub async fn read(
    pool: &PgPool,
    viewer_scope: ViewerScope<'_>,
    character_id: Uuid,
) -> Result<ReadContract, Refusal> {
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let evidence = read_on(&mut tx, viewer_scope, character_id).await?;
    tx.commit().await?;
    Ok(evidence.contract)
}

/// Use inside a transaction to keep the evidence locked through a selection save.
pub async fn read_on(
    tx: &mut PgConnection,
    scope: ViewerScope<'_>,
    character_id: Uuid,
) -> Result<Evidence, Refusal> {
    if !scope.config.permits(Family::Achievements) || !wire::id(&character_id.to_string()) {
        return Err(Refusal::OutsideScope);
    }
    oteryn_db::mutation_budget(tx).await?;
    oteryn_characters::ownership::shared_restore_fence(tx)
        .await
        .map_err(|_| Refusal::Unavailable)?;
    let active: Option<bool> =
        sqlx::query_scalar("SELECT status='active' FROM accounts WHERE id=$1 FOR SHARE")
            .bind(scope.account)
            .fetch_optional(&mut *tx)
            .await?;
    if active != Some(true) {
        return Err(Refusal::OutsideScope);
    }
    oteryn_characters::ownership::shared_issuance_fence(tx)
        .await
        .map_err(|_| Refusal::Unavailable)?;
    let cut = match ownership(tx, scope.account, character_id).await {
        Ok(Ownership::Owner(cut)) => cut,
        Ok(Ownership::Former | Ownership::Stranger) => return Err(Refusal::OutsideScope),
        Err(_) => return Err(Refusal::Unavailable),
    };
    let eligible: Option<bool> = sqlx::query_scalar(
        "SELECT availability='AVAILABLE' FROM account_characters
         WHERE account_id=$1 AND character_id=$2",
    )
    .bind(scope.account)
    .bind(character_id)
    .fetch_optional(&mut *tx)
    .await?;
    if eligible != Some(true) {
        return Err(Refusal::OutsideScope);
    }
    sqlx::query("SELECT id FROM public_projection_state WHERE id=1 FOR SHARE")
        .fetch_one(&mut *tx)
        .await?;
    let authority = &scope.config.source_authority;
    let (contract, catalogue, last_complete_at) =
        projection(tx, authority, character_id, &cut).await?;
    Ok(Evidence {
        contract,
        catalogue,
        ownership: cut,
        last_complete_at,
    })
}

#[derive(sqlx::FromRow)]
struct Head {
    epoch: String,
    revision: String,
    observed: i64,
    body: serde_json::Value,
    active: bool,
    bound_world: Option<String>,
    bound_character_revision: Option<String>,
}

#[derive(sqlx::FromRow)]
struct History {
    epoch: String,
    revision: String,
    last_updated_at: Option<i64>,
}

async fn projection(
    tx: &mut PgConnection,
    authority: &str,
    character_id: Uuid,
    cut: &OwnershipCut,
) -> Result<(ReadContract, Vec<CatalogueEntry>, Option<i64>), Refusal> {
    let generation = serde_json::json!([
        cut.account,
        cut.world,
        cut.character_revision,
        cut.epoch,
        cut.recovery,
        cut.decided_at
    ]);
    let history: Option<History> = sqlx::query_as(
        "SELECT epoch::text AS epoch,revision::text AS revision,last_updated_at
         FROM achievement_feed_read_history
         WHERE source_authority=$1 AND character_id=$2 AND ownership_generation=$3",
    )
    .bind(authority)
    .bind(character_id)
    .bind(&generation)
    .fetch_optional(&mut *tx)
    .await?;
    let mut last_updated_at = history.as_ref().and_then(|h| h.last_updated_at);
    let mut watermark = history.map(|h| Watermark {
        epoch: h.epoch,
        revision: h.revision,
    });
    let head: Option<Head> = sqlx::query_as(
        "SELECT h.epoch::text AS epoch,h.revision::text AS revision,h.observed,h.body,h.bound_world,h.bound_character_revision,
            EXISTS(SELECT 1 FROM achievement_catalogue_revisions r
                WHERE r.activated_at IS NOT NULL AND r.activation_id=h.activation_id
                  AND r.catalogue_revision=h.body->0->>'catalogue_revision') AS active
         FROM achievement_feed_heads h WHERE h.source_authority=$1 AND h.character_id=$2
            AND NOT public_projection_conflicted('character_achievements',h.character_id::text)",
    )
    .bind(authority)
    .bind(character_id)
    .fetch_optional(&mut *tx)
    .await?;
    let mut result = None;
    if let Some(head) = head {
        let records = Vec::<wire::Achievements>::deserialize(&head.body).ok();
        let belongs = head
            .bound_world
            .as_deref()
            .and_then(|w| w.parse::<Uuid>().ok())
            == Some(cut.world)
            && head.bound_character_revision.as_deref().is_some_and(|r| {
                wire::decimal(r, 1, u64::MAX).is_ok_and(|r| r >= cut.character_revision)
            });
        let record = match records.as_deref() {
            Some([r]) if belongs && valid_earned(r) => Some(r),
            _ => None,
        };
        // An empty transport array has no ownership fields. Its last present
        // head supplies the binding, which must still pass today's floor.
        if record.is_some() || (belongs && matches!(records.as_deref(), Some([]))) {
            let mark = Watermark {
                epoch: head.epoch.clone(),
                revision: head.revision.clone(),
            };
            if let Some(record) = record {
                result = covered(tx, authority, character_id, &head, record, &mark).await?;
                if matches!(result, Some((ReadContract::Complete { .. }, _))) {
                    last_updated_at = Some(head.observed);
                }
            }
            sqlx::query(
                "INSERT INTO achievement_feed_read_history(source_authority,character_id,ownership_generation,epoch,revision,last_updated_at)
                 VALUES($1,$2,$3,$4::numeric,$5::numeric,$6)
                 ON CONFLICT(source_authority,character_id) DO UPDATE SET
                    ownership_generation=EXCLUDED.ownership_generation,epoch=EXCLUDED.epoch,
                    revision=EXCLUDED.revision,last_updated_at=COALESCE(EXCLUDED.last_updated_at,
                      CASE WHEN achievement_feed_read_history.ownership_generation=EXCLUDED.ownership_generation
                           THEN achievement_feed_read_history.last_updated_at END)
                 WHERE (achievement_feed_read_history.ownership_generation,achievement_feed_read_history.epoch,
                        achievement_feed_read_history.revision,achievement_feed_read_history.last_updated_at)
                    IS DISTINCT FROM (EXCLUDED.ownership_generation,EXCLUDED.epoch,EXCLUDED.revision,EXCLUDED.last_updated_at)",
            )
            .bind(authority).bind(character_id).bind(&generation).bind(&mark.epoch).bind(&mark.revision)
            .bind(last_updated_at).execute(&mut *tx).await?;
            watermark = Some(mark);
        }
    }
    let (contract, catalogue) = result.unwrap_or_else(|| {
        (
            ReadContract::Unavailable {
                contract_version: 1,
                character_id,
                watermark,
                last_updated_at: last_updated_at.map(|t| t.to_string()),
            },
            Vec::new(),
        )
    });
    Ok((contract, catalogue, last_updated_at))
}

fn valid_earned(record: &wire::Achievements) -> bool {
    record.earned.len() <= wire::ACHIEVEMENTS
        && ordered(record.earned.iter().map(|row| row.key.as_str()))
        && record
            .earned
            .iter()
            .all(|row| valid_key(&row.key) && valid_seconds(&row.earned_at))
}

async fn covered(
    tx: &mut PgConnection,
    authority: &str,
    character_id: Uuid,
    head: &Head,
    record: &wire::Achievements,
    mark: &Watermark,
) -> Result<Option<(ReadContract, Vec<CatalogueEntry>)>, Refusal> {
    let current_time = now();
    if !head.active
        || !catalogue_digest(&record.catalogue_revision)
        || wire::time(&head.observed.to_string(), 1, current_time).is_err()
    {
        return Ok(None);
    }
    let keys: Vec<&str> = record.earned.iter().map(|r| r.key.as_str()).collect();
    let entries: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT achievement_id,name,featureable FROM achievement_catalogue_entries
         WHERE catalogue_revision=$1 AND achievement_id=ANY($2)
         ORDER BY achievement_id COLLATE \"C\"",
    )
    .bind(&record.catalogue_revision)
    .bind(keys)
    .fetch_all(&mut *tx)
    .await?;
    if entries.len() != record.earned.len() {
        return Ok(None);
    }
    let Ok((epoch, through)) =
        storage::fresh(tx, Family::Achievements, authority, current_time).await
    else {
        return Ok(None);
    };
    if epoch != head.epoch {
        return Ok(None);
    }
    let updated_at = head.observed.to_string();
    let complete_through = through.to_string();
    let catalogue_revision = record.catalogue_revision.clone();
    let watermark = mark.clone();
    if head.observed > through {
        return Ok(Some((
            ReadContract::Partial {
                contract_version: 1,
                character_id,
                catalogue_revision,
                watermark,
                updated_at,
                complete_through,
            },
            Vec::new(),
        )));
    }
    let earned = record
        .earned
        .iter()
        .map(|r| Earned {
            achievement_id: r.key.clone(),
            // V2 already floors the Game provenance milliseconds to Unix seconds.
            earned_at: r.earned_at.clone(),
        })
        .collect();
    let complete = ReadContract::Complete {
        contract_version: 1,
        character_id,
        catalogue_revision,
        watermark,
        updated_at,
        complete_through,
        earned,
    };
    let catalogue = entries
        .into_iter()
        .map(|(achievement_id, name, featureable)| CatalogueEntry {
            achievement_id,
            name,
            featureable,
        })
        .collect();
    Ok(Some((complete, catalogue)))
}
