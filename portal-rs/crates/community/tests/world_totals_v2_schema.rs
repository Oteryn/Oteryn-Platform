//! Fixture validation for the proposed contract, independent of the ingest codecs.
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeMap, path::Path};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../docs/contracts/fixtures/public-families-v2"
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Schema {
    #[serde(rename = "$schema")]
    dialect: String,
    #[serde(rename = "$defs")]
    definitions: BTreeMap<String, Rule>,
    #[serde(rename = "oneOf")]
    alternatives: Vec<Rule>,
}

// The Community crate already has Serde and Regex. This test supports only the
// keywords used by the proposal schema. Serde rejects unsupported keywords.
#[derive(Deserialize)]
#[serde(untagged)]
enum Rule {
    Reference(Reference),
    Typed(TypedRule),
    Version(Version),
    Choice(Choice),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    #[serde(rename = "$ref")]
    target: String,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum TypedRule {
    Object {
        properties: BTreeMap<String, Rule>,
        required: Vec<String>,
        #[serde(rename = "additionalProperties")]
        additional_properties: bool,
    },
    Array {
        items: Box<Rule>,
        #[serde(rename = "maxItems")]
        max_items: usize,
    },
    String {
        pattern: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Version {
    #[serde(rename = "const")]
    number: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    #[serde(rename = "enum")]
    values: Vec<String>,
}

impl Rule {
    fn accepts(&self, value: &Value, schema: &Schema, depth: usize) -> TestResult<bool> {
        if depth > 16 {
            return Err("schema reference or nesting limit exceeded".into());
        }
        let accepts = |rule: &Rule, value: &Value| rule.accepts(value, schema, depth + 1);
        match self {
            Self::Reference(reference) => {
                let rule = reference
                    .target
                    .strip_prefix("#/$defs/")
                    .and_then(|name| schema.definitions.get(name))
                    .ok_or_else(|| format!("unresolved schema reference {}", reference.target))?;
                accepts(rule, value)
            }
            Self::Typed(TypedRule::Object {
                properties,
                required,
                additional_properties,
            }) => {
                let Some(object) = value.as_object() else {
                    return Ok(false);
                };
                if !required.iter().all(|key| object.contains_key(key)) {
                    return Ok(false);
                }
                for (key, member) in object {
                    match properties.get(key) {
                        Some(rule) if !accepts(rule, member)? => return Ok(false),
                        None if !additional_properties => return Ok(false),
                        _ => {}
                    }
                }
                Ok(true)
            }
            Self::Typed(TypedRule::Array { items, max_items }) => {
                let Some(array) = value.as_array().filter(|array| array.len() <= *max_items) else {
                    return Ok(false);
                };
                for item in array {
                    if !accepts(items, item)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Self::Typed(TypedRule::String { pattern }) => {
                let pattern = regex::Regex::new(pattern)?;
                Ok(value.as_str().is_some_and(|text| pattern.is_match(text)))
            }
            Self::Version(version) => Ok(value.as_f64() == Some(f64::from(version.number))),
            Self::Choice(choice) => Ok(value
                .as_str()
                .is_some_and(|text| choice.values.iter().any(|allowed| allowed == text))),
        }
    }
}

fn validate(schema: &Schema, path: &Path, expected: bool) -> TestResult {
    let data = std::fs::read(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let value =
        serde_json::from_slice(&data).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut matches = 0;
    for rule in &schema.alternatives {
        matches += usize::from(rule.accepts(&value, schema, 0)?);
    }
    assert_eq!(matches == 1, expected, "{}", path.display());
    Ok(())
}

#[test]
fn proposed_world_totals_fixtures_match_the_schema() -> TestResult {
    let dir = Path::new(FIXTURES);
    let schema: Schema = serde_json::from_slice(&std::fs::read(dir.join("schema.json"))?)?;
    assert_eq!(
        schema.dialect,
        "https://json-schema.org/draft/2020-12/schema"
    );

    // The pre-existing V2 watermark is also a compatibility vector.
    validate(
        &schema,
        &dir.join("../public-game-families-v2/valid-character-skills-watermark.json"),
        true,
    )?;

    let mut cases = [0, 0];
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return Err(format!("invalid fixture name: {}", path.display()).into());
        };
        if name == "schema.json" {
            continue;
        }
        let expected = match name {
            _ if name.starts_with("valid-") && name.ends_with(".json") => true,
            _ if name.starts_with("invalid-") && name.ends_with(".json") => false,
            _ => return Err(format!("unclassified fixture: {name}").into()),
        };
        validate(&schema, &path, expected)?;
        cases[usize::from(expected)] += 1;
    }
    assert!(cases.iter().all(|count| *count > 0));
    Ok(())
}
