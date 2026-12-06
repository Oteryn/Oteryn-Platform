//! Schema-driven world controls backed by the staff command intents and query channel.
use super::*;
use crate::control::{
    self,
    catalog::{GAME_OPERATIONS, GameOperation},
    commands::{self as service, Commands},
};
use axum::extract::{DefaultBodyLimit, Path};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const ROUTE: &str = "/{lang}/admin/console/worlds/{id}/ops";
const RESTART: &str = "world.restart";
const BROADCAST: &str = "world.broadcast";
const STATE: &str = "world.state.set";
const OPERATIONS: [&str; 5] = [
    RESTART,
    "world.save_now",
    STATE,
    BROADCAST,
    "world.motd.set",
];

#[derive(Clone)]
struct PanelState<P> {
    commands: Commands,
    channel: StoredChannel,
    permissions: P,
}

pub(super) fn routes(enabled: bool, pool: PgPool, channel: &StoredChannel) -> Router {
    let permissions = PgPermissions {
        pool: pool.clone(),
        accounts: web::PortalIdentity::configured(pool.clone()),
    };
    panel_routes(PanelState {
        commands: Commands::new(pool, channel.store.clone(), channel.signer.clone(), enabled)
            .with_console_admission()
            .with_live_agent_requirement(),
        channel: channel.clone(),
        permissions,
    })
}

fn panel_routes<P: Permissions + Clone>(state: PanelState<P>) -> Router {
    if state.commands.enabled().is_err() {
        return Router::new();
    }
    Router::new()
        .route(ROUTE, get(index::<P>).post(submit::<P>))
        .route("/admin/console/world-ops.js", get(script))
        .layer(DefaultBodyLimit::max(8192))
        .with_state(state)
}

async fn script() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/javascript; charset=utf-8",
        )],
        include_str!("../../../../templates/admin/world_ops.js"),
    )
}

#[derive(Deserialize)]
struct Location {
    lang: String,
    #[serde(rename = "id")]
    world_id: String,
}

impl Location {
    fn validate(&self) -> Result<&'static str, StatusCode> {
        if self.world_id.trim().is_empty()
            || self.world_id.len() > 256
            || self.world_id.chars().any(char::is_control)
        {
            return Err(StatusCode::NOT_FOUND);
        }
        match self.lang.as_str() {
            "en" => Ok("en"),
            "pl" => Ok("pl"),
            _ => Err(StatusCode::NOT_FOUND),
        }
    }
}

struct InputField {
    name: String,
    required: bool,
    kind: InputKind,
}

enum InputKind {
    Integer { min: u64, max: u64 },
    Text { max: u64 },
    Options(Vec<String>),
    Checkbox,
}

fn definition(name: &str) -> Result<&'static GameOperation, StatusCode> {
    if !OPERATIONS.contains(&name) {
        return Err(StatusCode::BAD_REQUEST);
    }
    service::definitions()
        .find(|op| op.name == name)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

fn schema_fields(op: &GameOperation) -> Result<Vec<InputField>, StatusCode> {
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let schema: Value = serde_json::from_str(op.params_schema).map_err(|_| unavailable)?;
    schema["properties"]
        .as_object()
        .ok_or(unavailable)?
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "preview_digest" | "expected_revision"))
        .map(|(name, property)| {
            let field = match property["$ref"].as_str() {
                Some(reference) => schema
                    .pointer(reference.strip_prefix('#').ok_or(unavailable)?)
                    .ok_or(unavailable)?,
                None => property,
            };
            let kind = if let Some(options) = field["enum"].as_array() {
                InputKind::Options(
                    options
                        .iter()
                        .map(|v| v.as_str().map(str::to_owned).ok_or(unavailable))
                        .collect::<Result<_, _>>()?,
                )
            } else {
                match field["type"].as_str() {
                    Some("integer") => InputKind::Integer {
                        min: field["minimum"].as_u64().ok_or(unavailable)?,
                        max: field["maximum"].as_u64().ok_or(unavailable)?,
                    },
                    Some("string") => InputKind::Text {
                        max: field["maxLength"].as_u64().ok_or(unavailable)?,
                    },
                    _ if field["type"]
                        .as_array()
                        .is_some_and(|types| types.iter().any(|v| v == "boolean")) =>
                    {
                        InputKind::Checkbox
                    }
                    _ => return Err(unavailable),
                }
            };
            Ok(InputField {
                name: name.clone(),
                required: schema["required"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item == name))
                    && field["minLength"].as_u64() != Some(0),
                kind,
            })
        })
        .collect()
}

