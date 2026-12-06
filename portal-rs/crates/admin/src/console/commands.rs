//! Guarded, CSRF-protected staff pages for phase-2 command intents.
use super::*;
use crate::control::{
    self,
    commands::{Action, CommandError, Commands, Intent},
    signer,
};
use axum::extract::{DefaultBodyLimit, Path};
use oteryn_web::ratelimit::{ClientSource, Keys, NamedPolicy, RateLimiter};

mod typed;

type CommandResponse = Result<Response, StatusCode>;
const ROOT: &str = "/console/commands";

pub(super) fn routes(enabled: bool, pool: PgPool, channel: &StoredChannel) -> Router {
    Router::new()
        .merge(typed::routes())
        .route(ROOT, get(index).post(preview))
        .route("/console/commands/{id}", get(detail).post(advance))
        .route("/console/commands/{id}/sudo", axum::routing::post(sudo))
        .layer(DefaultBodyLimit::max(256 * 1024))
        .with_state(
            Commands::new(pool, channel.store.clone(), channel.signer.clone(), enabled)
                .with_live_agent_requirement(),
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

async fn can_access(
    auth: &rbac::Authorizer<web::PortalIdentity>,
    context: CheckContext,
    op: &control::catalog::GameOperation,
) -> bool {
    let Ok([access, command]) = control::commands::permissions(op) else {
        return false;
    };
    auth.check(context, access).await.is_ok() && auth.check(context, command).await.is_ok()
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
    status: String,
    result: Option<String>,
    csrf: String,
    message: Option<String>,
}

impl Index {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}
impl Detail {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

async fn csrf(session: &BrowserSession) -> Result<String, StatusCode> {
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
    Ok(oteryn_web::render(&Index {
        lang: language,
        choices,
        operation,
        schema,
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
    submit_preview(
        state,
        context,
        form.operation,
        target,
        form.params,
        query.language(&headers),
    )
    .await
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
        Err(error) => Ok(locale::error_page(
            lang,
            status(&error),
            text(lang, error_key(&error)),
        )),
    }
}

async fn view_audit(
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
    super::integrity::audit(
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
) -> Result<(Intent, &'static control::catalog::GameOperation), StatusCode> {
    let intent = state.intent(id).await.map_err(|e| status(&e.into()))?;
    let op = state
        .operation(&intent.operation)
        .map_err(|e| status(&e.into()))?;
    let related =
        intent.requester == context.account || intent.approved_by == Some(context.account);
    let awaiting_approval = op.minimum == signer::RiskClass::R3
        && intent.reason.is_some()
        && intent.dispatched.is_none();
    if !(related || awaiting_approval) || !can_access(&state.authorizer(), context, op).await {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok((intent, op))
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
    let (intent, op) = access(&state, context, id).await?;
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
    let can_confirm = disabled.is_none() && fresh && requester && intent.reason.is_none();
    let can_approve = disabled.is_none()
        && fresh
        && !requester
        && intent.dispatched.is_none()
        && intent.reason.is_some();
    let mut result = None;
    let status_label = if let Some(request_id) = intent.dispatched {
        let request = state
            .store
            .get(request_id)
            .await
            .map_err(|e| status(&e.into()))?
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let refused: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1
            AND action='console.command.result_refused')",
        )
        .bind(request_id)
        .fetch_one(&state.pool)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if !refused {
            result = state
                .store
                .results(request_id, 1)
                .await
                .map_err(|e| status(&e.into()))?
                .into_iter()
                .next()
                .map(|row| {
                    pretty(&serde_json::json!({
                        "result": row.payload.get("result"),
                        "progress": row.payload.get("progress"),
                        "game_ledger_id": row.game_ledger_id,
                        "error_code": row.error_code,
                    }))
                })
                .transpose()?;
        }
        let key = receipt_status_key(
            request.status,
            request.expires_at <= time::OffsetDateTime::now_utc(),
            refused,
            result.is_some(),
        );
        text(lang, &key)
    } else if !fresh {
        text(lang, "commands-status-expired")
    } else if intent.reason.is_some() {
        text(lang, "commands-pending")
    } else {
        text(lang, "commands-preview")
    };
    let needs_sudo = if can_confirm || can_approve {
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
        reason: intent.reason.map(|reason| reason.0),
        can_confirm,
        can_approve,
        needs_sudo,
        status: status_label,
        result,
        csrf: csrf(&session).await?,
        message: error
            .as_ref()
            .map(error_key)
            .or(disabled)
            .map(|key| text(lang, key)),
    });
    if let Some(error) = error {
        *response.status_mut() = status(&error);
    }
    Ok(response)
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
        code: String,
        reason: String,
        ticket_ref: Option<String>,
    },
    Approve {
        _csrf: String,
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
    let action = match form {
        Advance::Confirm {
            code,
            reason,
            ticket_ref,
            ..
        } => Action::Confirm(signer::Reason {
            code,
            text: reason,
            ticket_ref: nonempty(ticket_ref),
        }),
        Advance::Approve { .. } => Action::Approve,
    };
    access(&state, context, id).await?;
    match state.advance(context, id, action).await {
        Ok(receipt) => Ok(receipt_redirect(receipt, lang)),
        Err(error) => render_detail(state, context, session, id, lang, Some(error)).await,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sudo {
    _csrf: String,
    password: String,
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
    let (intent, op) = access(&state, context, id).await?;
    if intent.dispatched.is_some()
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
    let authority = state.authorizer();
    let scopes = control::commands::permissions(op).map_err(|e| status(&e.into()))?;
    rbac::mutation_budget(&mut tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    rbac::authorize_mutation(&mut tx, &[], &authority, context, &scopes)
        .await
        .map_err(|e| status(&e.into()))?;
    let (account, hash) = oteryn_identity::credentials::authenticated(&mut tx, &proof.session_hash)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::FORBIDDEN)?;
    let lang = query.language(&headers);
    if account != context.account
        || !oteryn_identity::credentials::verify(form.password, hash)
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

fn receipt_redirect(id: Uuid, lang: &str) -> Response {
    Redirect::to(&format!("{ROOT}/{id}?lang={lang}")).into_response()
}

fn status(error: &CommandError) -> StatusCode {
    use control::Error as C;
    match error {
        CommandError::Store(C::Disabled | C::NotFound) => StatusCode::NOT_FOUND,
        CommandError::Store(C::InvalidInput) => StatusCode::BAD_REQUEST,
        CommandError::Store(C::Conflict) | CommandError::Expired => StatusCode::CONFLICT,
        CommandError::Store(C::SelfApproval)
        | CommandError::Sudo
        | CommandError::Denied
        | CommandError::Authorization(rbac::Error::Denied) => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn error_key(error: &CommandError) -> &'static str {
    match error {
        CommandError::Sudo => "commands-sudo-required",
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
