//! Typed outfit and item correction forms on the character page.
use super::*;
use crate::control::catalog::{COMPENSATE, CONFISCATE, OUTFIT};
use serde_json::Map;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Control {
    Text {
        required: bool,
    },
    Number {
        min: u16,
        max: u16,
    },
    /// One of the values the pinned schema admits.
    Fixed(&'static str),
}

#[derive(Clone, Copy)]
pub(super) struct Field {
    pub name: &'static str,
    pub input: Control,
}

impl Field {
    pub(super) fn label(&self) -> String {
        format!("character-corrections-{}", self.name.replace('_', "-"))
    }
}

const fn text_field(name: &'static str) -> Field {
    Field {
        name,
        input: Control::Text { required: true },
    }
}

const fn number(name: &'static str, min: u16, max: u16) -> Field {
    Field {
        name,
        input: Control::Number { min, max },
    }
}

/// The ordered `colours` of the wire, one field each.
const COLOURS: [&str; 4] = ["colour_1", "colour_2", "colour_3", "colour_4"];

const OUTFIT_FIELDS: &[Field] = &[
    text_field("outfit_key"),
    number(COLOURS[0], 0, u16::MAX),
    number(COLOURS[1], 0, u16::MAX),
    number(COLOURS[2], 0, u16::MAX),
    number(COLOURS[3], 0, u16::MAX),
    number("addons", 0, 255),
    Field {
        name: "mount_key",
        input: Control::Text { required: false },
    },
    text_field("content_revision"),
    text_field("expected_appearance_revision"),
    text_field("expected_entitlement_revision"),
    text_field("evidence_ref"),
];

const COMPENSATE_FIELDS: &[Field] = &[
    text_field("item_definition_key"),
    text_field("definition_revision"),
    number("quantity", 1, 100),
    text_field("provenance_ref"),
    text_field("line_id"),
    text_field("loss_id"),
    text_field("expected_loss_revision"),
    text_field("expected_inventory_revision"),
];

const CONFISCATE_FIELDS: &[Field] = &[
    text_field("item_instance_id"),
    text_field("item_definition_key"),
    text_field("definition_revision"),
    number("quantity", 1, 100),
    Field {
        name: "custody_location",
        input: Control::Fixed("character_backpack"),
    },
    text_field("expected_custody_revision"),
    text_field("expected_inventory_revision"),
    text_field("provenance_ref"),
    text_field("line_id"),
];

const FORMS: [(&str, &[Field]); 3] = [
    (OUTFIT, OUTFIT_FIELDS),
    (COMPENSATE, COMPENSATE_FIELDS),
    (CONFISCATE, CONFISCATE_FIELDS),
];

pub(super) struct Correction {
    pub op: &'static str,
    pub label: String,
    pub disabled: Option<&'static str>,
    pub fields: &'static [Field],
}

/// Only allowlisted corrections are listed.
pub(super) async fn forms(
    state: &Commands,
    actor: CheckContext,
    lang: &str,
    owner: Option<&control::Agent>,
) -> Vec<Correction> {
    let auth = state.authorizer();
    let mut listed = Vec::new();
    for (name, fields) in FORMS {
        let Ok(op) = state.command(name) else {
            continue;
        };
        listed.push(Correction {
            op: op.name,
            label: text(lang, &op.name.replace('.', "-")),
            disabled: if commands::can_access(&auth, actor, op).await {
                super::disabled(state, owner, op)
            } else {
                Some("character-actions-permission")
            },
            fields,
        });
    }
    listed
}

pub(super) fn lookup(operation: &str) -> Option<(&'static str, &'static [Field])> {
    FORMS.into_iter().find(|(name, _)| *name == operation)
}

/// Exactly the fields of the form, each once. `None` is bad input.
fn params(fields: &[Field], form: Vec<(String, String)>) -> Option<Value> {
    let count = form.len();
    let mut values: std::collections::BTreeMap<String, String> = form.into_iter().collect();
    values.remove("_csrf")?;
    // A repeated field collapses in the map.
    if values.len() + 1 != count {
        return None;
    }
    let mut params = Map::new();
    let mut colours = Vec::new();
    for field in fields {
        let raw = values.remove(field.name)?;
        let raw = raw.trim();
        match field.input {
            Control::Text { required: false } if raw.is_empty() => {}
            Control::Text { .. } => {
                params.insert(field.name.into(), raw.into());
            }
            Control::Fixed(value) => {
                if raw != value {
                    return None;
                }
                params.insert(field.name.into(), raw.into());
            }
            Control::Number { min, max } => {
                let number: u16 = raw.parse().ok()?;
                if !(min..=max).contains(&number) {
                    return None;
                }
                if COLOURS.contains(&field.name) {
                    colours.push(number);
                } else {
                    params.insert(field.name.into(), number.into());
                }
            }
        }
    }
    if !values.is_empty() {
        return None;
    }
    if !colours.is_empty() {
        params.insert("colours".into(), colours.into());
    }
    Some(Value::Object(params))
}

pub(super) async fn preview(
    state: &Commands,
    actor: CheckContext,
    lang: &'static str,
    (operation, fields): (&'static str, &'static [Field]),
    target: &Target,
    form: Vec<(String, String)>,
) -> Result<Response, StatusCode> {
    let world = target.world_id.as_deref().ok_or(StatusCode::BAD_REQUEST)?;
    let character = target
        .character_id
        .as_deref()
        .ok_or(StatusCode::BAD_REQUEST)?;
    // An unreadable form reaches the service as input it refuses and audits.
    match state
        .preview_correction(actor, operation, (world, character), params(fields, form))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{catalog::correction_operation, commands::parse_params};

    fn filled(fields: &[Field]) -> Vec<(String, String)> {
        std::iter::once(("_csrf".into(), "token".into()))
            .chain(fields.iter().map(|field| {
                let value = match field.input {
                    Control::Text { .. } => "ref:1".to_owned(),
                    Control::Number { max, .. } => max.to_string(),
                    Control::Fixed(value) => value.to_owned(),
                };
                (field.name.to_owned(), value)
            }))
            .collect()
    }

    #[test]
    fn every_form_builds_the_pinned_parameters_and_nothing_else()
    -> Result<(), Box<dyn std::error::Error>> {
        for (name, fields) in FORMS {
            let op = correction_operation(name).ok_or(name)?;
            let built = params(fields, filled(fields)).ok_or(name)?;
            assert!(parse_params(op, &built.to_string()).is_ok(), "{name}");
            // Every pinned parameter has a field, except the server's digest.
            let schema: Value = serde_json::from_str(op.params_schema)?;
            let mut pinned: Vec<_> = schema["properties"]
                .as_object()
                .ok_or(name)?
                .keys()
                .filter(|key| *key != "preview_digest")
                .cloned()
                .collect();
            pinned.sort();
            let mut sent: Vec<_> = built.as_object().ok_or(name)?.keys().cloned().collect();
            sent.sort();
            assert_eq!(sent, pinned, "{name}");

            for index in 0..filled(fields).len() {
                let mut missing = filled(fields);
                missing.remove(index);
                assert!(params(fields, missing).is_none(), "{name}");
                let mut twice = filled(fields);
                twice.push(twice[index].clone());
                assert!(params(fields, twice).is_none(), "{name}");
            }
            for (key, value) in [("quantity", "0"), ("addons", "256"), ("colour_4", "-1")] {
                let mut wrong = filled(fields);
                if let Some(field) = wrong.iter_mut().find(|(field, _)| field == key) {
                    field.1 = value.into();
                    assert!(params(fields, wrong).is_none(), "{name} {key}");
                }
            }
            let mut extra = filled(fields);
            extra.push(("preview_digest".into(), "forged".into()));
            assert!(params(fields, extra).is_none(), "{name}");
            for lang in ["en", "pl"] {
                for field in fields {
                    assert_ne!(text(lang, &field.label()), field.label(), "{lang}");
                }
            }
        }
        let outfit = params(OUTFIT_FIELDS, filled(OUTFIT_FIELDS)).ok_or("outfit")?;
        assert_eq!(
            outfit["colours"],
            serde_json::json!([65535, 65535, 65535, 65535])
        );
        Ok(())
    }
}