fn params(
    op: &GameOperation,
    mut fields: BTreeMap<String, String>,
    revision: Option<&str>,
) -> Result<String, StatusCode> {
    let invalid = StatusCode::BAD_REQUEST;
    let mut values = Map::new();
    for field in schema_fields(op)? {
        let input = fields.remove(&field.name);
        let value = match field.kind {
            InputKind::Integer { .. } => {
                Value::from(input.ok_or(invalid)?.parse::<u64>().map_err(|_| invalid)?)
            }
            InputKind::Text { .. } => {
                let input = input.ok_or(invalid)?;
                if input.contains('\0') {
                    return Err(invalid);
                }
                Value::from(input.replace("\r\n", "\n"))
            }
            InputKind::Options(_) => Value::from(input.ok_or(invalid)?),
            InputKind::Checkbox => Value::from(match input.as_deref() {
                None | Some("false") => false,
                Some("true") => true,
                _ => return Err(invalid),
            }),
        };
        values.insert(field.name, value);
    }
    if !fields.is_empty() {
        return Err(invalid);
    }
    if op.name == STATE {
        let revision = revision
            .filter(|value| !value.trim().is_empty())
            .ok_or(StatusCode::CONFLICT)?;
        values.insert("expected_revision".into(), revision.into());
    }
    let raw = Value::Object(values).to_string();
    let params = service::parse_params(op, &raw).map_err(|_| invalid)?;
    let canonical = control::canonical::encode_wire(&params).map_err(|_| invalid)?;
    String::from_utf8(canonical).map_err(|_| invalid)
}

async fn authorized<P: Permissions>(
    permissions: &P,
    context: CheckContext,
    op: &GameOperation,
) -> Result<(), StatusCode> {
    for scope in service::permissions(op).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)? {
        permissions
            .check_report(context, scope)
            .await
            .map_err(|e| e.into_response().status())?;
    }
    Ok(())
}

async fn read_agent<P>(state: &PanelState<P>, world: &str) -> Result<Option<String>, StatusCode> {
    let read = GAME_OPERATIONS
        .iter()
        .find(|op| op.name == Operation::World.name())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    service::world_agent(&state.commands.pool, world, read)
        .await
        .map(|agent| agent.map(|agent| agent.agent_id))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn latest<P>(
    state: &PanelState<P>,
    context: CheckContext,
    world: &str,
) -> Option<CachedResult> {
    let agent = read_agent(state, world).await.ok()??;
    state
        .channel
        .read(context.account, &agent, Operation::World, Some(world), None)
        .await
        .ok()?
        .result
}

fn allowed(commands: &Commands, op: &GameOperation) -> Result<(), &'static str> {
    commands
        .operation(op.name)
        .map(|_| ())
        .map_err(|_| "world-ops-allowlist")
}

async fn capability<P>(
    state: &PanelState<P>,
    world: &str,
    op: &GameOperation,
) -> Result<(), &'static str> {
    allowed(&state.commands, op)?;
    let owner = service::world_agent(&state.commands.pool, world, op)
        .await
        .map_err(|_| "world-ops-agent")?;
    if !owner
        .as_ref()
        .is_some_and(|agent| state.channel.has_result_authority(agent))
    {
        return Err("world-ops-agent");
    }
    if state.commands.signer.is_none() {
        return Err("world-ops-signer");
    }
    Ok(())
}

struct Choice {
    name: &'static str,
    label: String,
    fields: Vec<InputField>,
    disabled: Option<&'static str>,
    announcement: bool,
}

struct Observation {
    state: String,
    at: String,
}

impl Observation {
    fn from_result(result: &CachedResult) -> Option<Self> {
        let state = result
            .records
            .iter()
            .flat_map(|record| &record.fields)
            .find_map(|field| match (&field.label, &field.value) {
                (FieldLabel::State, FieldValue::Text(value)) => Some(value.clone()),
                _ => None,
            })?;
        Some(Self {
            state,
            at: OffsetDateTime::from(result.observed_at)
                .format(&Rfc3339)
                .ok()?,
        })
    }
}

#[derive(Template)]
#[template(
    path = "admin/world_ops.html",
    config = "src/console/templates/askama.toml"
)]
struct Page {
    lang: &'static str,
    world: String,
    observation: Option<Observation>,
    can_read: bool,
    choices: Vec<Choice>,
    announcement_max: u64,
    broadcast_disabled: Option<&'static str>,
    csrf: String,
}

impl Page {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }
    fn field_label(&self, name: &str) -> String {
        self.t(&format!("world-ops-{}", name.replace('_', "-")))
    }
}

