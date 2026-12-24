//! Guarded, CSRF-protected staff pages for phase-2 command intents.
use super::*;
use crate::control::{
    self,
    commands::{Action, CommandError, Commands, Intent, Review, Schedule},
    signer,
};
use axum::extract::{DefaultBodyLimit, Path};
use oteryn_web::ratelimit::{ClientSource, Keys, NamedPolicy, RateLimiter};

mod typed;

type CommandResponse = Result<Response, StatusCode>;
const ROOT: &str = "/console/commands";
pub(super) const HISTORY: &str = "/console/commands/history";

pub(super) fn routes(enabled: bool, channel: &StoredChannel) -> Router {
    if !enabled || channel.store.enabled().is_err() {
        return Router::new();
    }
    let state = channel.commands(enabled);
    let character_actions = super::character_actions::routes(&state)
        .layer(Extension(channel.clone()))
        .merge(control::recovery::routes(state.clone()));
    character_actions.merge(
        Router::new()
            .merge(typed::routes())
            .route(HISTORY, get(super::command_history::page))
            .route(ROOT, get(index).post(preview))
            .route(
                "/console/integrity/commands",
                get(typed_index).post(typed_preview),
            )
            .route("/console/commands/{id}", get(detail).post(advance))
            .route("/console/commands/{id}/sudo", axum::routing::post(sudo))
            .layer(DefaultBodyLimit::max(256 * 1024))
            .with_state(state),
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
    for op in control::commands::definitions().filter(|op| !op.name.starts_with("sanction.")) {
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
    let Ok(scopes) = control::commands::required_permissions(op) else {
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
    worlds_visible: bool,
    lang: &'static str,
    choices: Vec<Choice>,
    operation: Option<&'static control::catalog::GameOperation>,
    schema: String,
    typed: bool,
    show_capabilities: bool,
    show_approvals: bool,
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
    confirm_target: Option<String>,
    params: String,
    reason: Option<signer::Reason>,
    can_confirm: bool,
    can_approve: bool,
    can_execute: bool,
    needs_sudo: bool,
    sudo_requires_totp: bool,
    requires_step_up: bool,
    has_fresh_totp: bool,
    confirmation_target: Option<String>,
    decision_digest: Option<String>,
    confirm_token: String,
    approve_token: String,
    reject_token: String,
    execute_token: String,
    single_operator: bool,
    status: String,
    result: Option<String>,
    csrf: String,
    message: Option<String>,
    due_at: Option<String>,
    reconfirm: String,
    schedule_issue: Option<String>,
    scheduled_preview: Option<String>,
    drain_preview_id: Option<Uuid>,
    can_cancel: bool,
    is_scheduled: bool,
    timed_out: bool,
    related: Option<(Uuid, &'static str)>,
    announcement: Option<&'static str>,
    acknowledgement: Option<String>,
    ticket_required: bool,
    /// What became of an executed placement that has no proven outcome.
    placement: Option<&'static str>,
}

impl Detail {
    fn needs_totp(&self) -> bool {
        (self.can_confirm || self.can_approve || self.can_execute)
            && self.requires_step_up
            && !self.has_fresh_totp
    }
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
    for op in control::commands::definitions().filter(|op| !op.name.starts_with("sanction.")) {
        if !can_access(&auth, context, op).await {
            continue;
        }
        let reason = if !control::commands::generic_command(op) {
            Some("world-ops-title")
        } else {
            state.disabled_reason(op, &agents, None)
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
        &state.pool,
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
        worlds_visible: auth.check(context, Permission::GameWorldRead).await.is_ok()
            || auth.check(context, Permission::GameNodeRead).await.is_ok(),
        lang: language,
        choices,
        operation,
        schema,
        typed,
        show_capabilities: auth.check(context, Permission::GameOpsRead).await.is_ok(),
        show_approvals: auth
            .check(context, super::approvals::PERMISSION)
            .await
            .is_ok(),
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
    let result = match preview_due_at(form.due_at) {
        Ok(due) => {
            state
                .preview_with_schedule(context, &form.operation, target, &form.params, due)
                .await
        }
        Err(error) => Err(error),
    };
    match result {
        Ok(id) => Ok(receipt_redirect(id, lang)),
        Err(error) => Ok(preview_error(lang, &error)),
    }
}

fn schedule_time(raw: Option<String>) -> Result<Option<time::OffsetDateTime>, StatusCode> {
    nonempty(raw)
        .map(|stamp| {
            time::OffsetDateTime::parse(&stamp, &time::format_description::well_known::Rfc3339)
                .ok()
                .filter(|due| due.offset() == time::UtcOffset::UTC)
                .ok_or(StatusCode::BAD_REQUEST)
        })
        .transpose()
}

pub(super) fn preview_error(lang: &'static str, error: &CommandError) -> Response {
    locale::error_page(lang, status(error), text(lang, error_key(error)))
}

fn preview_due_at(value: Option<String>) -> Result<Option<time::OffsetDateTime>, CommandError> {
    schedule_time(value).map_err(|_| control::Error::InvalidInput.into())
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
    let (params, due) = typed_preview_params(op, fields)?;
    let lang = query.language(&headers);
    match state
        .preview_with_schedule(context, &operation, target, &params, due)
        .await
    {
        Ok(id) => Ok(receipt_redirect(id, lang)),
        Err(error) => Ok(locale::error_page(
            lang,
            status(&error),
            text(lang, error_key(&error)),
        )),
    }
}

fn typed_preview_params(
    op: &control::catalog::GameOperation,
    fields: std::collections::BTreeMap<String, String>,
) -> Result<(String, Option<time::OffsetDateTime>), StatusCode> {
    typed_schedule_params(op.params_schema, fields)
}

fn typed_schedule_params(
    schema: &str,
    mut fields: std::collections::BTreeMap<String, String>,
) -> Result<(String, Option<time::OffsetDateTime>), StatusCode> {
    let due = preview_due_at(fields.remove("due_at")).map_err(|e| status(&e))?;
    let schema = super::typed_command::fields(schema)?;
    Ok((super::typed_command::parameters(&schema, fields)?, due))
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
    pool: &PgPool,
    context: CheckContext,
    action: &str,
    target: &str,
) -> Result<(), StatusCode> {
    super::access::audit_view(pool, context, action, target)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

pub(super) async fn audit_view_with_data(
    pool: &PgPool,
    context: CheckContext,
    action: &str,
    target: &str,
    data: serde_json::Value,
) -> Result<(), StatusCode> {
    let mut tx = pool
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
        data,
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
    let op = control::commands::all_definitions()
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
    if !can_access(&state.authorizer(), context, op).await
        || !related
            && !state
                .reviewable(&intent, op, context.account)
                .await
                .map_err(|error| status(&error))?
    {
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
    let enabled = disabled.is_none() && state.command(op.name).is_ok();
    let pending = schedule
        .as_ref()
        .is_none_or(|s| s.state == "pending" && s.cancellable());
    let can_confirm = enabled
        && pending
        && intent.confirmable(context.account, time::OffsetDateTime::now_utc())
        && announcement.is_none();
    let mut preview_issue = None;
    let (scheduled_preview, approval_digest) = if let Some((preview, digest)) = state
        .approval_preview(&intent, schedule.as_ref())
        .await
        .map_err(|e| status(&e))?
    {
        (Some(pretty(&preview)?), Some(digest))
    } else {
        if let Some(id) = state
            .initial_preview_id(intent.id, schedule.as_ref())
            .await
            .map_err(|e| status(&e.into()))?
            && let Some(request) = state.store.get(id).await.map_err(|e| status(&e.into()))?
        {
            if intent.dispatched.is_some()
                || schedule.as_ref().is_some_and(|s| s.state != "pending")
            {
                let rows = state
                    .store
                    .results(id, 1)
                    .await
                    .map_err(|e| status(&e.into()))?;
                let preview = rows
                    .first()
                    .filter(|row| row.payload["dry_run_preview"].is_object())
                    .map(|row| {
                        pretty(&serde_json::json!({
                            "preview": row.payload["dry_run_preview"],
                            "effective_revision": row.payload["effective_revision"],
                        }))
                    })
                    .transpose()?;
                (preview, None)
            } else {
                let row = state
                    .store
                    .results(id, 1)
                    .await
                    .map_err(|e| status(&e.into()))?
                    .into_iter()
                    .next()
                    .filter(|row| {
                        row.status == request.status
                            && request.agent_id.as_deref() == Some(&row.agent_id)
                    });
                preview_issue = row
                    .and_then(|row| refused_check(lang, row.status, row.error_code.as_deref()))
                    .or_else(|| {
                        preview_problem(
                            request.status,
                            request.expires_at,
                            time::OffsetDateTime::now_utc(),
                        )
                        .map(|key| text(lang, key))
                    });
                (None, None)
            }
        } else {
            (None, None)
        }
    };
    let can_approve = enabled
        && pending
        && announcement.is_none()
        && approval_digest.is_some()
        && state
            .reviewable(&intent, op, context.account)
            .await
            .map_err(|e| status(&e))?;
    let single_operator = control::commands::single_operator(op.name);
    let now = time::OffsetDateTime::now_utc();
    let can_execute =
        enabled && approval_digest.is_some() && intent.ready_to_execute(context.account, now);
    let mut result = None;
    let mut timed_out = false;
    let mut placement = None;
    let status_label = if schedule
        .as_ref()
        .is_some_and(|s| s.state == "needs-reconfirmation")
    {
        text(lang, "commands-history-needs-reconfirmation")
    } else if let Some(request_id) = intent.dispatched {
        let request = state
            .store
            .get(request_id)
            .await
            .map_err(|e| status(&e.into()))?
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        placement = control::commands::placement::notice(&request);
        let unsent = control::commands::placement::unsent(&request);
        let invalid_receipt: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1
            AND action='console.command.result_refused')
            AND NOT EXISTS(SELECT 1 FROM admin_control_results WHERE request_id=$1
               AND status IN ('succeeded','failed','rejected','cancelled','expired'))",
        )
        .bind(request_id)
        .fetch_one(&state.pool)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let mut result_status = None;
        let mut message_not_delivered = false;
        result = state
            .store
            .results(request_id, 1)
            .await
            .map_err(|e| status(&e.into()))?
            .into_iter()
            .next()
            .filter(|row| {
                request.agent_id.as_deref() == Some(&row.agent_id)
                    && (row.status != control::Status::Succeeded
                        || control::result_schema::valid_operation_result(
                            &request.operation,
                            request.operation_version,
                            &request.params,
                            &row.payload["result"],
                        ))
            })
            .map(|row| {
                result_status = Some(row.status);
                message_not_delivered =
                    player_message_not_delivered(op.name, row.status, &row.payload);
                pretty(&serde_json::json!({
                    "result": row.payload.get("result"),
                    "progress": row.payload.get("progress"),
                    "game_ledger_id": row.game_ledger_id,
                    "error_code": row.error_code,
                }))
            })
            .transpose()?;
        let refused = invalid_receipt && result_status.is_none();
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
            && !unsent
            && (request.status == control::Status::Expired && result.is_none()
                || matches!(
                    request.status,
                    control::Status::Queued
                        | control::Status::Delivered
                        | control::Status::Accepted
                        | control::Status::InProgress
                ) && request.expires_at <= time::OffsetDateTime::now_utc());
        let key = if refused {
            "commands-result-refused".into()
        } else if message_not_delivered {
            "commands-message-not-delivered".into()
        } else if unsent {
            "commands-status-expired".into()
        } else if result_status == Some(control::Status::Expired) {
            receipt_status(request.status, true)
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
        } else if op.name == "node.drain" {
            receipt_key(
                request.status.as_str(),
                request.expires_at <= time::OffsetDateTime::now_utc(),
                result.is_some(),
                refused && result.is_none(),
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
            } else if preview_issue.is_some() {
                "commands-history-needs-reconfirmation"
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
    } else if intent.cancelled {
        text(lang, "commands-status-cancelled")
    } else if !fresh {
        text(lang, "commands-status-expired")
    } else if preview_issue.is_some() {
        text(lang, "commands-history-needs-reconfirmation")
    } else if intent.reason.is_some() && approval_digest.is_none() {
        text(lang, "commands-schedule-awaiting-preview")
    } else if intent.reason.is_some() && single_operator {
        text(lang, "commands-execute-ready")
    } else if intent.reason.is_some() {
        text(lang, "commands-pending")
    } else {
        text(lang, "commands-preview")
    };
    let requires_step_up = control::commands::requires_preview(op);
    let (needs_sudo, sudo_requires_totp, has_fresh_totp) = if can_confirm
        || can_approve
        || can_execute
    {
        let proof = context.session_proof.ok_or(StatusCode::FORBIDDEN)?;
        let mut connection = state
            .pool
            .acquire()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let recent_password = sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM web_sessions
            WHERE id_hash=$1 AND account_id=$2 AND sudo_until>clock_timestamp()+interval '10 minutes'
            AND sudo_until<=clock_timestamp()+interval '15 minutes')")
            .bind(proof.session_hash.as_slice()).bind(context.account).fetch_one(&mut *connection)
            .await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let has_fresh_totp = requires_step_up
            && (control::commands::recent_totp(
                &mut connection,
                context.account,
                &proof.session_hash,
                Some(id),
            )
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .is_some()
                || control::commands::command_totp(&mut *connection, context, id)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
                    .is_some());
        let sudo_requires_totp = !recent_password
            && (requires_step_up
                || oteryn_identity::mfa::confirmed(&mut *connection, context.account)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?);
        (!recent_password, sudo_requires_totp, has_fresh_totp)
    } else {
        (false, false, false)
    };
    view_audit(
        &state.pool,
        context,
        "console.command.receipt_viewed",
        &id.to_string(),
    )
    .await?;
    let confirmation_target = (can_confirm && (requires_step_up || schedule.is_some()))
        .then(|| intent.confirmation_target());
    let decision_digest = if confirmation_target.is_some() {
        Some(
            intent
                .confirmation_digest()
                .map_err(|e| status(&e.into()))?,
        )
    } else {
        approval_digest
    };
    let acknowledgement = ((requires_step_up || schedule.is_some())
        && (can_confirm || can_approve || can_execute))
        .then(|| acknowledgement(&intent, schedule.as_ref(), can_approve || can_execute))
        .transpose()?;
    let mut response = oteryn_web::render(&Detail {
        lang,
        id,
        op: op.name,
        effect: text(lang, &op.name.replace('.', "-")),
        risk: format!("{:?}", control::catalog::risk(op, &intent.params)),
        ticket_required: control::commands::owner_bound(op),
        placement,
        target: pretty(&intent.target.0)?,
        confirm_target: target_confirmation(op, &intent).map(str::to_owned),
        params: pretty(&intent.params)?,
        reason: intent.reason.as_ref().map(|reason| reason.0.clone()),
        can_confirm,
        acknowledgement,
        can_approve,
        can_execute,
        needs_sudo,
        sudo_requires_totp,
        requires_step_up,
        has_fresh_totp,
        confirmation_target,
        decision_digest,
        confirm_token: intent
            .decision_token("confirm", schedule.as_ref())
            .map_err(|e| status(&e.into()))?,
        approve_token: intent
            .decision_token("approve", schedule.as_ref())
            .map_err(|e| status(&e.into()))?,
        reject_token: intent
            .decision_token("reject", schedule.as_ref())
            .map_err(|e| status(&e.into()))?,
        execute_token: intent
            .decision_token("execute", schedule.as_ref())
            .map_err(|e| status(&e.into()))?,
        single_operator,
        status: status_label,
        result,
        csrf: csrf(&session).await?,
        due_at: schedule.as_ref().map(|s| s.due_at.to_string()),
        reconfirm: match (&intent.target.world_id, &intent.target.character_id) {
            (Some(world), Some(character)) if control::commands::owner_bound(op) => {
                super::character_actions::url(lang, world, character)
            }
            _ => format!("/console/commands?lang={lang}&operation={}", op.name),
        },
        schedule_issue: schedule
            .as_ref()
            .and_then(|s| s.issue.as_deref())
            .map(|key| text(lang, key))
            .or(preview_issue),
        scheduled_preview,
        drain_preview_id: schedule
            .as_ref()
            .filter(|_| op.name == "node.drain")
            .and_then(|s| s.preview_id),
        can_cancel: match &schedule {
            Some(schedule) => requester && schedule.cancellable(),
            None => intent.withdrawable(context.account, now),
        },
        is_scheduled: schedule.is_some(),
        timed_out,
        message: error
            .as_ref()
            .filter(|error| {
                !(matches!(error, CommandError::Announcement) && announcement.is_some())
            })
            .map(|error| {
                if requires_step_up && !has_fresh_totp && matches!(error, CommandError::Sudo) {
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

fn preview_problem(
    status: control::Status,
    expires_at: time::OffsetDateTime,
    now: time::OffsetDateTime,
) -> Option<&'static str> {
    use control::Status::*;
    if !initial_preview_unavailable(status, expires_at <= now, false)
        || !preview_refused(status, expires_at <= now)
        || !preview_failed(status, expires_at, now)
    {
        return None;
    }
    match status {
        Expired => Some("commands-status-expired"),
        Succeeded | Failed | Rejected | Cancelled => Some("commands-schedule-preview-unavailable"),
        _ if expires_at <= now => Some("commands-status-expired"),
        _ => None,
    }
}

/// What a signed refusal of a dry run says. A dry run changes nothing.
fn refused_check(lang: &str, status: control::Status, code: Option<&str>) -> Option<String> {
    if !matches!(status, control::Status::Failed | control::Status::Rejected) {
        return None;
    }
    let code = code?;
    let known = match code {
        "ADM_FORBIDDEN" => Some("commands-check-forbidden"),
        "ADM_TARGET_NOT_FOUND" => Some("commands-check-target-missing"),
        "ADM_BUSY" | "ADM_TARGET_UNAVAILABLE" => Some("commands-check-busy"),
        "ADM_PREVIEW_STALE" | "CHAR_CMD_STALE_PRECONDITION" => Some("commands-check-stale"),
        "CHAR_CMD_CHARACTER_IN_SESSION" => Some("commands-check-in-session"),
        "CHAR_CMD_NAME_INVALID" => Some("commands-check-name-invalid"),
        "CHAR_CMD_NAME_UNAVAILABLE" => Some("commands-check-name-unavailable"),
        "CHAR_CMD_OWNER_MISMATCH" => Some("commands-check-owner"),
        _ => None,
    };
    let mut said = text(lang, "commands-check-refused");
    if let Some(key) = known {
        said.push(' ');
        said.push_str(&text(lang, key));
    }
    Some(format!(
        "{said} {}: {code}",
        text(lang, "commands-check-code")
    ))
}

fn preview_refused(status: control::Status, past_expiry: bool) -> bool {
    use control::Status::*;
    matches!(status, Succeeded | Failed | Rejected | Cancelled | Expired) || past_expiry
}

fn player_message_not_delivered(
    operation: &str,
    status: control::Status,
    payload: &serde_json::Value,
) -> bool {
    operation == "player.message"
        && status == control::Status::Succeeded
        && payload["result"]["delivered"].as_bool() == Some(false)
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

fn initial_preview_unavailable(status: control::Status, expired: bool, has_preview: bool) -> bool {
    use control::Status::*;
    expired
        || matches!(status, Failed | Rejected | Cancelled | Expired)
        || (status == Succeeded && !has_preview)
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

fn preview_failed(
    status: control::Status,
    expires_at: time::OffsetDateTime,
    now: time::OffsetDateTime,
) -> bool {
    expires_at <= now
        || matches!(
            status,
            control::Status::Failed
                | control::Status::Rejected
                | control::Status::Cancelled
                | control::Status::Expired
                | control::Status::Succeeded
        )
}

fn acknowledgement(
    intent: &Intent,
    schedule: Option<&Schedule>,
    review: bool,
) -> Result<String, StatusCode> {
    let preview_id = schedule.and_then(|s| s.preview_id).filter(|_| review);
    intent
        .acknowledgement(preview_id, review)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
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
        receipt: Option<Uuid>,
        confirmation: Option<String>,
        code: String,
        reason: String,
        ticket_ref: Option<String>,
        acknowledge: Option<String>,
        target_confirmation: Option<String>,
        review_digest: Option<String>,
    },
    Approve {
        _csrf: String,
        acknowledge: Option<String>,
        review_digest: Option<String>,
        reviewed_intent: Option<Uuid>,
        reviewed_preview: Option<Uuid>,
        binding: Option<String>,
        approve_binding: Option<String>,
        #[serde(rename = "reject_binding")]
        _reject_binding: Option<String>,
        confirmation: Option<String>,
        receipt: Option<Uuid>,
    },
    Execute {
        _csrf: String,
        acknowledge: Option<String>,
        review_digest: Option<String>,
        binding: Option<String>,
        confirmation: Option<String>,
        receipt: Option<Uuid>,
    },
    Cancel {
        _csrf: String,
    },
    Reject {
        _csrf: String,
        review_digest: Option<String>,
        acknowledge: Option<String>,
        binding: Option<String>,
        reject_binding: Option<String>,
        #[serde(rename = "approve_binding")]
        _approve_binding: Option<String>,
        confirmation: Option<String>,
        receipt: Option<Uuid>,
    },
}

fn reviewed_drain_preview(
    intent: Uuid,
    preview: Option<Uuid>,
    reviewed_intent: Option<Uuid>,
    reviewed_preview: Option<Uuid>,
) -> bool {
    reviewed_intent == Some(intent) && preview.is_some() && reviewed_preview == preview
}

fn valid_acknowledgement(
    intent: &Intent,
    preview: Option<Uuid>,
    review: bool,
    provided: Option<&str>,
) -> Result<bool, StatusCode> {
    let expected = intent
        .acknowledgement(preview, review)
        .map_err(|e| status(&e.into()))?;
    Ok(provided == Some(expected.as_str()))
}

fn target_confirmation<'a>(
    op: &control::catalog::GameOperation,
    intent: &'a Intent,
) -> Option<&'a str> {
    if op.minimum < signer::RiskClass::R3 {
        return None;
    }
    intent
        .target
        .character_id
        .as_deref()
        .or(intent.target.account_ref.as_deref())
        .or(intent.target.node_id.as_deref())
        .or(intent.target.world_id.as_deref())
}

impl Advance {
    fn confirms(&self, id: Uuid, world: Option<&str>) -> bool {
        let Some(world) = world else { return true };
        match self {
            Self::Confirm {
                confirmation,
                receipt,
                ..
            }
            | Self::Approve {
                confirmation,
                receipt,
                ..
            }
            | Self::Execute {
                confirmation,
                receipt,
                ..
            }
            | Self::Reject {
                confirmation,
                receipt,
                ..
            } => *receipt == Some(id) && confirmation.as_deref() == Some(world),
            Self::Cancel { .. } => true,
        }
    }
}

#[test]
fn adm2_world_browser_decisions_are_bound_to_target_and_receipt()
-> Result<(), serde_urlencoded::de::Error> {
    let id = Uuid::now_v7();
    let valid: Advance = serde_urlencoded::from_str(&format!(
        "action=approve&_csrf=t&confirmation=alpha&receipt={id}"
    ))?;
    let missing: Advance = serde_urlencoded::from_str("action=approve&_csrf=t")?;
    assert!(valid.confirms(id, Some("alpha")));
    assert!(!valid.confirms(id, Some("beta")));
    assert!(!valid.confirms(Uuid::now_v7(), Some("alpha")));
    assert!(!missing.confirms(id, Some("alpha")));
    Ok(())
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
    let (intent, op, schedule) = access(&state, context, id).await?;
    if !form.confirms(id, target_confirmation(op, &intent)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let confirmation = match &form {
        Advance::Confirm { acknowledge, .. } => Some((acknowledge, false)),
        Advance::Approve { acknowledge, .. }
        | Advance::Execute { acknowledge, .. }
        | Advance::Reject { acknowledge, .. } => Some((acknowledge, true)),
        Advance::Cancel { .. } => None,
    };
    if (control::commands::requires_preview(op) || schedule.is_some())
        && let Some((supplied, review)) = confirmation
        && !valid_acknowledgement(
            &intent,
            schedule
                .as_ref()
                .filter(|_| review)
                .and_then(|s| s.preview_id),
            review,
            supplied.as_deref(),
        )?
    {
        return Ok(preview_error(lang, &control::Error::InvalidInput.into()));
    }
    if let Advance::Approve {
        reviewed_intent,
        reviewed_preview,
        ..
    } = &form
        && op.name == "node.drain"
        && let Some(schedule) = &schedule
        && !reviewed_drain_preview(id, schedule.preview_id, *reviewed_intent, *reviewed_preview)
    {
        return Err(StatusCode::CONFLICT);
    }
    let (action, review) = match form {
        Advance::Confirm {
            code,
            reason,
            ticket_ref,
            target_confirmation,
            confirmation,
            review_digest,
            binding,
            ..
        } => (
            Action::Confirm(signer::Reason {
                code,
                text: reason,
                ticket_ref: nonempty(ticket_ref),
            }),
            Review {
                binding,
                target: target_confirmation.or(confirmation),
                digest: review_digest,
            },
        ),
        Advance::Approve {
            review_digest,
            binding,
            approve_binding,
            ..
        } => (
            Action::Approve,
            Review {
                binding: binding.or(approve_binding),
                target: None,
                digest: review_digest,
            },
        ),
        Advance::Execute {
            review_digest,
            binding,
            ..
        } => (
            Action::Execute,
            Review {
                binding,
                target: None,
                digest: review_digest,
            },
        ),
        Advance::Cancel { .. } => (Action::Cancel, Review::default()),
        Advance::Reject {
            review_digest,
            binding,
            reject_binding,
            ..
        } => (
            Action::Reject,
            Review {
                binding: binding.or(reject_binding),
                target: None,
                digest: review_digest,
            },
        ),
    };
    match state.advance(context, id, action, review).await {
        Ok(receipt) => Ok(receipt_redirect(receipt, lang)),
        Err(error) => render_detail(state, context, session, id, lang, Some(error)).await,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sudo {
    _csrf: String,
    password: String,
    totp: Option<String>,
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
    state.command(op.name).map_err(|e| status(&e.into()))?;
    if schedule
        .as_ref()
        .is_some_and(|s| !s.cancellable() || s.state != "pending")
        || intent.dispatched.is_some()
        || intent.rejected_by.is_some()
        || intent.cancelled
        || (intent.requester == context.account
            && intent.reason.is_some()
            && !intent.ready_to_execute(context.account, time::OffsetDateTime::now_utc()))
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
    let password = oteryn_identity::credentials::prove_password(
        &state.pool,
        &proof.session_hash,
        form.password,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    rbac::mutation_budget(&mut tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let authority = state.authorizer();
    let scopes = control::commands::required_permissions(op).map_err(|e| status(&e.into()))?;
    rbac::authorize_mutation(&mut tx, &[], &authority, context, &scopes)
        .await
        .map_err(|e| status(&e.into()))?;
    let lang = query.language(&headers);
    let (account, hash) = oteryn_identity::credentials::authenticated(&mut tx, &proof.session_hash)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::FORBIDDEN)?;
    if account != context.account {
        return Err(StatusCode::FORBIDDEN);
    }
    let code = form
        .totp
        .as_deref()
        .filter(|value| value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_digit()));
    let requires_totp = control::commands::requires_preview(op);
    let Some(sudo_proof) = oteryn_identity::credentials::verify_sudo(
        &state.pool,
        &mut tx,
        account,
        &password,
        &hash,
        code,
        requires_totp,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    else {
        tx.rollback()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        return render_detail(state, context, session, id, lang, Some(CommandError::Sudo)).await;
    };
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
            after: serde_json::json!({"totp_verified": sudo_proof == oteryn_identity::credentials::SudoProof::PasswordAndTotp}),
        },
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if requires_totp {
        crate::audit::append(
            &mut tx,
            crate::audit::Entry {
                context: crate::audit::AuditContext {
                    actor: Some(account),
                    request_id: id,
                },
                action: "console.command.totp_verified",
                target: &control::commands::session_ref(&rotation.identity_hash()),
                before: serde_json::Value::Null,
                after: serde_json::Value::Null,
            },
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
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
        CommandError::Store(C::Conflict)
        | CommandError::Expired
        | CommandError::Superseded
        | CommandError::StaleRevision
        | CommandError::CorrectionOpen
        | CommandError::Unpublished
        | CommandError::Announcement => StatusCode::CONFLICT,
        CommandError::RateLimited => StatusCode::TOO_MANY_REQUESTS,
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
        CommandError::Superseded => "commands-staff-superseded",
        CommandError::StaleRevision => "commands-correction-stale",
        CommandError::CorrectionOpen => "commands-correction-open",
        CommandError::Unpublished => "commands-correction-unpublished",
        CommandError::RateLimited => "commands-staff-rate-limited",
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
    fn adm2_drain_typed_schedule_separates_metadata() -> Result<(), StatusCode> {
        let op = control::commands::definitions()
            .find(|op| op.name == "node.drain")
            .ok_or(StatusCode::NOT_FOUND)?;
        for value in ["", "2030-12-06T12:00:00Z"] {
            let (params, due) = typed_preview_params(op, [("due_at".into(), value.into())].into())?;
            assert_eq!(params, "{}");
            assert_eq!(due.is_some(), !value.is_empty());
        }
        assert!(typed_preview_params(op, [("due_at".into(), "invalid".into())].into()).is_err());
        assert!(typed_preview_params(op, [("unexpected".into(), "value".into())].into()).is_err());
        Ok(())
    }

    #[test]
    fn adm2_drain_preview_acknowledgment_and_terminal_failure() {
        let id = Uuid::now_v7();
        let preview = Uuid::now_v7();
        assert!(reviewed_drain_preview(
            id,
            Some(preview),
            Some(id),
            Some(preview)
        ));
        assert!(!reviewed_drain_preview(
            id,
            Some(preview),
            Some(Uuid::now_v7()),
            Some(preview)
        ));
        assert!(!reviewed_drain_preview(
            id,
            Some(preview),
            Some(id),
            Some(Uuid::now_v7())
        ));
        assert!(!reviewed_drain_preview(id, Some(preview), Some(id), None));
        for status in [
            control::Status::Failed,
            control::Status::Rejected,
            control::Status::Cancelled,
        ] {
            assert!(initial_preview_unavailable(status, false, false));
        }
        assert!(initial_preview_unavailable(
            control::Status::Accepted,
            true,
            false
        ));
        assert!(initial_preview_unavailable(
            control::Status::Succeeded,
            false,
            false
        ));
        assert!(!initial_preview_unavailable(
            control::Status::Accepted,
            false,
            false
        ));
    }

    #[test]
    fn adm2_integrity_typed_motd_preserves_empty_text() -> Result<(), StatusCode> {
        let op = control::commands::definitions()
            .find(|op| op.name == "world.motd.set")
            .ok_or(StatusCode::NOT_FOUND)?;
        let (params, _) = typed_preview_params(op, [("param.text".into(), "".into())].into())?;
        assert_eq!(params, r#"{"text":""}"#);
        assert_eq!(typed_preview_params(op, Default::default())?.0, "{}");
        Ok(())
    }

    fn restart_receipt() -> Detail {
        Detail {
            confirm_target: None,
            requires_step_up: true,
            has_fresh_totp: false,
            lang: "en",
            id: Uuid::now_v7(),
            op: "world.restart",
            effect: String::new(),
            risk: "R3".into(),
            target: "world-a".into(),
            ticket_required: false,
            placement: None,
            params: "{}".into(),
            reason: None,
            can_confirm: false,
            acknowledgement: None,
            can_approve: false,
            can_execute: false,
            needs_sudo: false,
            sudo_requires_totp: true,
            confirmation_target: None,
            decision_digest: None,
            confirm_token: String::new(),
            approve_token: String::new(),
            reject_token: String::new(),
            execute_token: String::new(),
            single_operator: false,
            status: text("en", &receipt_status(control::Status::Expired, false)),
            result: None,
            csrf: String::new(),
            message: None,
            due_at: None,
            reconfirm: String::new(),
            schedule_issue: None,
            scheduled_preview: None,
            drain_preview_id: None,
            can_cancel: false,
            is_scheduled: false,
            timed_out: false,
            related: None,
            announcement: None,
        }
    }

    #[test]
    fn adm2_receipt_approves_after_fresh_step_up() -> Result<(), askama::Error> {
        let mut receipt = restart_receipt();
        receipt.can_approve = true;
        receipt.has_fresh_totp = true;
        let html = receipt.render()?;
        assert!(html.contains("name=\"action\" value=\"approve\""));
        assert!(html.contains("name=\"action\" value=\"reject\""));
        assert!(!html.contains(crate::controls::http::CONSOLE_STEP_UP));
        Ok(())
    }

    #[test]
    fn waiting_corrections_have_texts_of_their_own() {
        let errors = [
            CommandError::StaleRevision,
            CommandError::CorrectionOpen,
            CommandError::Unpublished,
            CommandError::Store(control::Error::Conflict),
        ];
        for error in &errors {
            assert_eq!(status(error), StatusCode::CONFLICT);
        }
        for lang in ["en", "pl"] {
            let texts = errors.each_ref().map(|error| {
                let key = error_key(error);
                assert!(!text(lang, key).is_empty(), "{lang}: {key}");
                text(lang, key)
            });
            for (index, one) in texts.iter().enumerate() {
                assert!(!texts[index + 1..].contains(one), "{lang}: {one}");
            }
        }
    }

    #[test]
    fn placement_receipt_says_what_became_of_the_move() -> Result<(), askama::Error> {
        let keys = [
            "character-placement-queued",
            "character-placement-held",
            "character-placement-unsent",
        ];
        for lang in ["en", "pl"] {
            for key in keys {
                let mut receipt = restart_receipt();
                receipt.lang = lang;
                receipt.placement = Some(key);
                let html = receipt.render()?;
                for other in keys {
                    assert_eq!(html.contains(&text(lang, other)), other == key, "{lang}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn rename_receipt_asks_only_its_requester() -> Result<(), askama::Error> {
        for lang in ["en", "pl"] {
            let mut receipt = restart_receipt();
            receipt.lang = lang;
            receipt.single_operator = true;
            receipt.can_execute = true;
            receipt.can_cancel = true;
            // The step-up comes first, exactly as for an approval.
            let html = receipt.render()?;
            assert!(html.contains(crate::controls::http::CONSOLE_STEP_UP));
            assert!(!html.contains("value=\"execute\""));
            receipt.has_fresh_totp = true;
            receipt.needs_sudo = true;
            assert!(!receipt.render()?.contains("value=\"execute\""));
            receipt.needs_sudo = false;
            receipt.confirm_target = Some("character-1".into());
            receipt.acknowledgement = Some("ack".into());
            receipt.decision_digest = Some("reviewed".into());
            receipt.execute_token = "bound".into();
            receipt.schedule_issue = Some("issue".into());
            receipt.status = text(lang, "commands-execute-ready");
            let html = receipt.render()?;
            for part in [
                "name=\"action\" value=\"execute\"",
                "name=\"binding\" value=\"bound\"",
                "name=\"review_digest\" value=\"reviewed\"",
                "name=\"acknowledge\" value=\"ack\" required",
                "name=\"confirmation\" maxlength=\"256\" required",
                "value=\"cancel\"",
            ] {
                assert!(html.contains(part), "{lang} {part}");
            }
            for key in ["commands-execute", "commands-withdraw"] {
                assert!(html.contains(&format!(">{}</button>", text(lang, key))));
            }
            assert!(html.contains(&text(lang, "commands-execute-reconfirm")));
            for key in [
                "commands-pending",
                "commands-self-approval",
                "commands-approve",
                "commands-schedule-reconfirm",
                "commands-schedule-cancel",
            ] {
                assert!(!html.contains(&text(lang, key)), "{lang} {key}");
            }
            assert!(!html.contains("value=\"approve\""));
        }
        Ok(())
    }

    #[test]
    fn execute_form_is_bound_to_target_and_receipt() -> Result<(), serde_urlencoded::de::Error> {
        let id = Uuid::now_v7();
        let form: Advance = serde_urlencoded::from_str(&format!(
            "action=execute&_csrf=t&confirmation=alpha&receipt={id}&binding=b&review_digest=d&acknowledge=a"
        ))?;
        assert!(form.confirms(id, Some("alpha")));
        assert!(!form.confirms(id, Some("beta")));
        assert!(!form.confirms(Uuid::now_v7(), Some("alpha")));
        assert!(
            serde_urlencoded::from_str::<Advance>("action=execute&_csrf=t&approve_binding=b")
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn adm2_receipt_confirms_after_fresh_step_up() -> Result<(), askama::Error> {
        let mut receipt = restart_receipt();
        receipt.can_confirm = true;
        receipt.has_fresh_totp = true;
        let html = receipt.render()?;
        assert!(html.contains("name=\"action\" value=\"confirm\""));
        assert!(!html.contains(crate::controls::http::CONSOLE_STEP_UP));
        Ok(())
    }

    #[test]
    fn adm2_receipt_prompts_when_step_up_is_missing() -> Result<(), askama::Error> {
        let mut receipt = restart_receipt();
        receipt.can_approve = true;
        receipt.needs_sudo = true;
        let html = receipt.render()?;
        assert!(html.contains(&format!(
            "href=\"{}?request_id={}&amp;lang={}\"",
            crate::controls::http::CONSOLE_STEP_UP,
            receipt.id,
            receipt.lang
        )));
        assert!(!html.contains("name=\"action\" value=\"approve\""));
        Ok(())
    }

    #[test]
    fn adm2_receipt_sudo_includes_totp_after_step_up() -> Result<(), askama::Error> {
        let mut receipt = restart_receipt();
        receipt.can_approve = true;
        receipt.has_fresh_totp = true;
        receipt.needs_sudo = true;
        let html = receipt.render()?;
        assert!(html.contains("name=\"password\""));
        assert!(html.contains("name=\"totp\""));
        assert!(!html.contains(crate::controls::http::CONSOLE_STEP_UP));
        assert!(!html.contains("name=\"action\" value=\"approve\""));
        Ok(())
    }

    #[test]
    fn receipt_sudo_requests_the_enrolled_factor_without_command_step_up()
    -> Result<(), askama::Error> {
        let mut receipt = restart_receipt();
        receipt.requires_step_up = false;
        receipt.can_confirm = true;
        receipt.needs_sudo = true;
        let html = receipt.render()?;
        assert!(html.contains("name=\"password\""));
        assert!(html.contains("name=\"totp\""));
        assert!(!html.contains(crate::controls::http::CONSOLE_STEP_UP));
        Ok(())
    }

    #[test]
    fn adm2_ops_receipt_without_game_result_renders_unavailable() -> Result<(), askama::Error> {
        let receipt = restart_receipt();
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
    fn adm2_player_integrity_typed_form_decodes_schedule_metadata() -> Result<(), StatusCode> {
        let op = control::commands::definitions()
            .find(|op| op.name == "player.message")
            .ok_or(StatusCode::NOT_FOUND)?;
        for (form, scheduled) in [
            ("param.text=Please+contact+staff&due_at=", false),
            (
                "param.text=Please+contact+staff&due_at=2026-12-06T22%3A00%3A00Z",
                true,
            ),
        ] {
            let fields = serde_urlencoded::from_str(form).map_err(|_| StatusCode::BAD_REQUEST)?;
            let (params, due) = typed_schedule_params(op.params_schema, fields)?;
            assert_eq!(params, r#"{"text":"Please contact staff"}"#);
            assert_eq!(due.is_some(), scheduled);
        }
        Ok(())
    }

    #[test]
    fn adm2_player_message_receipt_reports_non_delivery() {
        let payload = serde_json::json!({"result":{"delivered":false}});
        assert!(player_message_not_delivered(
            "player.message",
            control::Status::Succeeded,
            &payload
        ));
        assert!(!player_message_not_delivered(
            "player.message",
            control::Status::Succeeded,
            &serde_json::json!({"result":{"delivered":true}})
        ));
    }

    #[test]
    fn adm2_player_schedule_preview_reports_terminal_refusals() {
        use control::Status::*;
        for status in [Failed, Rejected, Cancelled, Expired] {
            assert!(preview_refused(status, false));
        }
        assert!(preview_refused(Delivered, true));
        assert!(!preview_refused(Delivered, false));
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
        let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]).verifying_key();
        let binding = crate::control_http::AgentBinding {
            agent_id: agent.agent_id.clone(),
            identity: oteryn_internal_api::guard::Identity::san("urn:test:agent-a")?,
            allowed_worlds: agent.served_worlds.clone(),
            allowed_nodes: vec![],
            result_key: Some((
                key,
                signer::Validity {
                    not_before: 0,
                    not_after: 1,
                },
            )),
        };
        let unavailable = Some("commands-agent-unavailable");
        for bindings in [vec![], vec![binding.clone()]] {
            assert_eq!(
                state.clone().with_agent_bindings(bindings).disabled_reason(
                    op,
                    std::slice::from_ref(&agent),
                    None
                ),
                unavailable
            );
        }
        let mut current = binding;
        current.result_key = Some((
            key,
            signer::Validity {
                not_before: 0,
                not_after: i64::MAX,
            },
        ));
        assert_eq!(
            state
                .clone()
                .with_agent_bindings(vec![current.clone()])
                .disabled_reason(op, std::slice::from_ref(&agent), None),
            None
        );
        current.allowed_worlds.clear();
        assert_eq!(
            state
                .clone()
                .with_agent_bindings(vec![current])
                .disabled_reason(op, std::slice::from_ref(&agent), None),
            unavailable
        );
        let mut unbound = agent.clone();
        unbound.agent_id = Uuid::now_v7().to_string();
        assert_eq!(
            state.clone().with_live_agent_requirement().disabled_reason(
                op,
                &[unbound],
                Some(&control::Target {
                    world_id: Some("world-a".into()),
                    ..Default::default()
                }),
            ),
            Some("commands-agent-unavailable")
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
    fn adm2_commands_integrity_form_parses_due_time_and_blank_motd() -> Result<(), StatusCode> {
        let op = control::commands::definitions()
            .find(|op| op.name == "world.motd.set")
            .ok_or(StatusCode::NOT_FOUND)?;
        for (due_at, scheduled) in [("", false), ("2026-12-07T20:00:00Z", true)] {
            let (params, due) = typed_preview_params(
                op,
                [
                    ("due_at".into(), due_at.into()),
                    ("param.text".into(), String::new()),
                ]
                .into(),
            )?;
            assert_eq!(params, r#"{"text":""}"#);
            assert_eq!(due.is_some(), scheduled);
        }
        assert_eq!(
            typed_preview_params(op, [("due_at".into(), "invalid".into())].into()),
            Err(StatusCode::BAD_REQUEST)
        );
        Ok(())
    }

    #[test]
    fn adm2_commands_terminal_initial_preview_requires_reconfirmation() {
        use control::Status::*;
        let now = time::OffsetDateTime::UNIX_EPOCH;
        let future = now + time::Duration::seconds(60);
        // Without a stored refusal nobody knows why, and no result failed validation.
        for status in [Rejected, Cancelled, Failed] {
            assert_eq!(
                preview_problem(status, future, now),
                Some("commands-schedule-preview-unavailable")
            );
        }
        for (status, deadline) in [(Expired, future), (Delivered, now)] {
            assert_eq!(
                preview_problem(status, deadline, now),
                Some("commands-status-expired")
            );
        }
        assert_eq!(
            preview_problem(Succeeded, future, now),
            Some("commands-schedule-preview-unavailable")
        );
        assert_eq!(preview_problem(Delivered, future, now), None);
    }

    #[test]
    fn signed_refusal_of_a_check_says_why_and_that_nothing_changed() {
        use control::Status::*;
        let said = |lang, code| refused_check(lang, Rejected, Some(code)).unwrap_or_default();
        assert_eq!(
            said("en", "CHAR_CMD_NAME_UNAVAILABLE"),
            "The game refused this check. Nothing was changed. This name is not available. Code: CHAR_CMD_NAME_UNAVAILABLE"
        );
        assert_eq!(
            said("pl", "CHAR_CMD_NAME_UNAVAILABLE"),
            "Gra odrzuciła to sprawdzenie. Niczego nie zmieniono. Ta nazwa jest niedostępna. Kod: CHAR_CMD_NAME_UNAVAILABLE"
        );
        assert_eq!(
            said("en", "OUTFIT_UNKNOWN"),
            "The game refused this check. Nothing was changed. Code: OUTFIT_UNKNOWN"
        );
        for lang in ["en", "pl"] {
            let unexplained = said(lang, "X");
            for code in [
                "ADM_FORBIDDEN",
                "ADM_TARGET_NOT_FOUND",
                "ADM_BUSY",
                "ADM_TARGET_UNAVAILABLE",
                "ADM_PREVIEW_STALE",
                "CHAR_CMD_STALE_PRECONDITION",
                "CHAR_CMD_CHARACTER_IN_SESSION",
                "CHAR_CMD_NAME_INVALID",
                "CHAR_CMD_OWNER_MISMATCH",
            ] {
                assert!(control::result_schema::known_error(code), "{code}");
                assert_ne!(said(lang, code).replace(code, "X"), unexplained, "{code}");
            }
        }
        // An unknown outcome is never presented as a refusal.
        for status in [
            Queued, Delivered, Accepted, InProgress, Succeeded, Expired, Cancelled,
        ] {
            assert_eq!(refused_check("en", status, Some("ADM_EXPIRED")), None);
        }
        assert_eq!(refused_check("en", Rejected, None), None);
    }

    #[test]
    fn signed_refusal_of_a_command_is_not_a_schema_failure() {
        use control::Status::*;
        for (status, key) in [
            (Rejected, "commands-status-rejected"),
            (Failed, "commands-status-failed"),
        ] {
            assert_eq!(receipt_status_key(status, true, false, true), key);
            assert_eq!(receipt_key(status.as_str(), true, true, false), key);
        }
        for status in [Delivered, Expired] {
            assert_eq!(
                receipt_status_key(status, true, false, false),
                "commands-outcome-unknown"
            );
        }
        assert_eq!(
            receipt_status_key(Delivered, false, true, false),
            "commands-result-refused"
        );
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
    #[test]
    fn adm2_commands_schedule_form_metadata_accepts_blank_or_utc() -> Result<(), StatusCode> {
        assert_eq!(schedule_time(Some(String::new()))?, None);
        assert_eq!(
            schedule_time(Some("2026-12-07T21:00:00Z".into()))?.map(|due| due.offset()),
            Some(time::UtcOffset::UTC)
        );
        assert_eq!(
            schedule_time(Some("2026-12-07T21:00:00+01:00".into())),
            Err(StatusCode::BAD_REQUEST)
        );
        Ok(())
    }

    #[test]
    fn adm2_commands_terminal_schedule_preview_is_unavailable() {
        let now = time::OffsetDateTime::UNIX_EPOCH;
        let expiry = now + time::Duration::seconds(60);
        assert!(!preview_failed(control::Status::Queued, expiry, now));
        assert!(preview_failed(control::Status::Failed, expiry, now));
        assert!(preview_failed(control::Status::Rejected, expiry, now));
        assert!(preview_failed(control::Status::Accepted, expiry, expiry));
    }
}
