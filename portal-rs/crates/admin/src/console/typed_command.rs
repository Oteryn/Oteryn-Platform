//! Render the pinned parameter schemas and decode only schema-declared fields.
use axum::http::StatusCode;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

type Result<T> = std::result::Result<T, StatusCode>;
const SCHEMA: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const INVALID: StatusCode = StatusCode::BAD_REQUEST;

pub(super) struct Field {
    pub name: String,
    pub kind: String,
    pub options: Vec<String>,
    pub required: bool,
    pub accepts_empty: bool,
    pub nullable: bool,
    pub accepts_empty: bool,
}

pub(super) fn fields(schema: &str) -> Result<Vec<Field>> {
    let schema: Value = serde_json::from_str(schema).map_err(|_| SCHEMA)?;
    let mut fields = BTreeMap::new();
    collect(&schema, &schema, "", true, &mut fields)?;
    Ok(fields.into_values().collect())
}

fn collect(
    root: &Value,
    schema: &Value,
    prefix: &str,
    required: bool,
    fields: &mut BTreeMap<String, Field>,
) -> Result<()> {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let pointer = reference.strip_prefix('#').ok_or(SCHEMA)?;
        return collect(
            root,
            root.pointer(pointer).ok_or(SCHEMA)?,
            prefix,
            required,
            fields,
        );
    }
    if let Some(alternatives) = schema.get("anyOf").and_then(Value::as_array) {
        for alternative in alternatives {
            let leaf = alternative.get("type").and_then(Value::as_str) == Some("null");
            collect(root, alternative, prefix, required && leaf, fields)?;
        }
        return Ok(());
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            if name == "preview_digest" {
                continue;
            }
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}.{name}")
            };
            let mandatory = schema
                .get("required")
                .and_then(Value::as_array)
                .is_some_and(|items| items.iter().any(|value| value.as_str() == Some(name)));
            collect(root, property, &path, required && mandatory, fields)?;
        }
        return Ok(());
    }
    let field_type = schema.get("type").ok_or(SCHEMA)?;
    let kind = field_type
        .as_str()
        .or_else(|| {
            field_type
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .find(|kind| *kind != "null")
        })
        .ok_or(SCHEMA)?;
    if !matches!(kind, "string" | "boolean" | "integer" | "null") {
        return Err(SCHEMA);
    }
    let options = schema
        .get("enum")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|value| value.as_str().map(str::to_owned).ok_or(SCHEMA))
        .collect::<Result<Vec<_>>>()?;
    let field = fields.entry(prefix.to_owned()).or_insert_with(|| Field {
        name: prefix.to_owned(),
        allows_empty: kind == "string"
            && schema.get("minLength").and_then(Value::as_u64) == Some(0),
        kind: kind.to_owned(),
        options: Vec::new(),
        required,
        accepts_empty: false,
        nullable: false,
        accepts_empty: false,
    });
    field.accepts_empty |= required && kind == "string" && schema["minLength"] == 0;
    field.nullable |= kind == "null"
        || field_type
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind == "null"));
    if field.kind == "null" {
        field.kind = kind.to_owned();
    } else if kind != "null" && field.kind != kind {
        return Err(SCHEMA);
    }
    field.accepts_empty |= kind == "string" && schema["minLength"].as_u64() == Some(0);
    field.options.extend(options);
    field.options.sort();
    field.options.dedup();
    Ok(())
}

pub(super) fn parameters(fields: &[Field], mut input: BTreeMap<String, String>) -> Result<String> {
    let mut params = Map::new();
    for field in fields {
        let submitted = input.remove(&format!("param.{}", field.name));
        let preserve_empty = submitted.is_some() && field.accepts_empty;
        let raw = submitted.unwrap_or_default();
        let explicit_null = input.remove(&format!("null.{}", field.name));
        if explicit_null
            .as_deref()
            .is_some_and(|value| value != "true" || !field.nullable || !raw.is_empty())
        {
            return Err(INVALID);
        }
        if raw.is_empty()
            && explicit_null.is_none()
            && !preserve_empty
            && !(field.kind == "null" && field.required)
        {
            continue; // The existing validator checks all schema requirements.
        }
        let value = match (field.kind.as_str(), explicit_null.is_some()) {
            (_, true) => Value::Null,
            ("string", false)
                if field.options.is_empty() || field.options.iter().any(|option| option == raw) =>
            {
                Value::String(raw.to_owned())
            }
            ("integer", false) => raw
                .parse::<i64>()
                .map(Value::from)
                .or_else(|_| raw.parse::<u64>().map(Value::from))
                .map_err(|_| INVALID)?,
            ("boolean", false) => Value::Bool(raw.parse().map_err(|_| INVALID)?),
            ("null", false) if raw.is_empty() => Value::Null,
            _ => return Err(INVALID),
        };
        let mut parts = field.name.split('.').peekable();
        let mut object = &mut params;
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                object.insert(part.to_owned(), value);
                break;
            }
            object = object
                .entry(part)
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .ok_or(SCHEMA)?;
        }
    }
    if !input.is_empty() {
        return Err(INVALID);
    }
    serde_json::to_string(&params).map_err(|_| SCHEMA)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::commands::definitions;

    #[test]
    fn adm2_integrity_typed_fields_cover_every_pinned_command() {
        for operation in definitions() {
            assert!(
                fields(operation.params_schema).is_ok(),
                "{}",
                operation.name
            );
        }
    }

    #[test]
    fn adm2_integrity_typed_fields_build_nested_json_and_refuse_extra_input() -> Result<()> {
        let op = definitions()
            .find(|op| op.name == "player.teleport")
            .ok_or(SCHEMA)?;
        let fields = fields(op.params_schema)?;
        let coordinates = BTreeMap::from([
            (
                "param.destination.kind".to_owned(),
                "coordinates".to_owned(),
            ),
            ("param.destination.position.x".to_owned(), "100".to_owned()),
            ("param.destination.position.y".to_owned(), "200".to_owned()),
            ("param.destination.position.z".to_owned(), "7".to_owned()),
        ]);
        let encoded = parameters(&fields, coordinates.clone())?;
        assert_eq!(
            encoded,
            r#"{"destination":{"kind":"coordinates","position":{"x":100,"y":200,"z":7}}}"#
        );
        let mut invalid = coordinates;
        invalid.insert("param.destination.position.x".into(), "1.5".into());
        assert_eq!(parameters(&fields, invalid), Err(INVALID));
        assert_eq!(
            parameters(
                &fields,
                BTreeMap::from([("param.preview_digest".into(), "forged".into())])
            ),
            Err(INVALID)
        );
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn adm2_integrity_typed_motd_can_be_cleared() -> Result<()> {
    let op = crate::control::commands::definitions()
        .find(|op| op.name == "world.motd.set")
        .ok_or(SCHEMA)?;
    let fields = fields(op.params_schema)?;
    assert_eq!(
        parameters(
            &fields,
            BTreeMap::from([("param.text".into(), String::new())])
        )?,
        r#"{"text":""}"#
    );
    assert_eq!(parameters(&fields, BTreeMap::new())?, "{}");
    Ok(())
}
