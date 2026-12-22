//! Typed character commands over the shared preview and receipt flow.
use super::*;
use crate::control::{
    self, Target,
    catalog::GameOperation,
    commands::{
        CHARACTER_ACTIONS, Commands, definitions, offers_character_action, parse_params,
        validate_target,
    },
};
use axum::{
    extract::{DefaultBodyLimit, Path},
    http::{HeaderValue, header},
};
use serde_json::{Map, Value};

#[path = "character_sanctions.rs"]
mod staff_forms;
use staff_forms::StaffForms;
#[path = "character_rename.rs"]
mod rename_form;
use rename_form::RenameForm;
#[path = "character_corrections.rs"]
mod correction_forms;
use correction_forms::Correction;
#[path = "character_deletion.rs"]
mod deletion_form;
use deletion_form::DeletionForm;
#[path = "character_placement.rs"]
mod placement_form;
use placement_form::PlacementForm;

const PATH: &str = "/{lang}/admin/console/characters/{world_id}/{character_id}";

pub(super) fn routes(state: &Commands) -> Router {
    if state.enabled().is_err() {
        return Router::new();
    }
    Router::new()
        .route(PATH, get(page).post(preview))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(state.clone())
}

type CharacterPath = (String, String, String);

fn target(path: CharacterPath) -> Result<(&'static str, Target), StatusCode> {
    let (language, world, character) = path;
    let lang = access::language(Some(&language)).map_err(|_| StatusCode::NOT_FOUND)?;
    Ok((
        lang,
        Target {
            world_id: Some(world),
            character_id: Some(character),
            ..Target::default()
        },
    ))
}

fn operations() -> impl Iterator<Item = &'static GameOperation> {
    definitions().filter(|op| CHARACTER_ACTIONS.contains(&op.name))
}

pub(super) fn url(lang: &str, world: &str, character: &str) -> String {
    // Encode every non-alphanumeric byte so opaque Game IDs stay in one segment.
    fn segment(id: &str) -> String {
        use std::fmt::Write;
        let mut encoded = String::new();
        for byte in id.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
                encoded.push(char::from(byte));
            } else {
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
        encoded
    }
    format!(
        "/{lang}/admin/console/characters/{}/{}",
        segment(world),
        segment(character)
    )
}

#[derive(Template)]
#[template(
    path = "admin/character_actions.html",
    config = "src/console/templates/askama.toml"
)]
struct Page<'a> {
    lang: &'static str,
    world: &'a str,
    character: &'a str,
    csrf: String,
    choices: Vec<Choice>,
    dossier: String,
    sanctions: bool,
    enforcement: Option<String>,
    support_sanctions: bool,
    staff: Option<StaffForms>,
    rename: Option<RenameForm>,
    corrections: Vec<Correction>,
    deletion: Option<DeletionForm>,
    placement: Option<PlacementForm>,
}

impl Page<'_> {
    fn label(&self, key: &str) -> String {
        locale::message(self.lang, key, None, false).unwrap_or_else(|| access::tr(self.lang, key))
    }
}

struct Choice {
    op: &'static str,
    label: String,
    disabled: Option<&'static str>,
    forms: Vec<Fields>,
}

struct Fields {
    kind: String,
    inputs: Vec<Input>,
}

struct Input {
    name: String,
    label: String,
    numeric: bool,
    max_length: u64,
    min: i32,
    max: i32,
    pattern: String,
}

// Only required operator inputs are exposed. Protocol metadata such as
// preview_digest stays under the shared command flow's control.
fn fields(op: &GameOperation) -> Option<Vec<Fields>> {
    let schema: Value = serde_json::from_str(op.params_schema).ok()?;
    if let Some(destination) = schema.pointer("/properties/destination") {
        let variants = resolve(&schema, destination)?.get("anyOf")?.as_array()?;
        return variants
            .iter()
            .map(|variant| {
                let variant = resolve(&schema, variant)?;
                let kind = resolve(&schema, variant.pointer("/properties/kind")?)?
                    .pointer("/enum/0")?
                    .as_str()?
                    .to_owned();
                let mut inputs = Vec::new();
                collect_fields(&schema, variant, "destination.", &mut inputs)?;
                Some(Fields { kind, inputs })
            })
            .collect();
    }
    let mut inputs = Vec::new();
    collect_fields(&schema, &schema, "", &mut inputs)?;
    Some(vec![Fields {
        kind: String::new(),
        inputs,
    }])
}

fn resolve<'a>(root: &'a Value, schema: &'a Value) -> Option<&'a Value> {
    match schema.get("$ref") {
        Some(reference) => root.pointer(reference.as_str()?.strip_prefix('#')?),
        None => Some(schema),
    }
}

