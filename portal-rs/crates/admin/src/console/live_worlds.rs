//! Staff views over signed world and node reads, with a typed node-drain preview.
use super::*;
use crate::control::commands::{self as intents, Commands};
use axum::extract::{DefaultBodyLimit, Path, RawForm};

const ROOT: &str = "/{lang}/admin/console/worlds";
const DRAIN: &str = "node.drain";

type WebResult = Result<Response, Response>;

pub(in crate::console) fn routes(enabled: bool, pool: PgPool, channel: StoredChannel) -> Router {
    let permissions = PgPermissions {
        pool: pool.clone(),
        accounts: web::PortalIdentity::configured(pool.clone()),
    };
    router(enabled, channel, permissions)
}

struct LiveWorlds<P> {
    channel: StoredChannel,
    commands: Commands,
    permissions: P,
}

fn router<P: Permissions>(enabled: bool, channel: StoredChannel, permissions: P) -> Router {
    if !enabled || channel.store.enabled().is_err() {
        return Router::new();
    }
    Router::new()
        .route(ROOT, get(page::<P>).post(read::<P>))
        .route(
            "/{lang}/admin/console/worlds/drain",
            axum::routing::post(drain::<P>),
        )
        .layer(DefaultBodyLimit::max(4096))
        .with_state(Arc::new(LiveWorlds {
            commands: channel.commands(enabled),
            channel,
            permissions,
        }))
}

#[derive(Clone, Default, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    world: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worlds_request: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nodes_request: Option<Uuid>,
}

impl Selection {
    fn node_target(&self) -> control::Target {
        control::Target {
            world_id: self.world.clone(),
            node_id: self.node.clone(),
            ..Default::default()
        }
    }

    fn normalize(&mut self) -> Result<(), StatusCode> {
        for value in [&mut self.agent, &mut self.world, &mut self.node] {
            if value.as_deref() == Some("") {
                *value = None;
            }
            if value.as_ref().is_some_and(|value| {
                value.len() > 256 || value.trim().is_empty() || value.chars().any(char::is_control)
            }) {
                return Err(StatusCode::BAD_REQUEST);
            }
        }
        Ok(())
    }

    fn url(&self, lang: &str, suffix: &str) -> Result<String, StatusCode> {
        let query =
            serde_urlencoded::to_string(self).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(format!("/{lang}/admin/console/worlds{suffix}?{query}"))
    }

    fn request(&self, op: Operation) -> Option<Uuid> {
        if op == Operation::Worlds {
            self.worlds_request
        } else {
            self.nodes_request
        }
    }
}

#[derive(Template)]
#[template(
    path = "admin/live_worlds.html",
    config = "src/console/templates/askama.toml"
)]
struct Page {
    lang: &'static str,
    selection: Selection,
    action: String,
    drain_action: String,
    csrf: String,
    sections: Vec<ReadSection>,
    drain: Option<Drain>,
    telemetry: Option<String>,
}

impl Page {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

struct ReadSection {
    op: Operation,
    disabled: Option<&'static str>,
    state: &'static str,
    observed_at: Option<String>,
    rows: Vec<Row>,
    next: Option<Uuid>,
}

struct Row {
    title: String,
    href: Option<String>,
    fields: Vec<(String, String)>,
}

struct Drain {
    disabled: Option<&'static str>,
    fields: Vec<ParamField>,
}

#[derive(Deserialize)]
struct ParamSchema {
    properties: std::collections::BTreeMap<String, ParamSpec>,
}

#[derive(Deserialize)]
struct ParamSpec {
    #[serde(rename = "type")]
    types: Value,
}

struct ParamField {
    name: String,
}

fn drain_operation() -> Result<&'static control::catalog::GameOperation, StatusCode> {
    intents::definitions()
        .find(|op| op.name == DRAIN)
        .ok_or(StatusCode::NOT_FOUND)
}

