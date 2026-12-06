//! Guarded, CSRF-protected staff pages for phase-2 command intents.
use super::*;
use crate::control::{
    self,
    commands::{Action, CommandError, Commands, Intent, Schedule},
    signer,
};
use axum::extract::{DefaultBodyLimit, Path};
use oteryn_web::ratelimit::{ClientSource, Keys, NamedPolicy, RateLimiter};

mod typed;

type CommandResponse = Result<Response, StatusCode>;
const ROOT: &str = "/console/commands";

pub(super) fn routes(enabled: bool, pool: PgPool, channel: &StoredChannel) -> Router {
    if !enabled || channel.store.enabled().is_err() {
        return Router::new();
    }
    let state = Commands::new(pool, channel.store.clone(), channel.signer.clone(), enabled);
    super::character_actions::routes(&state).merge(
        Router::new()
            .merge(typed::routes())
            .route(
                super::command_history::PATH,
                get(super::command_history::page),
            )
            .route(ROOT, get(index).post(preview))
            .route(
                "/console/integrity/commands",
                get(typed_index).post(typed_preview),
            )
            .route("/console/commands/{id}", get(detail).post(advance))
            .route("/console/commands/{id}/sudo", axum::routing::post(sudo))
            .layer(DefaultBodyLimit::max(256 * 1024))
            .with_state(state.with_live_agent_requirement()),
    )
}

pub(super) async fn visible(pool: &PgPool, context: CheckContext) -> bool {
    if !control::Config::from_env().enabled
        || std::env::var("OTERYN_ADMIN_CONSOLE").as_deref() != Ok("true")
    {
        return false;
    }
    let auth = rbac::Authorizer::new(pool.clone(), web::PortalIdentity::configured(pool.clone()))
        .with_game_flags(rbac::GamePermissionFlags {
            enabled: true,
            deploy: false,
        });
    for op in control::commands::definitions() {
        if can_access(&auth, context, op).await {
            return true;
        }
    }
    false
}

pub(super) async fn can_access(
    auth: &rbac::Authorizer<web::PortalIdentity>,
    context: CheckContext,
    op: &control::catalog::GameOperation,
) -> bool {
    let Ok(scopes) = control::commands::permissions(op) else {
        return false;
    };
    for scope in scopes {
        if auth.check(context, scope).await.is_err() {
            return false;
        }
    }
    true
}

#[derive(Deserialize)]
struct Selection {
    lang: Option<String>,
    operation: Option<String>,
}

impl Selection {
    fn language(&self, headers: &HeaderMap) -> &'static str {
        super::lang(
            headers,
            None,
            &super::Selection {
                lang: self.lang.clone(),
                ..Default::default()
            },
        )
    }
}

struct Choice {
    name: &'static str,
    risk: String,
    enabled: bool,
    reason: Option<&'static str>,
}

#[derive(Template)]
#[template(
    path = "admin/commands.html",
    config = "src/console/templates/askama.toml"
)]
struct Index {
    lang: &'static str,
    choices: Vec<Choice>,
    operation: Option<&'static control::catalog::GameOperation>,
    schema: String,
    typed: bool,
    fields: Vec<super::typed_command::Field>,
    csrf: String,
}

#[derive(Template)]
#[template(
    path = "admin/command_receipt.html",
    config = "src/console/templates/askama.toml"
)]
struct Detail {
    lang: &'static str,
    id: Uuid,
    op: &'static str,
    effect: String,
    risk: String,
    target: String,
    params: String,
    reason: Option<signer::Reason>,
    can_confirm: bool,
    can_approve: bool,
    needs_sudo: bool,
    requires_totp: bool,
    confirm_token: String,
    approve_token: String,
    reject_token: String,
    status: String,
    result: Option<String>,
    csrf: String,
    message: Option<String>,
    due_at: Option<String>,
    schedule_issue: Option<String>,
    scheduled_preview: Option<String>,
    can_cancel: bool,
    is_scheduled: bool,
    timed_out: bool,
    related: Option<(Uuid, &'static str)>,
    announcement: Option<&'static str>,
}

impl Index {
    fn route(&self) -> &'static str {
        if self.typed {
            "/console/integrity/commands"
        } else {
            ROOT
        }
    }

    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}