async fn index<P: Permissions>(
    State(state): State<PanelState<P>>,
    Path(location): Path<Location>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    let lang = location.validate()?;
    let world = location.world_id;
    let can_read = state
        .permissions
        .check(context, Operation::World)
        .await
        .is_ok();
    let observation = if can_read {
        latest(&state, context, &world).await
    } else {
        None
    };
    let mut choices = Vec::new();
    let mut broadcast_disabled = None;
    for name in OPERATIONS {
        let op = definition(name)?;
        let mut disabled = if authorized(&state.permissions, context, op).await.is_ok() {
            capability(&state, &world, op).await.err()
        } else {
            Some("world-ops-permission")
        };
        if name == STATE
            && disabled.is_none()
            && observation
                .as_ref()
                .is_none_or(|read| read.revision.trim().is_empty())
        {
            disabled = Some("world-ops-revision");
        }
        if name == BROADCAST {
            broadcast_disabled = disabled;
        }
        choices.push(Choice {
            name,
            label: text(lang, &name.replace('.', "-")),
            fields: schema_fields(op)?,
            disabled,
            announcement: name == RESTART,
        });
    }
    if !can_read
        && choices
            .iter()
            .all(|choice| choice.disabled == Some("world-ops-permission"))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let announcement_max = schema_fields(definition(BROADCAST)?)?
        .into_iter()
        .find_map(|field| match field.kind {
            InputKind::Text { max } => Some(max),
            _ => None,
        })
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let current = observation.as_ref().and_then(Observation::from_result);
    if let (Some(result), Some(_)) = (&observation, &current) {
        super::commands::view_audit(
            &state.commands.pool,
            context,
            "console.world.ops_viewed",
            &result.request_id.to_string(),
        )
        .await?;
    }
    Ok(oteryn_web::render(&Page {
        lang,
        world,
        observation: current,
        can_read,
        choices,
        announcement_max,
        broadcast_disabled,
        csrf: super::commands::csrf(&session).await?,
    }))
}

fn decode(form: Vec<(String, String)>) -> Result<(String, BTreeMap<String, String>), StatusCode> {
    let mut fields = BTreeMap::new();
    for (name, value) in form {
        if fields.insert(name, value).is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    fields.remove("_csrf").ok_or(StatusCode::BAD_REQUEST)?;
    let action = fields.remove("operation").ok_or(StatusCode::BAD_REQUEST)?;
    Ok((action, fields))
}

async fn submit<P: Permissions>(
    State(state): State<PanelState<P>>,
    Path(location): Path<Location>,
    Extension(context): Extension<CheckContext>,
    session: Option<Extension<BrowserSession>>,
    verified: Option<Extension<oteryn_web::csrf::Verified>>,
    uri: axum::extract::OriginalUri,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, StatusCode> {
    let lang = location.validate()?;
    let world = &location.world_id;
    let (action, mut fields) = decode(form)?;
    if action == Operation::World.name() {
        state
            .permissions
            .check(context, Operation::World)
            .await
            .map_err(|e| e.into_response().status())?;
        if !fields.is_empty() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let session = session
            .filter(|_| verified.is_some())
            .ok_or(StatusCode::FORBIDDEN)?;
        let agent = read_agent(&state, world)
            .await?
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        state
            .channel
            .enqueue(context, &session, &agent, Operation::World, Some(world))
            .await
            .map_err(|e| e.into_response().status())?;
        return Ok(Redirect::to(uri.0.path()).into_response());
    }
    let op = definition(&action)?;
    authorized(&state.permissions, context, op).await?;
    if verified.is_none() {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Err(reason) = capability(&state, world, op).await {
        return Ok(locale::error_page(
            lang,
            StatusCode::CONFLICT,
            text(lang, reason),
        ));
    }
    let announcement = if action == RESTART {
        fields
            .remove("announcement")
            .filter(|value| !value.is_empty())
    } else {
        None
    };
    let announcement = if let Some(message) = announcement {
        let broadcast = definition(BROADCAST)?;
        authorized(&state.permissions, context, broadcast).await?;
        if let Err(reason) = capability(&state, world, broadcast).await {
            return Ok(locale::error_page(
                lang,
                StatusCode::CONFLICT,
                text(lang, reason),
            ));
        }
        Some(params(
            broadcast,
            BTreeMap::from([("text".into(), message)]),
            None,
        )?)
    } else {
        None
    };
    let read = if action == STATE {
        state
            .permissions
            .check(context, Operation::World)
            .await
            .map_err(|e| e.into_response().status())?;
        latest(&state, context, world).await
    } else {
        None
    };
    let raw = params(op, fields, read.as_ref().map(|read| read.revision.as_str()))?;
    let target = control::Target {
        world_id: Some(world.clone()),
        ..Default::default()
    };
    match state
        .commands
        .preview_world(context, op.name, &target, &raw, announcement.as_deref())
        .await
    {
        Ok(id) => Ok(super::commands::receipt_redirect(id, lang)),
        Err(error) => Ok(locale::error_page(
            lang,
            super::commands::status(&error),
            text(lang, super::commands::error_key(&error)),
        )),
    }
}

#[cfg(test)]
#[path = "world_ops_tests.rs"]
mod tests;