fn collect_fields(
    root: &Value,
    schema: &Value,
    prefix: &str,
    inputs: &mut Vec<Input>,
) -> Option<()> {
    for key in schema.get("required")?.as_array()? {
        let key = key.as_str()?;
        if prefix == "destination." && key == "kind" {
            continue;
        }
        let field = resolve(root, schema.get("properties")?.get(key)?)?;
        let name = format!("{prefix}{key}");
        let kind = field.get("type")?.as_str()?;
        if kind == "object" {
            collect_fields(root, field, &format!("{name}."), inputs)?;
            continue;
        }
        let numeric = match kind {
            "integer" if field.get("format")?.as_str()? == "int32" => true,
            "string" => false,
            _ => return None,
        };
        inputs.push(Input {
            name,
            label: format!("character-actions-field-{key}").replace('_', "-"),
            numeric,
            max_length: field
                .get("maxLength")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            min: i32::MIN,
            max: i32::MAX,
            pattern: field
                .get("pattern")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
        });
    }
    Some(())
}

fn insert(params: &mut Map<String, Value>, name: &str, value: Value) -> Option<()> {
    if let Some((object, field)) = name.split_once('.') {
        let nested = params
            .entry(object)
            .or_insert_with(|| Value::Object(Map::new()));
        insert(nested.as_object_mut()?, field, value)
    } else {
        params.insert(name.into(), value);
        Some(())
    }
}

fn params(op: &GameOperation, mut form: Vec<(String, String)>) -> Option<String> {
    fn take(form: &mut Vec<(String, String)>, name: &str) -> Option<String> {
        let index = form.iter().position(|(key, _)| key == name)?;
        Some(form.swap_remove(index).1)
    }
    take(&mut form, "_csrf")?;
    let kind = take(&mut form, "destination_kind")?;
    let fields = fields(op)?.into_iter().find(|fields| fields.kind == kind)?;
    let mut params = Map::new();
    if !kind.is_empty() {
        insert(&mut params, "destination.kind", Value::String(kind))?;
    }
    for input in fields.inputs {
        let raw = take(&mut form, &input.name)?;
        let value = if input.numeric {
            Value::from(raw.parse::<i32>().ok()?)
        } else {
            if input.name == "expected_session_generation" {
                raw.parse::<u64>().ok()?;
            }
            if raw.trim().is_empty() || raw.chars().any(char::is_control) {
                return None;
            }
            Value::String(raw)
        };
        insert(&mut params, &input.name, value)?;
    }
    if !form.is_empty() {
        return None;
    }
    let raw = String::from_utf8(control::canonical::encode_wire(&params).ok()?).ok()?;
    parse_params(op, &raw).ok()?;
    Some(raw)
}

fn disabled(
    state: &Commands,
    owner: Option<&control::Agent>,
    op: &GameOperation,
) -> Option<&'static str> {
    if state.command(op.name).is_err() {
        Some("character-actions-not-allowed")
    } else if !owner.is_some_and(|agent| offers_character_action(agent, op)) {
        Some("character-actions-agent-unavailable")
    } else if state.signer.is_none() {
        Some("character-actions-signer-unavailable")
    } else {
        None
    }
}

#[derive(Deserialize)]
struct View {
    /// Show bans older than this command in the lift form.
    bans_before: Option<Uuid>,
    /// Show the answer to this deletion status query.
    deletion: Option<Uuid>,
}

