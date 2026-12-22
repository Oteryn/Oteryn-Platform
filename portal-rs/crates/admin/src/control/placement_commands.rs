//! `character.transfer.placement` for a repair that staff decided.
//!
//! The executable operation id is chosen before the preview, because Game
//! control provisions the capacity permit for exactly that operation. The move
//! is sent once. Until Game proves its outcome the character takes no other
//! placement: a refusal, a failure and a timeout prove nothing.
use super::*;

const WORLD: &str = "TransferCharacterWorld";
const CHANNEL: &str = "TransferCharacterChannel";

#[derive(Debug, Clone, Copy)]
pub(crate) enum Move {
    World { target: Uuid },
    Channel { from: Uuid, target: Uuid },
}

/// Typed operator input. The server adds the owning account.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlacementInput {
    pub transfer_operation: Uuid,
    /// The revision shown on the form.
    pub expected_revision: u64,
    pub capacity_reservation: Uuid,
    pub policy_revision: u64,
    pub repair_decision: Uuid,
    pub movement: Move,
}

impl PlacementInput {
    pub(super) fn params(&self, world: Uuid, character: Uuid) -> Value {
        let revision = self.expected_revision.to_string();
        json!({
            "character_id": character,
            "transfer_operation_id": self.transfer_operation,
            "expected_character_revision": revision,
            "expected_lifecycle_revision": revision,
            "capacity_reservation_ref": self.capacity_reservation,
            "transfer_policy_revision": self.policy_revision.to_string(),
            "authorization": {
                "profile": "staff_repair", "repair_decision_ref": self.repair_decision,
            },
            "placement": match self.movement {
                Move::World { target } => json!({
                    "command": WORLD, "expected_from_world_id": world, "target_world_id": target,
                }),
                Move::Channel { from, target } => json!({
                    "command": CHANNEL, "world_id": world,
                    "expected_from_channel_id": from, "target_channel_id": target,
                }),
            },
        })
    }
}

/// What the pinned schema leaves open: the parameters move the target, out of
/// the World that routes the request, to somewhere else.
pub(super) fn moves_target(target: &Target, params: &Value) -> bool {
    let placement = &params["placement"];
    let (source, from, to) = if placement["command"] == WORLD {
        (
            "expected_from_world_id",
            "expected_from_world_id",
            "target_world_id",
        )
    } else {
        ("world_id", "expected_from_channel_id", "target_channel_id")
    };
    let number = |key: &str| {
        params[key]
            .as_str()
            .is_some_and(|raw| raw.parse::<u64>().is_ok())
    };
    params["account_id"].as_str() == target.account_ref.as_deref()
        && params["character_id"].as_str() == target.character_id.as_deref()
        && placement[source].as_str() == target.world_id.as_deref()
        && placement[from] != placement[to]
        && params["authorization"]["profile"] == "staff_repair"
        && params["expected_character_revision"] == params["expected_lifecycle_revision"]
        && number("expected_character_revision")
        && number("transfer_policy_revision")
}

/// Whether an executed placement of this character still waits for its proof.
async fn held<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    character: &str,
) -> Result<bool, sqlx::Error> {
    // The literals select admin_control_placement_hold_idx.
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM admin_control_requests
         WHERE operation='character.transfer.placement' AND NOT dry_run
           AND status<>'succeeded' AND target->>'character_id'=$1)",
    )
    .bind(character)
    .fetch_one(executor)
    .await
}

/// Two approvals for one character must see each other's request.
pub(super) async fn serialize(tx: &mut Tx<'_>, target: &Target) -> Result<(), CommandError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 20261222))")
        .bind(target.character_id.as_deref())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(super) async fn require_unused(
    tx: &mut Tx<'_>,
    target: &Target,
    params: &Value,
) -> Result<(), CommandError> {
    let character = target.character_id.as_deref().ok_or(Error::InvalidInput)?;
    if held(&mut **tx, character).await? {
        return Err(CommandError::Unavailable("character-placement-held"));
    }
    let operation: Uuid = params["transfer_operation_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or(Error::InvalidInput)?;
    let used: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM admin_control_requests WHERE admin_operation_id=$1)",
    )
    .bind(operation)
    .fetch_one(&mut **tx)
    .await?;
    if used {
        return Err(Error::Conflict.into());
    }
    Ok(())
}

impl Commands {
    pub(crate) async fn placement_held(&self, character: Uuid) -> Result<bool, CommandError> {
        Ok(held(&self.pool, &character.to_string()).await?)
    }

    /// `None` is a form that could not be read: refused and audited.
    pub(crate) async fn preview_placement(
        &self,
        context: CheckContext,
        (world, character): (&str, &str),
        input: Option<&PlacementInput>,
    ) -> Result<Uuid, CommandError> {
        let params = match (input, world.parse(), character.parse()) {
            (Some(input), Ok(world), Ok(character)) => Some(input.params(world, character)),
            _ => None,
        };
        self.preview_correction(context, catalog::PLACEMENT, (world, character), params)
            .await
    }
}
