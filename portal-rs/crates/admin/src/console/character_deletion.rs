//! Read-only `character.deletion.status.get` form on the character page.
use super::*;
use crate::console::monitoring::Phase2Result;
use crate::control::{catalog::DELETION_STATUS, commands::staff};
use serde_json::json;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// The character read stays required next to the status read.
const GRANTS: &[Permission] = &[Permission::GamePlayerRead];

pub(super) struct DeletionForm {
    pub disabled: Option<&'static str>,
    /// The schedule that Platform sent or that Game last published.
    pub schedule: String,
    pub answer: Option<Answer>,
}

/// What Game said about one schedule.
pub(super) struct Answer {
    pub state: &'static str,
    pub facts: Vec<(&'static str, String)>,
    pub poll: Option<String>,
}

impl Answer {
    fn state(state: &'static str) -> Self {
        Self {
            state,
            facts: vec![],
            poll: None,
        }
    }
}

/// Nothing is offered until the operation is allowlisted.
pub(super) async fn form(
    channel: Option<&StoredChannel>,
    state: &Commands,
    actor: CheckContext,
    lang: &str,
    target: &Target,
    request: Option<Uuid>,
) -> Result<Option<DeletionForm>, StatusCode> {
    let Some(channel) = channel.filter(|channel| channel.phase2_enabled(DELETION_STATUS)) else {
        return Ok(None);
    };
    let mut form = DeletionForm {
        disabled: None,
        schedule: String::new(),
        answer: None,
    };
    if state
        .authorizer()
        .check(actor, Permission::GamePlayerDeletionStatusRead)
        .await
        .is_err()
    {
        form.disabled = Some("character-actions-permission");
        return Ok(Some(form));
    }
    let Some((world, character)) = subject(target) else {
        form.disabled = Some("commands-character-state-unavailable");
        return Ok(Some(form));
    };
    form.schedule = known_schedule(&state.pool, character)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map(|id| id.to_string())
        .unwrap_or_default();
    let served = channel
        .phase2_targets(DELETION_STATUS)
        .await
        .unwrap_or_default();
    if !served
        .iter()
        .any(|target| target.world_id.as_deref() == Some(&world.to_string()))
    {
        form.disabled = Some("character-actions-agent-unavailable");
    }
    if let Some(id) = request {
        form.answer = Some(answer(channel, &state.pool, actor, lang, target, id).await?);
    }
    Ok(Some(form))
}

/// Game accepts canonical identifiers only.
fn subject(target: &Target) -> Option<(Uuid, Uuid)> {
    let id = |raw: &Option<String>| {
        let raw = raw.as_deref()?;
        let id: Uuid = raw.parse().ok()?;
        (!id.is_nil() && id.to_string() == raw).then_some(id)
    };
    Some((id(&target.world_id)?, id(&target.character_id)?))
}

async fn known_schedule(pool: &PgPool, character: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT (snapshot_json::jsonb->>'deletion_operation_id')::uuid
         FROM character_service_states
         WHERE account_id IN (SELECT account_id FROM account_characters WHERE character_id=$1)
           AND character_id=$1 AND NOT invalid
         ORDER BY epoch DESC, revision DESC LIMIT 1",
    )
    .bind(character)
    .fetch_optional(pool)
    .await
    .map(Option::flatten)
}

/// Game drops a finalized character from its owner's portfolio, so the
/// schedule that Platform sent names the account first.
async fn account(
    pool: &PgPool,
    character: Uuid,
    schedule: Uuid,
) -> Result<Uuid, control::commands::CommandError> {
    let mut connection = pool.acquire().await?;
    let scheduled: Option<Uuid> = sqlx::query_scalar(
        "SELECT account_id FROM character_commands
         WHERE id=$1 AND command='ScheduleCharacterDeletion'
           AND binding_json::jsonb->>'character_id'=$2::uuid::text",
    )
    .bind(schedule)
    .bind(character)
    .fetch_optional(&mut *connection)
    .await?;
    match scheduled {
        Some(account) => Ok(account),
        None => staff::owner_of(&mut connection, character).await,
    }
}

async fn answer(
    channel: &StoredChannel,
    pool: &PgPool,
    actor: CheckContext,
    lang: &str,
    target: &Target,
    id: Uuid,
) -> Result<Answer, StatusCode> {
    let known = channel
        .store
        .get(id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .is_some_and(|row| {
            row.actor == actor.account
                && row.operation == DELETION_STATUS
                && row.target.world_id == target.world_id
                && row.target.character_id == target.character_id
        });
    if !known {
        return Ok(Answer::state("character-deletion-unavailable"));
    }
    let result = channel
        .phase2_result(actor.account, DELETION_STATUS, id)
        .await
        .unwrap_or(Phase2Result::Unavailable);
    let (state, facts) = match result {
        Phase2Result::Pending => {
            return Ok(Answer {
                poll: Some(answer_url(lang, target, id)?),
                ..Answer::state("pending")
            });
        }
        Phase2Result::Succeeded {
            value, completed, ..
        } => status(&value, completed, OffsetDateTime::now_utc())
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        Phase2Result::Unavailable | Phase2Result::Refused => {
            let code = channel
                .phase2_refusal(actor.account, DELETION_STATUS, id)
                .await
                .unwrap_or(None);
            (refusal(code.as_deref()), vec![])
        }
    };
    let audited = json!({
        "world_id": target.world_id, "character_id": target.character_id, "state": state,
    });
    crate::console::record_console_view(pool, actor, id, DELETION_STATUS, audited)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Answer {
        facts,
        ..Answer::state(state)
    })
}