async fn page(
    State(state): State<Commands>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    enforcement: Option<Extension<super::enforcement::BrowserEnabled>>,
    channel: Option<Extension<StoredChannel>>,
    Path(path): Path<CharacterPath>,
    Query(view): Query<View>,
) -> Result<Response, StatusCode> {
    let (lang, target) = target(path)?;
    let auth = state.authorizer();
    auth.check(actor, Permission::GamePlayerRead)
        .await
        .map_err(|e| commands::status(&e.into()))?;
    let world = target.world_id.as_deref().ok_or(StatusCode::BAD_REQUEST)?;
    let character = target
        .character_id
        .as_deref()
        .ok_or(StatusCode::BAD_REQUEST)?;
    validate_target(
        operations().next().ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        &target,
        &Value::Null,
    )
    .map_err(|e| commands::status(&e.into()))?;
    let owner = state
        .character_agent(&state.pool, world)
        .await
        .map_err(|e| commands::status(&e.into()))?;
    let mut choices = Vec::new();
    for op in operations() {
        let disabled = if commands::can_access(&auth, actor, op).await {
            disabled(&state, owner.as_ref(), op)
        } else {
            Some("character-actions-permission")
        };
        choices.push(Choice {
            op: op.name,
            label: text(lang, &op.name.replace('.', "-")),
            disabled,
            forms: if disabled.is_none() {
                fields(op).ok_or(StatusCode::SERVICE_UNAVAILABLE)?
            } else {
                vec![]
            },
        });
    }
    let staff = staff_forms::forms(
        &state,
        actor,
        lang,
        owner.as_ref(),
        (world, character),
        view.bans_before,
    )
    .await?;
    let rename = rename_form::form(&state, actor, owner.as_ref(), (world, character)).await?;
    let corrections = correction_forms::forms(&state, actor, lang, owner.as_ref()).await;
    let deletion = deletion_form::form(
        channel.as_deref(),
        &state,
        actor,
        lang,
        &target,
        view.deletion,
    )
    .await?;
    let placement = placement_form::form(&state, actor, owner.as_ref(), (world, character)).await?;
    let query =
        serde_urlencoded::to_string([("lang", lang), ("world", world), ("character", character)])
            .map_err(|_| StatusCode::BAD_REQUEST)?;
    let dossier = format!("/admin/console/players?{query}");
    let sanction_read = auth
        .check(actor, Permission::GameSanctionRead)
        .await
        .is_ok();
    let enforcement = if sanction_read
        && enforcement.is_some()
        && character
            .parse::<Uuid>()
            .is_ok_and(|id| id.get_version_num() == 7)
    {
        let query = serde_urlencoded::to_string([("lang", lang), ("character", character)])
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        Some(format!("/admin/console/enforcement?{query}"))
    } else {
        None
    };
    commands::view_audit(
        &state.pool,
        actor,
        "console.character_actions.viewed",
        &format!("{world}/{character}"),
    )
    .await?;
    let mut response = oteryn_web::render(&Page {
        lang,
        world,
        character,
        choices,
        dossier,
        sanctions: sanction_read,
        enforcement,
        staff,
        rename,
        corrections,
        deletion,
        placement,
        csrf: commands::csrf(&session).await?,
        support_sanctions: std::env::var("PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED").as_deref()
            == Ok("true")
            && auth
                .check(actor, Permission::ManageSupportEnforcement)
                .await
                .is_ok(),
    });
    response
        .headers_mut()
        .insert(header::CONTENT_LANGUAGE, HeaderValue::from_static(lang));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    operation: String,
}

async fn preview(
    State(state): State<Commands>,
    Extension(actor): Extension<CheckContext>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    session: Option<Extension<BrowserSession>>,
    channel: Option<Extension<StoredChannel>>,
    (Path(path), Query(selection)): (Path<CharacterPath>, Query<Selection>),
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, StatusCode> {
    let (lang, target) = target(path)?;
    if let Some(op) = control::catalog::STAFF_OPERATIONS
        .iter()
        .find(|op| op.name == selection.operation)
    {
        return staff_forms::preview(&state, actor, lang, op, &target, form).await;
    }
    if selection.operation == control::catalog::RENAME {
        return rename_form::preview(&state, actor, lang, &target, form).await;
    }
    if selection.operation == control::catalog::PLACEMENT {
        return placement_form::preview(&state, actor, lang, &target, form).await;
    }
    if selection.operation == control::catalog::DELETION_STATUS {
        return deletion_form::submit(
            channel.as_deref(),
            &state,
            session.as_deref(),
            actor,
            lang,
            target,
            form,
        )
        .await;
    }
    if let Some(correction) = correction_forms::lookup(&selection.operation) {
        return correction_forms::preview(&state, actor, lang, correction, &target, form).await;
    }
    let op = operations()
        .find(|op| op.name == selection.operation)
        .ok_or(StatusCode::NOT_FOUND)?;
    state
        .operation(op.name)
        .map_err(|e| commands::status(&e.into()))?;
    let auth = state.authorizer();
    authorize_preview(op, |scope| auth.check(actor, scope)).await?;
    let Some(params) = params(op, form) else {
        return Ok(locale::error_page(
            lang,
            StatusCode::BAD_REQUEST,
            text(lang, "commands-invalid"),
        ));
    };
    let world = target.world_id.as_deref().ok_or(StatusCode::BAD_REQUEST)?;
    let owner = state
        .character_agent(&state.pool, world)
        .await
        .map_err(|e| commands::status(&e.into()))?;
    if let Some(reason) = disabled(&state, owner.as_ref(), op) {
        return Ok(locale::error_page(
            lang,
            StatusCode::SERVICE_UNAVAILABLE,
            text(lang, reason),
        ));
    }
    match state.preview(actor, op.name, target, &params).await {
        Ok(id) => Ok(commands::receipt_redirect(id, lang)),
        Err(error) => Ok(locale::error_page(
            lang,
            commands::status(&error),
            text(lang, commands::error_key(&error)),
        )),
    }
}

async fn authorize_preview<F: Future<Output = Result<(), rbac::Error>>>(
    op: &GameOperation,
    check: impl Fn(Permission) -> F,
) -> Result<(), StatusCode> {
    let scopes = control::commands::permissions(op).map_err(|e| commands::status(&e.into()))?;
    for permission in scopes {
        check(permission)
            .await
            .map_err(|e| commands::status(&e.into()))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "character_actions_tests.rs"]
mod tests;