impl Detail {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

pub(super) async fn csrf(session: &BrowserSession) -> Result<String, StatusCode> {
    session
        .csrf_token()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn index(
    State(state): State<Commands>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Query(query): Query<Selection>,
) -> CommandResponse {
    command_index(state, context, session, headers, query, false).await
}

async fn typed_index(
    State(state): State<Commands>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Query(query): Query<Selection>,
) -> CommandResponse {
    command_index(state, context, session, headers, query, true).await
}

async fn command_index(
    state: Commands,
    context: CheckContext,
    session: BrowserSession,
    headers: HeaderMap,
    query: Selection,
    typed: bool,
) -> CommandResponse {
    state.enabled().map_err(|_| StatusCode::NOT_FOUND)?;
    let language = query.language(&headers);
    let auth = state.authorizer();
    let mut choices = Vec::new();
    let mut operation = None;
    let agents = state
        .store
        .agents()
        .await
        .map_err(|error| status(&error.into()))?;
    for op in control::commands::definitions() {
        if !can_access(&auth, context, op).await {
            continue;
        }
        let reason = state.disabled_reason(op, &agents, None);
        let reason = match op.name {
            "sanction.ban.account" if typed => Some("commands-platform-ban"),
            "world.state.set" => Some("world-ops-title"),
            _ => reason,
        };
        if reason.is_none() && query.operation.as_deref() == Some(op.name) {
            operation = Some(op);
        }
        choices.push(Choice {
            name: op.name,
            risk: format!("{:?}", op.minimum),
            enabled: reason.is_none(),
            reason,
        });
    }
    if choices.is_empty() {
        return Err(StatusCode::FORBIDDEN);
    }
    if query
        .operation
        .as_deref()
        .is_some_and(|name| !choices.iter().any(|choice| choice.name == name))
    {
        return Err(StatusCode::NOT_FOUND);
    }
    view_audit(
        &state,
        context,
        "console.command.form_viewed",
        operation.map_or("commands", |op| op.name),
    )
    .await?;
    let schema = operation.map_or_else(String::new, |op| op.params_schema.to_owned());
    let fields = if typed && operation.is_some() {
        super::typed_command::fields(&schema)?
    } else {
        Vec::new()
    };
    Ok(oteryn_web::render(&Index {
        lang: language,
        choices,
        operation,
        schema,
        typed,
        fields,
        csrf: csrf(&session).await?,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    _csrf: String,
    operation: String,
    world_id: Option<String>,
    node_id: Option<String>,
    character_id: Option<String>,
    account_ref: Option<String>,
    params: String,
    due_at: Option<String>,
}

async fn preview(
    State(state): State<Commands>,
    Extension(context): Extension<CheckContext>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    headers: HeaderMap,
    Query(query): Query<Selection>,
    Form(form): Form<Preview>,
) -> CommandResponse {
    let target = control::Target {
        world_id: nonempty(form.world_id),
        node_id: nonempty(form.node_id),
        character_id: nonempty(form.character_id),
        account_ref: nonempty(form.account_ref),
    };
    let lang = query.language(&headers);
    let result = match nonempty(form.due_at) {
        None => {
            state
                .preview(context, &form.operation, target, &form.params)
                .await
        }
        Some(stamp) => match time::OffsetDateTime::parse(
            &stamp,
            &time::format_description::well_known::Rfc3339,
        ) {
            Ok(due) if due.offset() == time::UtcOffset::UTC => {
                state
                    .preview_with_schedule(
                        context,
                        &form.operation,
                        target,
                        &form.params,
                        Some(due),
                    )
                    .await
            }
            _ => Err(control::Error::InvalidInput.into()),
        },
    };
    match result {
        Ok(id) => Ok(receipt_redirect(id, lang)),
        Err(error) => Ok(preview_error(lang, &error)),
    }
}

pub(super) fn preview_error(lang: &'static str, error: &CommandError) -> Response {
    locale::error_page(lang, status(error), text(lang, error_key(error)))
}

async fn typed_preview(
    State(state): State<Commands>,
    Extension(context): Extension<CheckContext>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    headers: HeaderMap,
    Query(query): Query<Selection>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> CommandResponse {
    state.enabled().map_err(|_| StatusCode::NOT_FOUND)?;
    let mut fields = std::collections::BTreeMap::new();
    for (key, value) in pairs {
        if fields.insert(key, value).is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    fields.remove("_csrf").ok_or(StatusCode::BAD_REQUEST)?;
    let operation = fields.remove("operation").ok_or(StatusCode::BAD_REQUEST)?;
    let op = state.operation(&operation).map_err(|e| status(&e.into()))?;
    if !can_access(&state.authorizer(), context, op).await {
        return Err(StatusCode::FORBIDDEN);
    }
    let target = control::Target {
        world_id: nonempty(fields.remove("world_id")),
        node_id: nonempty(fields.remove("node_id")),
        character_id: nonempty(fields.remove("character_id")),
        account_ref: nonempty(fields.remove("account_ref")),
    };
    let schema = super::typed_command::fields(op.params_schema)?;
    let params = super::typed_command::parameters(&schema, fields)?;
    let lang = query.language(&headers);
    match state.preview(context, &operation, target, &params).await {
        Ok(id) => Ok(receipt_redirect(id, lang)),
        Err(error) => Ok(locale::error_page(
            lang,
            status(&error),
            text(lang, error_key(&error)),
        )),
    }
}

async fn submit_preview(
    state: Commands,
    context: CheckContext,
    operation: String,
    target: control::Target,
    params: String,
    lang: &'static str,
) -> CommandResponse {
    let op = state
        .operation(&operation)
        .map_err(|error| status(&error.into()))?;
    if !can_access(&state.authorizer(), context, op).await {
        return Err(StatusCode::FORBIDDEN);
    }
    match state.preview(context, &operation, target, &params).await {
        Ok(id) => Ok(receipt_redirect(id, lang)),
        Err(error) => Ok(preview_error(lang, &error)),
    }
}

pub(super) async fn view_audit(
    state: &Commands,
    context: CheckContext,
    action: &str,
    target: &str,
) -> Result<(), StatusCode> {
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    rbac::mutation_budget(&mut tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    super::integrity_rules::audit(
        &mut tx,
        context,
        action,
        target,
        serde_json::Value::Null,
        serde_json::Value::Null,
    )
    .await?;
    tx.commit()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

async fn access(
    state: &Commands,
    context: CheckContext,
    id: Uuid,
) -> Result<
    (
        Intent,
        &'static control::catalog::GameOperation,
        Option<Schedule>,
    ),
    StatusCode,
> {
    let intent = state.intent(id).await.map_err(|e| status(&e.into()))?;
    let op = control::commands::definitions()
        .find(|op| op.name == intent.operation)
        .ok_or(StatusCode::NOT_FOUND)?;
    let schedule = state.schedule(id).await.map_err(|e| status(&e))?;
    let related = intent.requester == context.account
        || intent.approved_by == Some(context.account)
        || intent.rejected_by == Some(context.account)
        || schedule
            .as_ref()
            .and_then(|s| s.approval.as_ref())
            .is_some_and(|a| a.approver == context.account);
    let awaiting_approval = if related {
        false
    } else {
        state
            .reviewable(&intent, context.account, op)
            .await
            .map_err(|e| status(&e))?
    };
    if !(related || awaiting_approval) || !can_access(&state.authorizer(), context, op).await {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok((intent, op, schedule))
}

async fn detail(
    State(state): State<Commands>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<Selection>,
) -> CommandResponse {
    render_detail(state, context, session, id, query.language(&headers), None).await
}

async fn render_detail(
    state: Commands,
    context: CheckContext,
    session: BrowserSession,
    id: Uuid,
    lang: &'static str,
    error: Option<CommandError>,
) -> CommandResponse {
    let (intent, op, schedule) = access(&state, context, id).await?;
    let requester = intent.requester == context.account;
    let fresh = intent.created_at + time::Duration::minutes(15) > time::OffsetDateTime::now_utc();
    let disabled = if fresh && intent.dispatched.is_none() {
        let agents = state
            .store
            .agents()
            .await
            .map_err(|error| status(&error.into()))?;
        state.disabled_reason(op, &agents, Some(&intent.target.0))
    } else {
        None
    };
    use control::commands::{AnnouncementStatus, announcement_status, world_preview};
    let link = world_preview(&state.pool, id)
        .await
        .map_err(|e| status(&e.into()))?;
    let mut announcement = None;
    let mut related = None;
    if let Some(link) = &link {
        if let Some(broadcast) = link.broadcast {
            related = Some((broadcast, "world-ops-broadcast-preview"));
            if intent.dispatched.is_none() {
                announcement = match announcement_status(&state.pool, broadcast)
                    .await
                    .map_err(|e| status(&e.into()))?
                {
                    AnnouncementStatus::Succeeded => None,
                    AnnouncementStatus::Waiting => Some("world-ops-broadcast-waiting"),
                    AnnouncementStatus::Refused => Some("world-ops-broadcast-refused"),
                    AnnouncementStatus::Unknown => Some("world-ops-broadcast-unknown"),
                };
            }
        } else if let Some(restart) = link.restart {
            related = Some((restart, "world-ops-restart-preview"));
        }
    }
    let enabled = disabled.is_none() && state.operation(op.name).is_ok();
    let pending = schedule
        .as_ref()
        .is_none_or(|s| s.state == "pending" && s.cancellable());
    let can_confirm = enabled
        && pending
        && fresh
        && requester
        && intent.reason.is_none()
        && announcement.is_none();
    let mut scheduled_preview = None;
    let mut initial_preview_issue = None;
    if let Some(preview_id) = schedule.as_ref().and_then(|s| s.preview_id) {
        if let Some(request) = state
            .store
            .get(preview_id)
            .await
            .map_err(|e| status(&e.into()))?
            && (request.expires_at <= time::OffsetDateTime::now_utc()
                || matches!(
                    request.status,
                    control::Status::Failed
                        | control::Status::Rejected
                        | control::Status::Cancelled
                        | control::Status::Expired
                ))
        {
            initial_preview_issue = Some("commands-schedule-preview-unavailable");
        }
        scheduled_preview = state
            .store
            .results(preview_id, 1)
            .await
            .map_err(|e| status(&e.into()))?
            .first()
            .filter(|row| row.payload["dry_run_preview"].is_object())
            .map(|row| {
                pretty(&serde_json::json!({
                    "preview": row.payload["dry_run_preview"],
                    "effective_revision": row.payload["effective_revision"],
                }))
            })
            .transpose()?;
    }
    let can_approve = enabled
        && pending
        && announcement.is_none()
        && state
            .reviewable(&intent, context.account, op)
            .await
            .map_err(|e| status(&e))?;
    let mut result = None;
    let mut timed_out = false;
    let status_label = if let Some(request_id) = intent.dispatched {
        let request = state
            .store
            .get(request_id)
            .await
            .map_err(|e| status(&e.into()))?
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let invalid_result_seen: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1
            AND action='console.command.result_refused')",
        )
        .bind(request_id)
        .fetch_one(&state.pool)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let mut result_status = None;
        {
            result = state
                .store
                .results(request_id, 1)
                .await
                .map_err(|e| status(&e.into()))?
                .into_iter()
                .next()
                .filter(|row| {
                    row.status != control::Status::Succeeded
                        || control::result_schema::valid_operation_result(
                            &request.operation,
                            request.operation_version,
                            &request.params,
                            &row.payload["result"],
                        )
                })
                .map(|row| {
                    result_status = Some(row.status);
                    pretty(&serde_json::json!({
                        "result": row.payload.get("result"),
                        "progress": row.payload.get("progress"),
                        "game_ledger_id": row.game_ledger_id,
                        "error_code": row.error_code,
                    }))
                })
                .transpose()?;
        }
        let refused = invalid_result_seen
            && !matches!(
                result_status,
                Some(
                    control::Status::Succeeded
                        | control::Status::Failed
                        | control::Status::Rejected
                        | control::Status::Cancelled
                        | control::Status::Expired
                )
            );
        let outcome_unknown = link.is_some()
            && (request.status == control::Status::Expired
                || (request.status == control::Status::Succeeded && result.is_none())
                || (request.expires_at <= time::OffsetDateTime::now_utc()
                    && matches!(
                        request.status,
                        control::Status::Queued
                            | control::Status::Delivered
                            | control::Status::Accepted
                            | control::Status::InProgress
                    )));
        if link.as_ref().is_some_and(|link| link.restart.is_some()) {
            if refused
                || matches!(
                    request.status,
                    control::Status::Failed
                        | control::Status::Rejected
                        | control::Status::Cancelled
                )
            {
                announcement = Some("world-ops-broadcast-refused");
            } else if outcome_unknown {
                announcement = Some("world-ops-broadcast-unknown");
            }
        }
        timed_out = !refused
            && (request.status == control::Status::Expired && result.is_none()
                || matches!(
                    request.status,
                    control::Status::Queued | control::Status::Delivered
                ) && request.expires_at <= time::OffsetDateTime::now_utc());
        let key = if refused {
            "commands-result-refused".into()
        } else if outcome_unknown {
            "world-ops-outcome-unknown".into()
        } else if control::commands::CHARACTER_ACTIONS.contains(&op.name) {
            dispatched_status(
                request.status,
                result_status,
                request.expires_at <= time::OffsetDateTime::now_utc(),
            )
        } else if op.name != "node.drain" && timed_out {
            "commands-history-timed-out".into()
        } else if op.name != "node.drain"
            && request.status == control::Status::Expired
            && result.is_some()
        {
            receipt_status(request.status, true)
        } else if op.name == "node.drain" {
            receipt_key(
                request.status.as_str(),
                request.expires_at <= time::OffsetDateTime::now_utc(),
                result.is_some(),
                refused,
            )
        } else {
            receipt_status_key(
                request.status,
                request.expires_at <= time::OffsetDateTime::now_utc(),
                refused,
                result.is_some(),
            )
        };
        text(lang, &key)
    } else if let Some(s) = &schedule {
        let key = if s.state == "pending" {
            if !fresh || s.due_at <= time::OffsetDateTime::now_utc() {
                "commands-status-expired"
            } else if intent.reason.is_none() {
                "commands-preview"
            } else if let Some(issue) = initial_preview_issue {
                issue
            } else if scheduled_preview.is_none() {
                "commands-schedule-awaiting-preview"
            } else {
                "commands-pending"
            }
        } else {
            match s.state.as_str() {
                "scheduled" => "commands-history-scheduled",
                "cancelled" => "commands-status-cancelled",
                _ => "commands-history-needs-reconfirmation",
            }
        };
        text(lang, key)
    } else if intent.rejected_by.is_some() {
        text(lang, "commands-status-rejected")
    } else if !fresh {
        text(lang, "commands-status-expired")
    } else if intent.reason.is_some() {
        text(lang, "commands-pending")
    } else {
        text(lang, "commands-preview")
    };
    let requires_totp = op.minimum >= signer::RiskClass::R3;
    let needs_sudo = if (can_confirm || can_approve) && requires_totp {
        let mut connection = state
            .pool
            .acquire()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        control::controls::http::enforcement_step_up::current_timestamp(&mut connection, context)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .is_none()
    } else if can_confirm || can_approve {
        let proof = context.session_proof.ok_or(StatusCode::FORBIDDEN)?;
        !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM web_sessions
            WHERE id_hash=$1 AND account_id=$2 AND sudo_until>clock_timestamp()+interval '10 minutes'
            AND sudo_until<=clock_timestamp()+interval '15 minutes')")
            .bind(proof.session_hash.as_slice()).bind(context.account).fetch_one(&state.pool)
            .await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    } else {
        false
    };
    view_audit(
        &state,
        context,
        "console.command.receipt_viewed",
        &id.to_string(),
    )
    .await?;
    let mut response = oteryn_web::render(&Detail {
        lang,
        id,
        op: op.name,
        effect: text(lang, &op.name.replace('.', "-")),
        risk: format!("{:?}", op.minimum),
        target: pretty(&intent.target.0)?,
        params: pretty(&intent.params)?,
        reason: intent.reason.as_ref().map(|reason| reason.0.clone()),
        can_confirm,
        can_approve,
        needs_sudo,
        requires_totp,
        confirm_token: intent
            .decision_token("confirm", schedule.as_ref())
            .map_err(|e| status(&e.into()))?,
        approve_token: intent
            .decision_token("approve", schedule.as_ref())
            .map_err(|e| status(&e.into()))?,
        reject_token: intent
            .decision_token("reject", schedule.as_ref())
            .map_err(|e| status(&e.into()))?,
        status: status_label,
        result,
        csrf: csrf(&session).await?,
        due_at: schedule.as_ref().map(|s| s.due_at.to_string()),
        schedule_issue: schedule
            .as_ref()
            .and_then(|s| s.issue.as_ref())
            .map(|key| text(lang, key)),
        scheduled_preview,
        can_cancel: requester && schedule.as_ref().is_some_and(Schedule::cancellable),
        is_scheduled: schedule.is_some(),
        timed_out,
        message: error
            .as_ref()
            .filter(|error| {
                !(matches!(error, CommandError::Announcement) && announcement.is_some())
            })
            .map(|error| {
                if requires_totp && matches!(error, CommandError::Sudo) {
                    "commands-totp-confirm"
                } else {
                    error_key(error)
                }
            })
            .or(disabled)
            .map(|key| text(lang, key)),
        related,
        announcement,
    });
    if let Some(error) = error {
        *response.status_mut() = status(&error);
    }
    Ok(response)
}

fn receipt_status(status: control::Status, has_result: bool) -> String {
    if status == control::Status::Expired && !has_result {
        "commands-timeout-unknown".into()
    } else {
        format!("commands-status-{}", status.as_str().replace('_', "-"))
    }
}

fn dispatched_status(
    status: control::Status,
    receipt: Option<control::Status>,
    past_expiry: bool,
) -> String {
    use control::Status::*;
    let displayed = match receipt {
        Some(Succeeded | Failed | Rejected | Cancelled) => receipt,
        Some(Expired) => None,
        _ if past_expiry || status == Expired => None,
        Some(Accepted | InProgress) => receipt,
        _ if status == Queued || status == Delivered => Some(status),
        _ => None,
    };
    displayed.map_or_else(
        || "commands-outcome-unknown".into(),
        |status| format!("commands-status-{}", status.as_str().replace('_', "-")),
    )
}

fn receipt_key(status: &str, timed_out: bool, has_receipt: bool, refused: bool) -> String {
    if refused {
        return "commands-result-refused".into();
    }
    if status == "expired"
        || (timed_out && matches!(status, "queued" | "delivered" | "accepted" | "in_progress"))
        || (status == "succeeded" && !has_receipt)
    {
        return "commands-outcome-unknown".into();
    }
    format!("commands-status-{}", status.replace('_', "-"))
}

fn receipt_status_key(
    status: control::Status,
    past_deadline: bool,
    refused: bool,
    has_receipt: bool,
) -> String {
    use control::Status;
    if status == Status::Expired
        || (past_deadline
            && matches!(
                status,
                Status::Queued | Status::Delivered | Status::Accepted | Status::InProgress
            ))
    {
        "commands-outcome-unknown".into()
    } else if refused || (status == Status::Succeeded && !has_receipt) {
        "commands-result-refused".into()
    } else {
        format!("commands-status-{}", status.as_str().replace('_', "-"))
    }
}

fn pretty(value: &impl serde::Serialize) -> Result<String, StatusCode> {
    serde_json::to_string_pretty(value).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Advance {
    Confirm {
        _csrf: String,
        binding: Option<String>,
        code: String,
        reason: String,
        ticket_ref: Option<String>,
    },
    Approve {
        _csrf: String,
        binding: Option<String>,
    },
    Cancel {
        _csrf: String,
    },
    Reject {
        _csrf: String,
        binding: Option<String>,
    },
}

async fn advance(
    State(state): State<Commands>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    (Path(id), headers, Query(query)): (Path<Uuid>, HeaderMap, Query<Selection>),
    Form(form): Form<Advance>,
) -> CommandResponse {
    let lang = query.language(&headers);
    let (action, binding) = match form {
        Advance::Confirm {
            code,
            reason,
            ticket_ref,
            binding,
            ..
        } => (
            Action::Confirm(signer::Reason {
                code,
                text: reason,
                ticket_ref: nonempty(ticket_ref),
            }),
            binding,
        ),
        Advance::Approve { binding, .. } => (Action::Approve, binding),
        Advance::Cancel { .. } => (Action::Cancel, None),
        Advance::Reject { binding, .. } => (Action::Reject, binding),
    };
    access(&state, context, id).await?;
    match state
        .advance_browser(context, id, action, binding.as_deref())
        .await
    {
        Ok(receipt) => Ok(receipt_redirect(receipt, lang)),
        Err(error) => render_detail(state, context, session, id, lang, Some(error)).await,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sudo {
    _csrf: String,
    password: Option<String>,
    code: Option<String>,
}

async fn sudo(
    State(state): State<Commands>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    ClientSource(peer): ClientSource,
    (Path(id), headers, Query(query)): (Path<Uuid>, HeaderMap, Query<Selection>),
    Form(form): Form<Sudo>,
) -> CommandResponse {
    let (intent, op, schedule) = access(&state, context, id).await?;
    state.operation(op.name).map_err(|e| status(&e.into()))?;
    if schedule
        .as_ref()
        .is_some_and(|s| !s.cancellable() || s.state != "pending")
        || intent.dispatched.is_some()
        || intent.rejected_by.is_some()
        || (intent.requester == context.account && intent.reason.is_some())
    {
        return Err(StatusCode::CONFLICT);
    }
    let mut keys = Keys::source(peer);
    keys.account = Some(context.account.to_string());
    RateLimiter::new(state.pool.clone())
        .check(NamedPolicy::IdentitySecurityMutation, &[keys])
        .await
        .map_err(|e| e.status())?;
    let proof = context.session_proof.ok_or(StatusCode::FORBIDDEN)?;
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    rbac::mutation_budget(&mut tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let authority = state.authorizer();
    let scopes = control::commands::permissions(op).map_err(|e| status(&e.into()))?;
    rbac::authorize_mutation(&mut tx, &[], &authority, context, &scopes)
        .await
        .map_err(|e| status(&e.into()))?;
    let lang = query.language(&headers);
    if op.minimum >= signer::RiskClass::R3 {
        use control::controls::Refusal;
        let code = form
            .code
            .filter(|_| form.password.is_none())
            .ok_or(StatusCode::BAD_REQUEST)?;
        tx.commit()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        return match control::controls::http::enforcement_step_up::verify(
            &state.pool,
            &session,
            &code,
        )
        .await
        {
            Ok(()) => Ok(receipt_redirect(id, lang)),
            Err(Refusal::RateLimited) => Err(StatusCode::TOO_MANY_REQUESTS),
            Err(Refusal::InvalidInput | Refusal::Denied) => {
                render_detail(state, context, session, id, lang, Some(CommandError::Sudo)).await
            }
            Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
        };
    }
    let password = form
        .password
        .filter(|_| form.code.is_none())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let (account, hash) = oteryn_identity::credentials::authenticated(&mut tx, &proof.session_hash)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::FORBIDDEN)?;
    if account != context.account
        || !oteryn_identity::credentials::verify(password, hash)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        tx.rollback()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        return render_detail(state, context, session, id, lang, Some(CommandError::Sudo)).await;
    }
    let until = oteryn_identity::credentials::record_sudo_confirmation(&mut tx, account)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let rotation = oteryn_web::session::rotate_in_transaction(&session, &mut tx, until)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    crate::audit::append(
        &mut tx,
        crate::audit::Entry {
            context: crate::audit::AuditContext {
                actor: Some(account),
                request_id: id,
            },
            action: "console.command.sudo_confirmed",
            target: &id.to_string(),
            before: serde_json::Value::Null,
            after: serde_json::Value::Null,
        },
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    tx.commit()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    oteryn_web::session::apply_rotation(&session, rotation).await;
    Ok(receipt_redirect(id, lang))
}

pub(super) fn receipt_redirect(id: Uuid, lang: &str) -> Response {
    Redirect::to(&format!("{ROOT}/{id}?lang={lang}")).into_response()
}

pub(super) fn status(error: &CommandError) -> StatusCode {
    use control::Error as C;
    match error {
        CommandError::Store(C::Disabled | C::NotFound) => StatusCode::NOT_FOUND,
        CommandError::Store(C::InvalidInput) => StatusCode::BAD_REQUEST,
        CommandError::Store(C::Conflict) | CommandError::Expired | CommandError::Announcement => {
            StatusCode::CONFLICT
        }
        CommandError::Store(C::SelfApproval)
        | CommandError::Sudo
        | CommandError::Denied
        | CommandError::Authorization(rbac::Error::Denied) => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

pub(super) fn error_key(error: &CommandError) -> &'static str {
    match error {
        CommandError::Sudo => "commands-sudo-required",
        CommandError::Announcement => "world-ops-broadcast-waiting",
        CommandError::Unavailable(reason) => reason,
        CommandError::Expired => "commands-status-expired",
        CommandError::Store(control::Error::SelfApproval) => "commands-self-approval",
        CommandError::Store(control::Error::InvalidInput) => "commands-invalid",
        CommandError::Store(control::Error::Conflict) => "commands-conflict",
        _ => "commands-refused",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adm2_ops_receipt_without_game_result_renders_unavailable() -> Result<(), askama::Error> {
        let receipt = Detail {
            lang: "en",
            id: Uuid::now_v7(),
            op: "world.restart",
            effect: String::new(),
            risk: "R3".into(),
            target: "world-a".into(),
            params: "{}".into(),
            reason: None,
            can_confirm: false,
            can_approve: false,
            needs_sudo: false,
            requires_totp: true,
            confirm_token: String::new(),
            approve_token: String::new(),
            reject_token: String::new(),
            status: text("en", &receipt_status(control::Status::Expired, false)),
            result: None,
            csrf: String::new(),
            message: None,
            due_at: None,
            schedule_issue: None,
            scheduled_preview: None,
            can_cancel: false,
            is_scheduled: false,
            timed_out: false,
            related: None,
            announcement: None,
        };
        let html = receipt.render()?;
        assert!(html.contains("Timed out, outcome unknown"));
        assert!(html.contains("<p>Unavailable</p>"));
        assert_eq!(
            receipt_status(control::Status::Expired, true),
            "commands-status-expired"
        );
        Ok(())
    }

    #[test]
    fn adm2_character_actions_timeout_requires_receipt_for_success() {
        use control::Status::*;
        for (status, receipt) in [
            (Expired, None),
            (Delivered, None),
            (InProgress, Some(InProgress)),
            (Succeeded, None),
            (Expired, Some(Expired)),
        ] {
            assert_eq!(
                dispatched_status(status, receipt, true),
                "commands-outcome-unknown"
            );
        }
        assert_eq!(
            dispatched_status(Succeeded, Some(Succeeded), true),
            "commands-status-succeeded"
        );
    }

    #[test]
    fn adm2_integrity_command_timeout_never_shows_success() {
        use control::Status;
        assert_eq!(
            receipt_status_key(Status::Delivered, true, false, false),
            "commands-outcome-unknown"
        );
        assert_eq!(
            receipt_status_key(Status::Expired, false, false, true),
            "commands-outcome-unknown"
        );
        assert_eq!(
            receipt_status_key(Status::Succeeded, true, false, false),
            "commands-result-refused"
        );
        assert_eq!(
            receipt_status_key(Status::Succeeded, true, false, true),
            "commands-status-succeeded"
        );
    }

    #[tokio::test]
    async fn adm2_integrity_commands_require_allowlist_and_connected_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool =
            sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
        let store = control::Store::new(pool.clone(), control::Config { enabled: true });
        let signer = Some((Arc::new(signer::KeyRing::new(true)), "fixture".into()));
        let op = control::commands::definitions()
            .find(|op| op.name == "world.restart")
            .ok_or("world.restart is missing from the command catalog")?;
        let state = Commands::new(pool.clone(), store.clone(), signer.clone(), true);
        assert_eq!(
            state.disabled_reason(op, &[], None),
            Some("commands-not-allowlisted")
        );
        let state = Commands::new(
            pool,
            store.with_phase2_allowlist(control::Phase2Allowlist::new(vec![op.name.into()])?),
            signer,
            true,
        );
        let mut agent = control::Agent {
            agent_id: "agent-a".into(),
            build: "fixture".into(),
            catalog_digest: vec![0; 32],
            advertised_operations: sqlx::types::Json(vec![control::AdvertisedOperation {
                operation: op.name.into(),
                operation_version: 1,
                kind: control::Kind::Command,
            }]),
            served_worlds: vec!["world-a".into()],
            served_nodes: vec![],
            owner_epoch: 1,
            last_seen_at: time::OffsetDateTime::UNIX_EPOCH,
            connected: false,
        };
        assert_eq!(
            state.disabled_reason(op, std::slice::from_ref(&agent), None),
            Some("commands-agent-unavailable")
        );
        agent.connected = true;
        assert_eq!(
            state.disabled_reason(op, std::slice::from_ref(&agent), None),
            None
        );
        let mut other = agent.clone();
        other.agent_id = "agent-b".into();
        other.owner_epoch += 1;
        other.advertised_operations.0.clear();
        assert_eq!(
            state.disabled_reason(op, &[agent, other], None),
            Some("commands-agent-unavailable")
        );
        Ok(())
    }

    #[test]
    fn adm2_commands_browser_confirmation_and_approval_forms_decode()
    -> Result<(), serde_urlencoded::de::Error> {
        let form: Advance = serde_urlencoded::from_str(
            "_csrf=test&action=confirm&code=MAINTENANCE&reason=Scheduled+restart&ticket_ref=",
        )?;
        assert!(matches!(form, Advance::Confirm { code, reason, .. }
            if code == "MAINTENANCE" && reason == "Scheduled restart"));
        let approval: Advance = serde_urlencoded::from_str("_csrf=test&action=approve")?;
        assert!(matches!(approval, Advance::Approve { .. }));
        assert!(
            serde_urlencoded::from_str::<Advance>("_csrf=test&action=approve&reason=edited")
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn adm2_integrity_timeout_and_missing_receipt_never_show_success() {
        for status in ["queued", "delivered", "accepted", "in_progress", "expired"] {
            assert_eq!(
                receipt_key(status, true, false, false),
                "commands-outcome-unknown"
            );
        }
        assert_eq!(
            receipt_key("succeeded", false, false, false),
            "commands-outcome-unknown"
        );
        assert_eq!(
            receipt_key("succeeded", true, true, false),
            "commands-status-succeeded"
        );
        assert_eq!(
            receipt_key("failed", true, false, true),
            "commands-result-refused"
        );
    }

    #[test]
    fn adm2_commands_localizes_status_and_effect() {
        for lang in ["en", "pl"] {
            for op in control::commands::definitions() {
                let key = op.name.replace('.', "-");
                assert!(
                    locale::message(lang, &key, None, false).is_some(),
                    "{lang} {key}"
                );
            }
            assert!(locale::message(lang, "commands-result-refused", None, false).is_some());
        }
    }
}
