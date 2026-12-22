//! Typed `staff.*` forms on the character page (CHARACTER scope only).
use super::*;
use crate::control::{
    catalog::{MAX_EVIDENCE_REFS, STAFF_OPERATIONS, StaffOperation},
    commands::staff::{Bans, Expiry, MAX_MINUTES, StaffInput, min_minutes},
};

pub(super) struct StaffForms {
    pub choices: Vec<StaffChoice>,
    pub bans: Bans,
    /// The list does not start at the newest ban.
    pub paged: bool,
}

pub(super) struct StaffChoice {
    pub op: &'static str,
    pub label: String,
    pub disabled: Option<&'static str>,
    pub kinds: &'static [&'static str],
    pub min_minutes: u32,
}

impl StaffForms {
    pub(super) fn max_minutes(&self) -> u32 {
        MAX_MINUTES
    }
}

fn kinds(op: StaffOperation) -> &'static [&'static str] {
    match op {
        StaffOperation::Ban | StaffOperation::Namelock => &["temporary", "permanent"],
        StaffOperation::Unban => &["lift"],
        StaffOperation::Warning | StaffOperation::Notation => &["record"],
    }
}

/// Nothing is offered until at least one staff operation is allowlisted.
pub(super) async fn forms(
    state: &Commands,
    actor: CheckContext,
    lang: &str,
    owner: Option<&control::Agent>,
    (world, character): (&str, &str),
    mut before: Option<Uuid>,
) -> Result<Option<StaffForms>, StatusCode> {
    if !STAFF_OPERATIONS
        .iter()
        .any(|op| state.operation(op.name).is_ok())
    {
        return Ok(None);
    }
    let auth = state.authorizer();
    let ids = world
        .parse::<Uuid>()
        .ok()
        .zip(character.parse::<Uuid>().ok());
    let mut choices = Vec::new();
    let mut bans = Bans::default();
    for op in STAFF_OPERATIONS {
        let staff = StaffOperation::lookup(op.name).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let mut disabled = if !commands::can_access(&auth, actor, op).await {
            Some("character-actions-permission")
        } else if ids.is_none() {
            Some("commands-staff-owner-unavailable")
        } else {
            super::disabled(state, owner, op)
        };
        if let (StaffOperation::Unban, None, Some((world, character))) = (staff, disabled, ids) {
            let page = |before| state.liftable_bans(world, character, before);
            bans = page(before).await.map_err(|e| commands::status(&e))?;
            if bans.shown.is_empty() && before.take().is_some() {
                bans = page(None).await.map_err(|e| commands::status(&e))?;
            }
            if bans.shown.is_empty() {
                disabled = Some("character-sanctions-no-bans");
            }
        }
        choices.push(StaffChoice {
            op: op.name,
            label: text(lang, &op.name.replace('.', "-")),
            disabled,
            kinds: kinds(staff),
            min_minutes: min_minutes(staff),
        });
    }
    Ok(Some(StaffForms {
        choices,
        bans,
        paged: before.is_some(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StaffForm {
    #[serde(rename = "_csrf")]
    _csrf: String,
    kind: String,
    minutes: Option<String>,
    sanction_id: Option<String>,
    evidence_refs: String,
}

/// `None` is bad input. The service repeats the per-operation rules.
pub(super) fn input(op: &GameOperation, form: Vec<(String, String)>) -> Option<StaffInput> {
    let staff = StaffOperation::lookup(op.name)?;
    let raw = serde_urlencoded::to_string(form).ok()?;
    let form: StaffForm = serde_urlencoded::from_str(&raw).ok()?;
    if !kinds(staff).contains(&form.kind.as_str())
        || form.minutes.is_some() != (form.kind == "temporary")
        || form.sanction_id.is_some() != (form.kind == "lift")
    {
        return None;
    }
    let evidence_refs: Vec<String> = form
        .evidence_refs
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if evidence_refs.len() > MAX_EVIDENCE_REFS {
        return None;
    }
    Some(StaffInput {
        expiry: match form.kind.as_str() {
            "temporary" => Some(Expiry::Minutes(form.minutes?.parse().ok()?)),
            "permanent" => Some(Expiry::Permanent),
            _ => None,
        },
        sanction: match form.sanction_id {
            Some(id) => Some(id.parse().ok()?),
            None => None,
        },
        evidence_refs,
    })
}

pub(super) async fn preview(
    state: &Commands,
    actor: CheckContext,
    lang: &'static str,
    op: &GameOperation,
    target: &Target,
    form: Vec<(String, String)>,
) -> Result<Response, StatusCode> {
    let world = target.world_id.as_deref().ok_or(StatusCode::BAD_REQUEST)?;
    let character = target
        .character_id
        .as_deref()
        .ok_or(StatusCode::BAD_REQUEST)?;
    // An unreadable form reaches the service as input it refuses and audits.
    let input = input(op, form).unwrap_or_else(StaffInput::refused);
    match state
        .preview_staff(actor, op.name, world, character, &input)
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