fn drain_fields(op: &control::catalog::GameOperation) -> Result<Vec<ParamField>, StatusCode> {
    let schema: ParamSchema =
        serde_json::from_str(op.params_schema).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // The pinned schema exposes only an optional signed preview digest.
    // The existing intent flow reserves non-null digests for trusted evidence.
    schema
        .properties
        .into_iter()
        .map(|(name, spec)| {
            if name != "preview_digest" || spec.types != json!(["string", "null"]) {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            Ok(ParamField { name })
        })
        .collect()
}

fn drain_params(op: &control::catalog::GameOperation, body: &[u8]) -> Result<String, StatusCode> {
    let fields = drain_fields(op)?;
    let mut params = serde_json::Map::new();
    let mut csrf_seen = false;
    let pairs: Vec<(String, String)> =
        serde_urlencoded::from_bytes(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    for (name, value) in pairs {
        if name == "_csrf" && !csrf_seen {
            csrf_seen = true;
            continue;
        }
        if value != "null"
            || !fields.iter().any(|field| field.name == name)
            || params.insert(name, Value::Null).is_some()
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    if !csrf_seen {
        return Err(StatusCode::BAD_REQUEST);
    }
    let raw = Value::Object(params).to_string();
    intents::parse_params(op, &raw).map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(raw)
}

async fn scope(
    channel: &StoredChannel,
    selection: &Selection,
    op: Operation,
) -> Result<(control::Agent, control::Target), Error> {
    if op == Operation::Node {
        let target = selection.node_target();
        let owner = channel
            .node_owner(selection.agent.as_deref(), &target)
            .await?;
        return Ok((owner, target));
    }
    let selected = selection.world.as_deref();
    let owner = channel
        .owner(selection.agent.as_deref(), op.name(), selected)
        .await?;
    let target = match (op, selected) {
        (Operation::Worlds | Operation::Nodes, Some(world))
            if owner.served_worlds.iter().any(|id| id == world) =>
        {
            control::Target {
                world_id: Some(world.to_owned()),
                ..Default::default()
            }
        }
        (Operation::Worlds | Operation::Nodes, Some(_)) => return Err(Error::Invalid),
        _ => StoredChannel::ops_target(&owner, op, selected)?,
    };
    Ok((owner, target))
}

async fn authorize_read<P: Permissions>(
    state: &LiveWorlds<P>,
    context: CheckContext,
    op: Operation,
) -> Result<(), Response> {
    state
        .permissions
        .check(context, op)
        .await
        .map_err(IntoResponse::into_response)
}

async fn authorize_drain<P: Permissions>(
    state: &LiveWorlds<P>,
    context: CheckContext,
    op: &control::catalog::GameOperation,
) -> Result<(), Response> {
    for permission in intents::permissions(op).map_err(|_| StatusCode::NOT_FOUND.into_response())? {
        state
            .permissions
            .check_report(context, permission)
            .await
            .map_err(IntoResponse::into_response)?;
    }
    Ok(())
}

async fn drain_disabled(
    state: &Commands,
    channel: &StoredChannel,
    selection: &Selection,
) -> Option<&'static str> {
    if state.operation(DRAIN).is_err() {
        return Some("live-worlds-not-allowlisted");
    }
    if state.signer.is_none() {
        return Some("live-worlds-no-signer");
    }
    if selection.world.is_none() {
        return Some("live-worlds-drain-needs-world");
    }
    let Ok(agents) = channel.store.agents().await else {
        return Some("live-worlds-no-drain-agent");
    };
    let eligible = intents::drain_owner(&agents, &selection.node_target()).is_some_and(|agent| {
        selection
            .agent
            .as_deref()
            .is_none_or(|id| id == agent.agent_id)
            && channel.has_result_authority(agent)
    });
    (!eligible).then_some("live-worlds-no-drain-agent")
}

async fn page<P: Permissions>(
    State(state): State<Arc<LiveWorlds<P>>>,
    Extension(context): Extension<CheckContext>,
    session: Option<Extension<BrowserSession>>,
    Path(lang): Path<String>,
    Query(mut selection): Query<Selection>,
) -> WebResult {
    let lang = locale::select(Some(&lang), &HeaderMap::new())
        .ok_or(StatusCode::NOT_FOUND)
        .map_err(IntoResponse::into_response)?;
    selection.normalize().map_err(IntoResponse::into_response)?;
    let mut sections = Vec::new();
    if selection.node.is_some() {
        authorize_read(&state, context, Operation::Node).await?;
        sections.push(section(&state.channel, context, lang, &selection, Operation::Node).await?);
    } else {
        for op in [Operation::Worlds, Operation::Nodes] {
            match state.permissions.check(context, op).await {
                Ok(()) => {
                    sections.push(section(&state.channel, context, lang, &selection, op).await?)
                }
                Err(Error::Denied) => {}
                Err(error) => return Err(error.into_response()),
            }
        }
    }
    if sections.is_empty() {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    let drain = if selection.node.is_some() {
        let op = drain_operation().map_err(IntoResponse::into_response)?;
        let disabled = match authorize_drain(&state, context, op).await {
            Ok(()) => drain_disabled(&state.commands, &state.channel, &selection).await,
            Err(_) => Some("live-worlds-no-drain-permission"),
        };
        Some(Drain {
            disabled,
            fields: drain_fields(op).map_err(IntoResponse::into_response)?,
        })
    } else {
        None
    };
    let telemetry = match selection.node.as_deref() {
        Some(node) => {
            let world = selection.world.as_deref();
            super::super::node_telemetry::node_link(&state.permissions, context, lang, world, node)
                .await
        }
        None => None,
    };
    let Extension(session) = session
        .ok_or(StatusCode::FORBIDDEN)
        .map_err(IntoResponse::into_response)?;
    for section in &sections {
        if section.state == "live-worlds-observed"
            && let Some(id) = selection.request(section.op)
        {
            super::commands::view_audit(
                &state.commands.pool,
                context,
                "console.live_worlds.viewed",
                &format!("{}:{id}", section.op.name()),
            )
            .await
            .map_err(IntoResponse::into_response)?;
        }
    }
    let mut response = oteryn_web::render(&Page {
        lang,
        action: selection
            .url(lang, "")
            .map_err(IntoResponse::into_response)?,
        drain_action: selection
            .url(lang, "/drain")
            .map_err(IntoResponse::into_response)?,
        selection,
        sections,
        drain,
        telemetry,
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?,
    });
    response.headers_mut().insert(
        axum::http::header::CONTENT_LANGUAGE,
        axum::http::HeaderValue::from_static(lang),
    );
    Ok(response)
}

async fn section(
    channel: &StoredChannel,
    context: CheckContext,
    lang: &str,
    selection: &Selection,
    op: Operation,
) -> Result<ReadSection, Response> {
    let mut section = ReadSection {
        op,
        disabled: Some("live-worlds-no-read-agent"),
        state: "unavailable",
        observed_at: None,
        rows: vec![],
        next: None,
    };
    let Ok((agent, target)) = scope(channel, selection, op).await else {
        return Ok(section);
    };
    if channel.signer.is_some() {
        section.disabled = None;
    } else {
        section.disabled = Some("live-worlds-no-signer");
    }
    let Some(id) = selection.request(op) else {
        return Ok(section);
    };
    let Ok(Some(request)) = channel
        .authorized_request(context.account, &agent, op.name(), &target, None, Some(id))
        .await
    else {
        return Ok(section);
    };
    let verified = channel.verified_result(&agent, Some(&request)).await;
    if let Ok(Some(receipt)) = &verified
        && receipt.status == signer::Status::Succeeded
        && let Ok(rows) = rows(lang, selection, &agent.agent_id, op, &receipt.result.0)
    {
        super::super::commands::view_audit(
            &channel.pool,
            context,
            "console.topology.viewed",
            &format!("{}:{}:{}", op.name(), agent.agent_id, id),
        )
        .await
        .map_err(IntoResponse::into_response)?;
        section.state = topology_status(op, &receipt.result.0);
        section.rows = rows;
        section.observed_at.clone_from(&receipt.completed_at);
        section.next = receipt.result.0["next_cursor"].as_str().map(|_| id);
    } else {
        section.state = match request.status {
            control::Status::Expired => "commands-outcome-unknown",
            control::Status::Queued
            | control::Status::Delivered
            | control::Status::Accepted
            | control::Status::InProgress
                if request.expires_at <= OffsetDateTime::now_utc() =>
            {
                "commands-outcome-unknown"
            }
            control::Status::Queued | control::Status::Delivered | control::Status::Accepted => {
                "pending"
            }
            control::Status::InProgress => "in-progress",
            control::Status::Failed if matches!(verified, Ok(Some(_))) => "failed",
            control::Status::Rejected if matches!(verified, Ok(Some(_))) => "rejected",
            _ => "unavailable",
        };
    }
    Ok(section)
}

fn topology_status(op: Operation, value: &Value) -> &'static str {
    let incomplete = match op {
        Operation::Worlds => value["worlds"].as_array().is_none_or(|worlds| {
            worlds.is_empty()
                || worlds
                    .iter()
                    .any(|world| world["channels"].as_array().is_none_or(Vec::is_empty))
        }),
        Operation::Nodes => value["nodes"]
            .as_array()
            .is_none_or(|nodes| nodes.is_empty() || nodes.iter().any(node_metrics_missing)),
        Operation::Node => node_metrics_missing(value),
        _ => false,
    };
    if incomplete {
        "game-result-partial"
    } else {
        "live-worlds-observed"
    }
}

fn node_metrics_missing(node: &Value) -> bool {
    ["build", "memory_bytes"]
        .iter()
        .any(|key| node[key].as_str().is_none_or(str::is_empty))
}

fn rows(
    lang: &str,
    selection: &Selection,
    agent: &str,
    op: Operation,
    value: &Value,
) -> Result<Vec<Row>, StatusCode> {
    let records =
        super::super::projection::records(op, value).map_err(|_| StatusCode::BAD_GATEWAY)?;
    records
        .into_iter()
        .take(100)
        .enumerate()
        .map(|(index, record)| {
            let entry = match op {
                Operation::Nodes => &value["nodes"][index],
                Operation::Worlds => &value["worlds"][index],
                _ => value,
            };
            let RecordName::Text(title) = record.name else {
                return Err(StatusCode::BAD_GATEWAY);
            };
            if op == Operation::Node && selection.node.as_deref() != Some(&title) {
                return Err(StatusCode::BAD_GATEWAY);
            }
            let href = if op == Operation::Nodes {
                // A node of several Worlds keeps the World the list was read for.
                let world = selection.world.clone().or_else(|| {
                    match entry["worlds"].as_array().map(Vec::as_slice) {
                        Some([world]) => world.as_str().map(str::to_owned),
                        _ => None,
                    }
                });
                Some(
                    Selection {
                        agent: Some(agent.to_owned()),
                        world,
                        node: Some(title.clone()),
                        ..Default::default()
                    }
                    .url(lang, "")?,
                )
            } else if op == Operation::Worlds {
                entry["world_id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && !matches!(*id, "." | ".."))
                    .map(|id| {
                        let encoded = serde_urlencoded::to_string([("", id)])
                            .map_err(|_| StatusCode::BAD_GATEWAY)?;
                        Ok::<_, StatusCode>(format!(
                            "/{lang}/admin/console/worlds/{}/ops",
                            encoded.trim_start_matches('=').replace('+', "%20")
                        ))
                    })
                    .transpose()?
            } else {
                None
            };
            let mut fields: Vec<_> = record
                .fields
                .into_iter()
                .map(|field| {
                    let value = match field.value {
                        FieldValue::Text(value)
                            if value.is_empty()
                                || (matches!(op, Operation::Node | Operation::Nodes)
                                    && field.label.key() == "cpu"
                                    && entry["cpu_percent"].as_f64() == Some(0.0)
                                    && node_metrics_missing(entry)) =>
                        {
                            text(lang, "unavailable")
                        }
                        FieldValue::Text(value) => value,
                        FieldValue::Label(key) => text(lang, key),
                    };
                    (text(lang, field.label.key()), value)
                })
                .collect();
            // The closed v1 Node result reports readiness separately from state.
            if matches!(op, Operation::Nodes | Operation::Node) {
                fields.push((text(lang, "state"), text(lang, "unavailable")));
            }
            // The closed v1 World and Node results do not carry either measure.
            for key in ["live-worlds-capacity", "live-worlds-online"] {
                fields.push((text(lang, key), text(lang, "unavailable")));
            }
            Ok(Row {
                title,
                href,
                fields,
            })
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadForm {
    _csrf: String,
    operation: Operation,
    next: Option<Uuid>,
}

async fn read<P: Permissions>(
    State(state): State<Arc<LiveWorlds<P>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    Path(lang): Path<String>,
    Query(mut selection): Query<Selection>,
    Form(form): Form<ReadForm>,
) -> WebResult {
    let lang = locale::select(Some(&lang), &HeaderMap::new())
        .ok_or(StatusCode::NOT_FOUND)
        .map_err(IntoResponse::into_response)?;
    selection.normalize().map_err(IntoResponse::into_response)?;
    let op = match (selection.node.is_some(), form.operation) {
        (true, Operation::Node) | (false, Operation::Worlds | Operation::Nodes) => form.operation,
        _ => return Err(StatusCode::BAD_REQUEST.into_response()),
    };
    authorize_read(&state, context, op).await?;
    let (agent, target) = scope(&state.channel, &selection, op)
        .await
        .map_err(IntoResponse::into_response)?;
    let mut params = StoredChannel::ops_params(op);
    if let Some(source) = form.next {
        if op == Operation::Node || selection.request(op) != Some(source) {
            return Err(StatusCode::BAD_REQUEST.into_response());
        }
        let prior = state
            .channel
            .authorized_request(
                context.account,
                &agent,
                op.name(),
                &target,
                None,
                Some(source),
            )
            .await
            .map_err(IntoResponse::into_response)?;
        let receipt = state
            .channel
            .verified_result(&agent, prior.as_ref())
            .await
            .map_err(IntoResponse::into_response)?
            .filter(|receipt| receipt.status == signer::Status::Succeeded)
            .ok_or(StatusCode::BAD_REQUEST)
            .map_err(IntoResponse::into_response)?;
        let cursor = receipt.result.0["next_cursor"]
            .as_str()
            .ok_or(StatusCode::BAD_REQUEST)
            .map_err(IntoResponse::into_response)?;
        params["cursor"] = json!(cursor);
    }
    let request = state
        .channel
        .submit_query(
            context,
            &session,
            &agent,
            QuerySpec {
                operation: op.name(),
                permission: op.permission(),
                grants: &[],
                target,
                params,
                risk: control::RiskClass::R0,
                admission: QueryAdmission::Explicit,
            },
        )
        .await
        .map_err(IntoResponse::into_response)?;
    selection.agent = Some(agent.agent_id);
    if op == Operation::Worlds {
        selection.worlds_request = Some(request);
    } else {
        selection.nodes_request = Some(request);
    }
    Ok(Redirect::to(
        &selection
            .url(lang, "")
            .map_err(IntoResponse::into_response)?,
    )
    .into_response())
}

async fn drain<P: Permissions>(
    State(state): State<Arc<LiveWorlds<P>>>,
    Extension(context): Extension<CheckContext>,
    csrf: Option<Extension<oteryn_web::csrf::Verified>>,
    Path(lang): Path<String>,
    Query(mut selection): Query<Selection>,
    RawForm(body): RawForm,
) -> WebResult {
    let lang = locale::select(Some(&lang), &HeaderMap::new())
        .ok_or(StatusCode::NOT_FOUND)
        .map_err(IntoResponse::into_response)?;
    selection.normalize().map_err(IntoResponse::into_response)?;
    authorize_read(&state, context, Operation::Node).await?;
    let op = drain_operation().map_err(IntoResponse::into_response)?;
    authorize_drain(&state, context, op).await?;
    let _csrf = csrf.ok_or(StatusCode::FORBIDDEN.into_response())?;
    if selection.node.is_none() {
        return Err(StatusCode::BAD_REQUEST.into_response());
    }
    let params = drain_params(op, &body).map_err(IntoResponse::into_response)?;
    if let Some(reason) = drain_disabled(&state.commands, &state.channel, &selection).await {
        return Err(locale::error_page(
            lang,
            StatusCode::CONFLICT,
            text(lang, reason),
        ));
    }
    state
        .commands
        .preview(context, op.name, selection.node_target(), &params)
        .await
        .map(|id| commands::receipt_redirect(id, lang))
        .map_err(|error| commands::preview_error(lang, &error))
}

#[cfg(test)]
#[path = "live_worlds_tests.rs"]
mod tests;
