//! Typed `character.rename.staff` form on the character page.
use super::*;
use crate::control::{
    catalog::RENAME,
    commands::correction::{NamelockRef, RenameInput},
};
use oteryn_characters::services::StaffView;

pub(super) enum RenameForm {
    Disabled(&'static str),
    Open(StaffView),
}

/// Nothing is offered until the operation is allowlisted.
pub(super) async fn form(
    state: &Commands,
    actor: CheckContext,
    owner: Option<&control::Agent>,
    (world, character): (&str, &str),
) -> Result<Option<RenameForm>, StatusCode> {
    let Ok(op) = state.command(RENAME) else {
        return Ok(None);
    };
    if !commands::can_access(&state.authorizer(), actor, op).await {
        return Ok(Some(RenameForm::Disabled("character-actions-permission")));
    }
    if let Some(reason) = super::disabled(state, owner, op) {
        return Ok(Some(RenameForm::Disabled(reason)));
    }
    let (Ok(world), Ok(character)) = (world.parse(), character.parse()) else {
        return Ok(Some(RenameForm::Disabled(
            "commands-character-state-unavailable",
        )));
    };
    Ok(Some(
        match state.correction_subject(world, character).await {
            Ok(subject) => RenameForm::Open(subject),
            Err(control::commands::CommandError::Unavailable(reason)) => {
                RenameForm::Disabled(reason)
            }
            Err(_) => RenameForm::Disabled("commands-character-state-unavailable"),
        },
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    #[serde(rename = "_csrf")]
    _csrf: String,
    expected_revision: String,
    requested_name: String,
    evidence_ref: String,
    namelock_stream: String,
    namelock_revision: String,
}

/// `None` is bad input. The service repeats the rules.
fn input(form: Vec<(String, String)>) -> Option<RenameInput> {
    let raw = serde_urlencoded::to_string(form).ok()?;
    let form: Fields = serde_urlencoded::from_str(&raw).ok()?;
    let namelock = match (form.namelock_stream.trim(), form.namelock_revision.as_str()) {
        ("", "") => None,
        (stream, revision) => Some(NamelockRef {
            stream: stream.parse().ok()?,
            revision: revision.parse().ok()?,
        }),
    };
    Some(RenameInput {
        requested_name: form.requested_name,
        expected_revision: form.expected_revision.parse().ok()?,
        evidence_ref: form.evidence_ref.trim().to_owned(),
        namelock,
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
    let input = input(form).unwrap_or_default();
    match state.preview_rename(actor, world, character, &input).await {
        Ok(id) => Ok(commands::receipt_redirect(id, lang)),
        Err(error) => Ok(locale::error_page(
            lang,
            commands::status(&error),
            text(lang, commands::error_key(&error)),
        )),
    }
}
