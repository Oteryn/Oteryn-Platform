//! Schema-driven browser inputs over the existing command intent admission.
use super::*;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

const TYPED: &str = "/console/commands/typed";

pub(super) fn routes() -> Router<Commands> {
    Router::new().route(TYPED, get(index).post(preview))
}

#[derive(Clone)]
struct Field {
    path: String,
    kind: &'static str,
    options: Vec<String>,
    required: bool,
    nullable: bool,
    accepts_empty: bool,
}

fn fields(schema: &str) -> Result<BTreeMap<String, Field>, StatusCode> {
    let root: Value = serde_json::from_str(schema).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut fields = BTreeMap::new();
    collect(&root, &root, "", true, false, &mut fields)?;
    Ok(fields)
}

fn collect(
    root: &Value,
    schema: &Value,
    path: &str,
    required: bool,
    nullable: bool,
    fields: &mut BTreeMap<String, Field>,
) -> Result<(), StatusCode> {
    let unsupported = StatusCode::SERVICE_UNAVAILABLE;
    if let Some(name) = schema["$ref"].as_str() {
        let schema = root
            .pointer(name.strip_prefix('#').ok_or(unsupported)?)
            .ok_or(unsupported)?;
        return collect(root, schema, path, required, nullable, fields);
    }
    if let Some(branches) = schema["anyOf"].as_array() {
        let nullable = branches.iter().any(|branch| branch["type"] == "null");
        for branch in branches.iter().filter(|branch| branch["type"] != "null") {
            collect(root, branch, path, required && nullable, nullable, fields)?;
        }
        return Ok(());
    }
    if let Some(properties) = schema["properties"].as_object() {
        for (key, value) in properties {
            let path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            let required = required
                && schema["required"]
                    .as_array()
                    .is_some_and(|keys| keys.iter().any(|k| k == key));
            collect(root, value, &path, required, false, fields)?;
        }
        return Ok(());
    }
    let types = schema["type"].as_array();
    let nullable = nullable || types.is_some_and(|types| types.iter().any(|t| t == "null"));
    let kind = schema["type"].as_str().or_else(|| {
        types?
            .iter()
            .find_map(|t| t.as_str().filter(|t| *t != "null"))
    });
    let kind = match kind {
        Some("string") => "text",
        Some("integer") => "number",
        Some("boolean") => "boolean",
        Some("null") => "null",
        _ => return Err(unsupported),
    };
    let options = if kind == "boolean" {
        vec!["true".into(), "false".into()]
    } else {
        schema["enum"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    let field = fields.entry(path.into()).or_insert_with(|| Field {
        path: path.into(),
        kind,
        options: Vec::new(),
        required,
        accepts_empty: kind == "text" && schema["minLength"].as_u64() == Some(0),
        nullable,
    });
    field.accepts_empty |= kind == "text" && schema["minLength"].as_u64() == Some(0);
    field.options.extend(options);
    field.options.sort_unstable();
    field.options.dedup();
    Ok(())
}

fn set(root: &mut Map<String, Value>, path: &str, value: Value) -> Result<(), StatusCode> {
    if let Some((head, tail)) = path.split_once('.') {
        let node = root
            .entry(head)
            .or_insert_with(|| Value::Object(Map::new()));
        return set(
            node.as_object_mut().ok_or(StatusCode::BAD_REQUEST)?,
            tail,
            value,
        );
    }
    root.insert(path.into(), value);
    Ok(())
}

#[test]
fn adm2_world_typed_motd_forms_preserve_empty_text() -> Result<(), StatusCode> {
    let op = control::commands::definitions()
        .find(|op| op.name == "world.motd.set")
        .ok_or(StatusCode::NOT_FOUND)?;
    let form = BTreeMap::from([("param.text".into(), String::new())]);
    let integrity_schema = super::super::typed_command::fields(op.params_schema)?;
    assert_eq!(params(op.params_schema, form.clone())?, r#"{"text":""}"#);
    assert_eq!(
        super::super::typed_command::parameters(&integrity_schema, form)?,
        r#"{"text":""}"#
    );
    Ok(())
}

fn params(schema: &str, form: BTreeMap<String, String>) -> Result<String, StatusCode> {
    let fields = fields(schema)?;
    let mut result = Map::new();
    for (key, input) in &form {
        if !key.starts_with("param.") || !fields.contains_key(&key[6..]) {
            return Err(StatusCode::BAD_REQUEST);
        }
        if &key[6..] == "preview_digest" || fields[&key[6..]].kind == "null" || input.len() > 65_536
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    for (path, field) in fields {
        let Some(input) = form
            .get(&format!("param.{path}"))
            .filter(|input| !input.is_empty() || field.accepts_empty)
        else {
            if field.required && (field.nullable || field.kind == "null") {
                set(&mut result, &path, Value::Null)?;
            }
            continue;
        };
        let value = match field.kind {
            "number" => Value::Number(
                input
                    .parse::<i64>()
                    .map_err(|_| StatusCode::BAD_REQUEST)?
                    .into(),
            ),
            "boolean" => Value::Bool(input.parse().map_err(|_| StatusCode::BAD_REQUEST)?),
            _ => Value::String(input.clone()),
        };
        set(&mut result, &path, value)?;
    }
    Ok(Value::Object(result).to_string())
}

#[derive(Template)]
#[template(
    path = "admin/commands_typed.html",
    config = "src/console/templates/askama.toml"
)]
struct Page {
    lang: &'static str,
    csrf: String,
    choices: Vec<Choice>,
    operation: Option<&'static str>,
    fields: Vec<Field>,
}

struct Choice {
    name: &'static str,
    reason: Option<&'static str>,
}

impl Page {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

async fn index(
    State(state): State<Commands>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Query(query): Query<Selection>,
) -> CommandResponse {
    state.enabled().map_err(|_| StatusCode::NOT_FOUND)?;
    let mut choices = Vec::new();
    let mut operation = None;
    let mut inputs = Vec::new();
    let agents = state
        .store
        .agents()
        .await
        .map_err(|error| status(&error.into()))?;
    for op in control::commands::definitions().filter(|op| !op.name.starts_with("sanction.")) {
        if !can_access(&state.authorizer(), context, op).await {
            continue;
        }
        let reason = if !control::commands::generic_command(op) {
            Some("world-ops-title")
        } else {
            state.disabled_reason(op, &agents, None)
        };
        if reason.is_none() && query.operation.as_deref() == Some(op.name) {
            operation = Some(op.name);
            inputs = fields(op.params_schema)?
                .into_values()
                .filter(|field| field.path != "preview_digest" && field.kind != "null")
                .collect();
        }
        choices.push(Choice {
            name: op.name,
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
        operation.unwrap_or("typed-commands"),
    )
    .await?;
    Ok(oteryn_web::render(&Page {
        lang: query.language(&headers),
        csrf: csrf(&session).await?,
        choices,
        operation,
        fields: inputs,
    }))
}

async fn preview(
    State(state): State<Commands>,
    Extension(context): Extension<CheckContext>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    headers: HeaderMap,
    Query(query): Query<Selection>,
    Form(entries): Form<Vec<(String, String)>>,
) -> CommandResponse {
    state.enabled().map_err(|_| StatusCode::NOT_FOUND)?;
    let mut form = BTreeMap::new();
    for (key, value) in entries {
        if form.insert(key, value).is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    form.remove("_csrf").ok_or(StatusCode::BAD_REQUEST)?;
    let operation = form.remove("operation").ok_or(StatusCode::BAD_REQUEST)?;
    let op = state
        .operation(&operation)
        .map_err(|error| status(&error.into()))?;
    if !can_access(&state.authorizer(), context, op).await {
        return Err(StatusCode::FORBIDDEN);
    }
    let target = control::Target {
        world_id: nonempty(form.remove("world_id")),
        node_id: nonempty(form.remove("node_id")),
        character_id: nonempty(form.remove("character_id")),
        account_ref: nonempty(form.remove("account_ref")),
    };
    let raw = params(op.params_schema, form)?;
    submit_preview(
        state,
        context,
        operation,
        target,
        raw,
        query.language(&headers),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adm2_typed_motd_preserves_empty_text() -> Result<(), StatusCode> {
        let op = control::commands::definitions()
            .find(|op| op.name == "world.motd.set")
            .ok_or(StatusCode::NOT_FOUND)?;
        assert_eq!(
            params(op.params_schema, [("param.text".into(), "".into())].into())?,
            r#"{"text":""}"#,
        );
        Ok(())
    }

    #[test]
    fn adm2_typed_forms_submit_empty_motd() -> Result<(), Box<dyn std::error::Error>> {
        let op = control::commands::definitions()
            .find(|op| op.name == "world.motd.set")
            .ok_or("missing MOTD operation")?;
        let form = BTreeMap::from([("param.text".into(), String::new())]);
        let standalone_fields = fields(op.params_schema).map_err(|status| status.to_string())?;
        let alias_fields = super::super::typed_command::fields(op.params_schema)
            .map_err(|status| status.to_string())?;
        let alias = Index {
            lang: "en",
            choices: Vec::new(),
            operation: Some(op),
            schema: op.params_schema.into(),
            typed: true,
            fields: alias_fields,
            show_capabilities: false,
            show_approvals: false,
            worlds_visible: false,
            csrf: "fixture".into(),
        };
        let standalone = Page {
            lang: "en",
            choices: Vec::new(),
            operation: Some(op.name),
            fields: standalone_fields.into_values().collect(),
            csrf: "fixture".into(),
        };
        // Only staff who may approve get the link to the approvals page.
        assert!(!alias.render()?.contains("/admin/console/approvals"));
        for html in [alias.render()?, standalone.render()?] {
            assert!(!html.contains(r#"name="due_at""#));
            assert!(html.contains(r#"name="param.text">"#));
        }
        let decoded = [
            params(op.params_schema, form.clone()).map_err(|status| status.to_string())?,
            super::super::typed_command::parameters(&alias.fields, form)
                .map_err(|status| status.to_string())?,
        ];
        for json in decoded {
            assert_eq!(serde_json::from_str::<Value>(&json)?["text"], "");
        }
        let approver = Index {
            show_approvals: true,
            ..alias
        };
        assert!(
            approver
                .render()?
                .contains(r#"href="/en/admin/console/approvals""#)
        );
        Ok(())
    }

    #[test]
    fn adm2_integrity_typed_fields_cover_catalog() {
        for op in control::commands::definitions() {
            assert!(fields(op.params_schema).is_ok(), "{}", op.name);
        }
    }

    #[test]
    fn adm2_integrity_typed_nested_coordinates() -> Result<(), Box<dyn std::error::Error>> {
        let schema = control::commands::definitions()
            .find(|op| op.name == "player.teleport")
            .ok_or("player.teleport is missing from the command catalog")?
            .params_schema;
        let fields = BTreeMap::from([
            ("param.destination.kind".into(), "coordinates".into()),
            ("param.destination.position.x".into(), "1".into()),
            ("param.destination.position.y".into(), "2".into()),
            ("param.destination.position.z".into(), "3".into()),
        ]);
        let raw = params(schema, fields.clone()).map_err(|status| status.to_string())?;
        assert_eq!(
            raw,
            r#"{"destination":{"kind":"coordinates","position":{"x":1,"y":2,"z":3}}}"#
        );
        let mut invalid = fields;
        invalid.insert("param.destination.position.x".into(), "1.5".into());
        assert_eq!(params(schema, invalid), Err(StatusCode::BAD_REQUEST));
        assert!(params(schema, BTreeMap::from([("param.extra".into(), "1".into())])).is_err());
        let decoded: Vec<(String, String)> =
            serde_urlencoded::from_str("_csrf=test&param.destination.kind=temple")?;
        assert_eq!(decoded.len(), 2);
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn adm2_commands_typed_motd_can_be_cleared() -> Result<(), StatusCode> {
    let op = control::commands::definitions()
        .find(|op| op.name == "world.motd.set")
        .ok_or(StatusCode::NOT_FOUND)?;
    assert_eq!(
        params(
            op.params_schema,
            BTreeMap::from([("param.text".into(), String::new())])
        )?,
        r#"{"text":""}"#
    );
    assert_eq!(params(op.params_schema, BTreeMap::new())?, "{}");
    Ok(())
}

#[cfg(test)]
#[test]
fn adm2_commands_typed_preserves_empty_motd() -> Result<(), StatusCode> {
    let op = control::commands::definitions()
        .find(|op| op.name == "world.motd.set")
        .ok_or(StatusCode::NOT_FOUND)?;
    let result = params(
        op.params_schema,
        BTreeMap::from([("param.text".into(), String::new())]),
    )?;
    assert_eq!(result, r#"{"text":""}"#);
    Ok(())
}

#[cfg(test)]
#[test]
fn adm2_player_shared_typed_forms_preserve_an_empty_motd() -> Result<(), StatusCode> {
    let op = control::commands::definitions()
        .find(|op| op.name == "world.motd.set")
        .ok_or(StatusCode::NOT_FOUND)?;
    let form = BTreeMap::from([("param.text".into(), String::new())]);
    let integrity_fields = super::super::typed_command::fields(op.params_schema)?;
    assert_eq!(params(op.params_schema, form.clone())?, r#"{"text":""}"#);
    assert_eq!(
        super::super::typed_command::parameters(&integrity_fields, form)?,
        r#"{"text":""}"#
    );
    Ok(())
}
