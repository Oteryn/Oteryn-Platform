//! Game's per-World rule: is the vocation given at creation or chosen in the game.
//! The rule only keeps Platform forms in step; Game decides every create itself.
use super::*;
use oteryn_internal_api::canonical::Value;
use sqlx::PgConnection;
use wire::{counter, decode, encode, exact, get, head, object, text, uuid};

pub const FLAG: &str = "OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED";
/// Browser form value for "chosen in the game"; never a wire value.
pub const IN_GAME: &str = "in-game";

/// Default off. While off no World policy is read and every create needs a vocation.
pub fn enabled() -> bool {
    std::env::var(FLAG).is_ok_and(|value| value == "true")
}

/// A World without a published policy requires the vocation.
pub async fn vocation_in_game(conn: &mut PgConnection, world: Uuid) -> Result<bool, sqlx::Error> {
    let rule: Option<String> = sqlx::query_scalar(
        "SELECT vocation_at_creation FROM character_creation_policies WHERE world_id=$1",
    )
    .bind(world)
    .fetch_optional(conn)
    .await?;
    Ok(rule.as_deref() == Some("FORBIDDEN"))
}

impl Commands {
    /// `PublishWorldCreationPolicyV1`: only a higher revision replaces the held rule;
    /// an exact repeat succeeds and anything else at or below it conflicts. Returns
    /// whether the rule was accepted and the answer, which names the held revision so
    /// that a restored Game can raise its own above it.
    pub(super) async fn publish_policy(&self, raw: &[u8]) -> Result<(bool, String), Error> {
        let v = decode(raw, 512)?;
        exact(
            &v,
            &[
                "contract_version",
                "operation",
                "source_authority",
                "world_id",
                "vocation_at_creation",
                "policy_revision",
                "observed_at",
            ],
        )?;
        head(&v, "PublishWorldCreationPolicyV1")?;
        self.source(&v)?;
        let world = uuid(get(&v, "world_id")?)?;
        let rule = get(&v, "vocation_at_creation")?;
        if !matches!(rule, "REQUIRED" | "FORBIDDEN") {
            return Err(Error::BadInput);
        }
        let number =
            |key, zero| i64::try_from(counter(get(&v, key)?, zero)?).map_err(|_| Error::BadInput);
        let revision = number("policy_revision", false)?;
        let observed = number("observed_at", true)?;
        if revision == 0 {
            return Err(Error::BadInput);
        }
        let mut tx = self.pool.begin().await?;
        let known: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM world_status WHERE id=$1)")
            .bind(world)
            .fetch_one(&mut *tx)
            .await?;
        if !known {
            return Err(Error::NotFound);
        }
        let stored = sqlx::query(
            "INSERT INTO character_creation_policies AS held
                 (world_id,vocation_at_creation,policy_revision,observed_at)
             VALUES ($1,$2,$3,$4)
             ON CONFLICT (world_id) DO UPDATE SET
                 vocation_at_creation=EXCLUDED.vocation_at_creation,
                 policy_revision=EXCLUDED.policy_revision,
                 observed_at=EXCLUDED.observed_at,
                 updated_at=clock_timestamp()
             WHERE held.policy_revision<EXCLUDED.policy_revision",
        )
        .bind(world)
        .bind(rule)
        .bind(revision)
        .bind(observed)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let (accepted, held) = if stored == 0 {
            sqlx::query_as::<_, (bool, i64)>(
                "SELECT vocation_at_creation=$2 AND policy_revision=$3, policy_revision
                 FROM character_creation_policies WHERE world_id=$1",
            )
            .bind(world)
            .bind(rule)
            .bind(revision)
            .fetch_one(&mut *tx)
            .await?
        } else {
            (true, revision)
        };
        tx.commit().await?;
        let answer = encode(&object(vec![
            ("contract_version", Value::Unsigned(1)),
            (
                "result",
                text(if accepted { "accepted" } else { "conflict" }),
            ),
            ("world_id", text(world)),
            ("policy_revision", text(held)),
        ]))?;
        Ok((accepted, answer))
    }
}
