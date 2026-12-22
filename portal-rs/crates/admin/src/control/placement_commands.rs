//! `character.transfer.placement` for a repair that staff decided.
//!
//! The executable operation id is chosen before the preview, because Game
//! control provisions the capacity permit for exactly that operation. The move
//! is sent once. Until Game proves its outcome the character takes no other
//! placement: a refusal, a failure and a timeout prove nothing. A request that
//! expired before any agent claimed it was never sent and holds nothing.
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

const HELD: &str = "character-placement-held";
const QUEUED: &str = "character-placement-queued";
const UNSENT: &str = "character-placement-unsent";

/// Why an executed placement keeps this character from another one. An expired
/// request that no agent ever claimed moved nothing and never will: a claim
/// takes queued requests only and stamps `delivered_at` as it hands them out.
async fn hold<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    character: &str,
) -> Result<Option<&'static str>, sqlx::Error> {
    // The literals select admin_control_character_correction_idx.
    let waiting: Option<bool> = sqlx::query_scalar(
        "SELECT bool_and(status='queued') FROM admin_control_requests
         WHERE operation='character.transfer.placement' AND NOT dry_run
           AND status<>'succeeded' AND NOT (status='expired' AND delivered_at IS NULL)
           AND target->>'character_id'=$1",
    )
    .bind(character)
    .fetch_one(executor)
    .await?;
    Ok(waiting.map(|queued| if queued { QUEUED } else { HELD }))
}

/// What the receipt of an executed placement says about the move.
pub(crate) fn notice(request: &Request) -> Option<&'static str> {
    if request.operation != catalog::PLACEMENT {
        return None;
    }
    match request.status {
        Status::Succeeded => None,
        Status::Queued => Some(QUEUED),
        Status::Expired if request.delivered_at.is_none() => Some(UNSENT),
        _ => Some(HELD),
    }
}

/// The transfer was never handed to an agent and can no longer be.
pub(crate) fn unsent(request: &Request) -> bool {
    notice(request) == Some(UNSENT)
}

/// A placement and another correction of the same character never run side by
/// side: either may move the revision the other one names, and a placement
/// that Game refuses for it holds the character. A placement also waits until
/// the published character has caught up with every settled correction. A sent
/// correction that timed out may have changed the character as well: it counts
/// until the publication covers its whole execution window.
pub(super) async fn require_settled(
    tx: &mut Tx<'_>,
    target: &Target,
    placing: bool,
    published_revision: u64,
    clock_uncertainty_seconds: u16,
) -> Result<(), CommandError> {
    let (open, unpublished): (bool, bool) = sqlx::query_as(
        "SELECT COALESCE(bool_or(r.status IN ('queued','delivered','accepted','in_progress')
                    AND (r.operation='character.transfer.placement') <> $2), false),
                COALESCE(bool_or($2 AND CASE r.status
                    WHEN 'succeeded' THEN EXISTS(
                        SELECT 1 FROM admin_control_results s
                        WHERE s.request_id=r.request_id AND s.status='succeeded'
                          AND CASE WHEN s.payload->'result'->>'character_revision' ~ '^[0-9]{1,20}$'
                              THEN (s.payload->'result'->>'character_revision')::numeric > $3::text::numeric
                              ELSE false END)
                    WHEN 'expired' THEN r.operation<>'character.transfer.placement'
                        AND r.delivered_at IS NOT NULL
                        AND NOT EXISTS(SELECT 1 FROM admin_control_results s
                            WHERE s.request_id=r.request_id
                              AND s.status IN ('succeeded','failed','rejected','expired','cancelled'))
                        AND NOT EXISTS(SELECT 1 FROM character_service_feed w WHERE w.id=1
                              AND w.complete_through - $4::bigint > extract(epoch FROM r.expires_at))
                    ELSE false END), false)
         FROM admin_control_requests r
         WHERE NOT r.dry_run AND r.operation IN (
               'character.rename.staff', 'character.outfit.correct', 'character.item.compensate',
               'character.item.confiscate', 'character.transfer.placement')
           AND r.target->>'character_id'=$1",
    )
    .bind(target.character_id.as_deref())
    .bind(placing)
    .bind(published_revision.to_string())
    .bind(i64::from(clock_uncertainty_seconds))
    .fetch_one(&mut **tx)
    .await?;
    if open {
        return Err(CommandError::CorrectionOpen);
    }
    if unpublished {
        return Err(CommandError::Unpublished);
    }
    Ok(())
}

/// Two decisions about one character must see each other's request.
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
    if let Some(reason) = hold(&mut **tx, character).await? {
        return Err(CommandError::Unavailable(reason));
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
    /// The text key of the reason, if another placement has to wait.
    pub(crate) async fn placement_hold(
        &self,
        character: Uuid,
    ) -> Result<Option<&'static str>, CommandError> {
        Ok(hold(&self.pool, &character.to_string()).await?)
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
