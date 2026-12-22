//! Typed `character.transfer.placement` forms on the character page.
use super::*;
use crate::control::{
    catalog::PLACEMENT,
    commands::placement::{Move, PlacementInput},
};
use oteryn_characters::services::StaffView;

/// The World or the Channel form. Each has an operation id of its own.
pub(super) struct MoveForm {
    pub kind: &'static str,
    pub operation: Uuid,
}

pub(super) enum PlacementForm {
    Disabled(&'static str),
    Open(StaffView, [MoveForm; 2]),
}

/// Nothing is offered until the operation is allowlisted.
pub(super) async fn form(
    state: &Commands,
    actor: CheckContext,
    owner: Option<&control::Agent>,
    (world, character): (&str, &str),
) -> Result<Option<PlacementForm>, StatusCode> {
    let Ok(op) = state.command(PLACEMENT) else {
        return Ok(None);
    };
    if !commands::can_access(&state.authorizer(), actor, op).await {
        return Ok(Some(PlacementForm::Disabled(
            "character-actions-permission",
        )));
    }
    let (Ok(world), Ok(character)) = (world.parse(), character.parse()) else {
        return Ok(Some(PlacementForm::Disabled(
            "commands-character-state-unavailable",
        )));
    };
    // An unproven move matters more than a missing agent.
    if state
        .placement_held(character)
        .await
        .map_err(|error| commands::status(&error))?
    {
        return Ok(Some(PlacementForm::Disabled("character-placement-held")));
    }
    if let Some(reason) = super::disabled(state, owner, op) {
        return Ok(Some(PlacementForm::Disabled(reason)));
    }
    Ok(Some(
        match state.correction_subject(world, character).await {
            Ok(subject) => PlacementForm::Open(
                subject,
                ["world", "channel"].map(|kind| MoveForm {
                    kind,
                    operation: Uuid::now_v7(),
                }),
            ),
            Err(control::commands::CommandError::Unavailable(reason)) => {
                PlacementForm::Disabled(reason)
            }
            Err(_) => PlacementForm::Disabled("commands-character-state-unavailable"),
        },
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    #[serde(rename = "_csrf")]
    _csrf: String,
    kind: String,
    expected_revision: String,
    transfer_operation_id: String,
    capacity_reservation_ref: String,
    transfer_policy_revision: String,
    repair_decision_ref: String,
    from_channel_id: Option<String>,
    target_id: String,
}

/// Game accepts canonical identifiers only.
fn id(raw: &str) -> Option<Uuid> {
    let raw = raw.trim();
    raw.parse()
        .ok()
        .filter(|id: &Uuid| id.get_version_num() == 7 && id.to_string() == raw)
}

fn revision(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    raw.parse()
        .ok()
        .filter(|number: &u64| *number > 0 && number.to_string() == raw)
}

/// `None` is bad input. The service repeats the rules.
fn input(form: Vec<(String, String)>) -> Option<PlacementInput> {
    let raw = serde_urlencoded::to_string(form).ok()?;
    let form: Fields = serde_urlencoded::from_str(&raw).ok()?;
    let target = id(&form.target_id)?;
    Some(PlacementInput {
        transfer_operation: id(&form.transfer_operation_id)?,
        expected_revision: revision(&form.expected_revision)?,
        capacity_reservation: id(&form.capacity_reservation_ref)?,
        policy_revision: revision(&form.transfer_policy_revision)?,
        repair_decision: id(&form.repair_decision_ref)?,
        movement: match (form.kind.as_str(), form.from_channel_id) {
            ("world", None) => Move::World { target },
            ("channel", Some(from)) => Move::Channel {
                from: id(&from)?,
                target,
            },
            _ => return None,
        },
    })
}

pub(super) async fn preview(
    state: &Commands,
    actor: CheckContext,
    lang: &'static str,
    target: &Target,
    form: Vec<(String, String)>,
) -> Result<Response, StatusCode> {
    let world = target.world_id.as_deref().ok_or(StatusCode::BAD_REQUEST)?;
    let character = target
        .character_id
        .as_deref()
        .ok_or(StatusCode::BAD_REQUEST)?;
    // An unreadable form reaches the service as input it refuses and audits.
    match state
        .preview_placement(actor, (world, character), input(form).as_ref())
        .await
    {
        Ok(id) => Ok(commands::receipt_redirect(id, lang)),
        Err(error) => Ok(locale::error_page(
            lang,
            commands::status(&error),
            text(lang, commands::error_key(&error)),
        )),
    }
}

#[cfg(test)]
#[path = "character_placement_tests.rs"]
mod tests;