/// The states Game proves. A passed deadline alone is not a deletion.
fn status(
    value: &Value,
    completed: OffsetDateTime,
    now: OffsetDateTime,
) -> Option<(&'static str, Vec<(&'static str, String)>)> {
    let at = |key: &str| {
        let seconds = value.get(key)?.as_str()?.parse().ok()?;
        OffsetDateTime::from_unix_timestamp(seconds).ok()
    };
    let effective = at("deletion_effective_at")?;
    let mut facts = vec![("character-deletion-effective", effective)];
    let state = match value.get("lifecycle")?.as_str()? {
        "DELETION_PENDING" if effective > now => "character-deletion-pending",
        "DELETION_PENDING" => "character-deletion-overdue",
        "DELETED" => {
            facts.push(("character-deletion-finalized", at("finalized_at")?));
            "character-deletion-deleted"
        }
        _ => return None,
    };
    facts.push(("character-deletion-observed", at("source_observed_at")?));
    facts.push(("character-deletion-answered", completed));
    let facts = facts
        .into_iter()
        .map(|(label, at)| Some((label, at.format(&Rfc3339).ok()?)))
        .collect::<Option<_>>()?;
    Some((state, facts))
}

fn refusal(code: Option<&str>) -> &'static str {
    match code {
        Some("DELETION_SCHEDULE_SUPERSEDED") => "character-deletion-superseded",
        Some("SCOPE_DENIED") => "character-deletion-scope",
        Some("DELETION_STATUS_UNAVAILABLE") | None => "character-deletion-unavailable",
        Some(_) => "character-deletion-refused",
    }
}

fn answer_url(lang: &str, target: &Target, id: Uuid) -> Result<String, StatusCode> {
    let (Some(world), Some(character)) = (&target.world_id, &target.character_id) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    Ok(format!("{}?deletion={id}", url(lang, world, character)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    #[serde(rename = "_csrf")]
    _csrf: String,
    schedule_operation_id: String,
    case_ref: String,
}

/// The params exactly as pinned; `None` is bad input.
fn params(form: Vec<(String, String)>) -> Option<(Uuid, Value)> {
    let raw = serde_urlencoded::to_string(form).ok()?;
    let form: Fields = serde_urlencoded::from_str(&raw).ok()?;
    let schedule: Uuid = form.schedule_operation_id.trim().parse().ok()?;
    let params = json!({
        "schedule_operation_id": schedule.to_string(),
        "case_ref": form.case_ref.trim(),
    });
    control::result_schema::valid_phase2_params(DELETION_STATUS, &params)
        .then_some((schedule, params))
}

pub(super) async fn submit(
    channel: Option<&StoredChannel>,
    state: &Commands,
    session: Option<&BrowserSession>,
    actor: CheckContext,
    lang: &'static str,
    target: Target,
    form: Vec<(String, String)>,
) -> Result<Response, StatusCode> {
    let channel = channel
        .filter(|channel| channel.phase2_enabled(DELETION_STATUS))
        .ok_or(StatusCode::NOT_FOUND)?;
    let session = session.ok_or(StatusCode::FORBIDDEN)?;
    let refuse = |status, key| Ok(locale::error_page(lang, status, text(lang, key)));
    let auth = state.authorizer();
    for permission in GRANTS
        .iter()
        .copied()
        .chain([Permission::GamePlayerDeletionStatusRead])
    {
        auth.check(actor, permission)
            .await
            .map_err(|e| commands::status(&e.into()))?;
    }
    let (Some((_, character)), Some((schedule, params))) = (subject(&target), params(form)) else {
        return refuse(StatusCode::BAD_REQUEST, "commands-invalid");
    };
    let account = match account(&state.pool, character, schedule).await {
        Ok(account) => account,
        Err(error) => return refuse(commands::status(&error), commands::error_key(&error)),
    };
    let target = Target {
        account_ref: Some(account.to_string()),
        ..target
    };
    let sent = channel
        .submit_phase2_with_grants(
            actor,
            session,
            DELETION_STATUS,
            target.clone(),
            params,
            GRANTS,
        )
        .await;
    match sent {
        Ok(id) => Ok(Redirect::to(&answer_url(lang, &target, id)?).into_response()),
        Err(crate::console::Error::Denied) => Err(StatusCode::FORBIDDEN),
        Err(crate::console::Error::Invalid) => refuse(StatusCode::BAD_REQUEST, "commands-invalid"),
        Err(_) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "character-actions-agent-unavailable",
        ),
    }
}

#[cfg(test)]
#[path = "character_deletion_tests.rs"]
mod tests;
