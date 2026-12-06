//! ADM-01 receipts selected by the stored operation and version.
use super::catalog::{ECONOMY_QUERIES, GAME_OPERATIONS, GameOperation};
use super::{signer, store};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::LazyLock};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const PINNED: &str = include_str!("fixtures/admin-control-v1/result.schema.json");

static ENVELOPE: LazyLock<Option<jsonschema::Validator>> = LazyLock::new(|| {
    let mut schema: Value = serde_json::from_str(PINNED).ok()?;
    enforce_integer_formats(&mut schema);
    jsonschema::validator_for(&schema).ok()
});

type Validators = HashMap<(&'static str, Option<&'static str>), jsonschema::Validator>;

static V1: LazyLock<Option<Validators>> =
    LazyLock::new(|| operation_schemas(|op| op.result_schema, |query| query.result_schema));

static PARAMS: LazyLock<Option<Validators>> =
    LazyLock::new(|| operation_schemas(|op| op.params_schema, |query| query.params_schema));

fn operation_schemas(
    operation_schema: impl Fn(&GameOperation) -> &'static str,
    named_schema: impl Fn(&super::catalog::EconomyQuery) -> &'static str,
) -> Option<Validators> {
    GAME_OPERATIONS
        .iter()
        .map(|op| ((op.name, None), operation_schema(op)))
        .chain(
            ECONOMY_QUERIES
                .iter()
                .map(|query| (("analytics.query", Some(query.id)), named_schema(query))),
        )
        .map(|(key, schema)| {
            let mut schema = serde_json::from_str(schema).ok()?;
            enforce_integer_formats(&mut schema);
            let validator = jsonschema::validator_for(&schema).ok()?;
            Some((key, validator))
        })
        .collect()
}

pub(super) fn has_phase2_schemas(operation: &str) -> bool {
    let has_pair = |query_id| {
        PARAMS
            .as_ref()
            .is_some_and(|schemas| schemas.contains_key(&(operation, query_id)))
            && V1
                .as_ref()
                .is_some_and(|schemas| schemas.contains_key(&(operation, query_id)))
    };
    has_pair(None)
        && (operation != "analytics.query"
            || ECONOMY_QUERIES.iter().all(|query| has_pair(Some(query.id))))
}

pub(super) fn query_form<'a>(operation: &str, params: &'a Value) -> Option<&'a str> {
    (operation == "analytics.query")
        .then(|| params.get("query_id").and_then(Value::as_str))
        .flatten()
}

pub(super) fn valid_phase2_params(operation: &str, params: &Value) -> bool {
    let form = query_form(operation, params);
    (operation != "analytics.query" || form.is_some())
        && (operation != "player.kick"
            || params["expected_session_generation"]
                .as_str()
                .is_some_and(|generation| generation.parse::<u64>().is_ok()))
        && PARAMS.as_ref().is_some_and(|schemas| {
            schemas
                .get(&(operation, None))
                .is_some_and(|schema| schema.is_valid(params))
                && schemas
                    .get(&(operation, form))
                    .is_some_and(|schema| schema.is_valid(params))
        })
}

// The generated schema uses format annotations for Rust integer widths.
// JSON Schema treats these as annotations, so add their numeric constraints.
fn enforce_integer_formats(schema: &mut Value) {
    match schema {
        Value::Object(fields) => {
            let bounds = match fields.get("format").and_then(Value::as_str) {
                Some("uint16") => Some((0, i64::from(u16::MAX))),
                Some("uint32") => Some((0, i64::from(u32::MAX))),
                Some("int32") => Some((i64::from(i32::MIN), i64::from(i32::MAX))),
                _ => None,
            };
            if let Some((min, max)) = bounds {
                fields.entry("minimum").or_insert_with(|| json!(min));
                fields.entry("maximum").or_insert_with(|| json!(max));
            }
            fields.values_mut().for_each(enforce_integer_formats);
        }
        Value::Array(items) => items.iter_mut().for_each(enforce_integer_formats),
        _ => {}
    }
}

pub(super) fn initialize() -> bool {
    ENVELOPE.is_some() && V1.is_some()
}

pub(crate) fn valid_success(operation: &str, version: i32, payload: &Value) -> bool {
    valid_payload(operation, version, None, payload)
}

/// Validate against the schema for the operation, or its signed named-query form.
pub(super) fn valid_payload(
    operation: &str,
    version: i32,
    query_id: Option<&str>,
    payload: &Value,
) -> bool {
    version == 1
        && V1
            .as_ref()
            .and_then(|schemas| schemas.get(&(operation, query_id)))
            .is_some_and(|validator| validator.is_valid(payload))
}

pub(crate) fn qualified_read(request: &store::Request) -> bool {
    request.kind == store::Kind::Query
        && !request.dry_run
        && super::catalog::advertised_kind(&request.operation, request.operation_version)
            == Some(signer::Kind::Query)
}

pub(crate) fn valid_receipt(
    request: &store::Request,
    result: &signer::ResultEnvelope,
    payload: &Value,
    now: OffsetDateTime,
) -> bool {
    qualified_read(request) && valid_operation_receipt(request, result, payload, now)
}

/// Call only after qualifying the operation against the transport policy.
pub(super) fn valid_operation_receipt(
    request: &store::Request,
    result: &signer::ResultEnvelope,
    payload: &Value,
    now: OffsetDateTime,
) -> bool {
    use signer::Status::*;
    if result.request_id != request.request_id
        || result.admin_operation_id != request.admin_operation_id
        || result.dry_run_preview.is_some() != (request.dry_run && result.status == Succeeded)
        || !ENVELOPE
            .as_ref()
            .is_some_and(|schema| schema.is_valid(payload))
    {
        return false;
    }
    let completed = result
        .completed_at
        .as_deref()
        .and_then(|stamp| OffsetDateTime::parse(stamp, &Rfc3339).ok());
    if result.completed_at.is_some()
        && completed.is_none_or(|at| !completed_after_issuance(request, at) || at > now)
    {
        return false;
    }
    match result.status {
        Succeeded => {
            result.error.is_none()
                && result.progress.is_none()
                && completed.is_some_and(|at| at < request.expires_at)
                && if request.dry_run {
                    result.result.0.is_null()
                } else {
                    valid_operation_result(
                        &request.operation,
                        request.operation_version,
                        &request.params,
                        &result.result.0,
                    ) && matches_detail_target(
                        &request.operation,
                        &request.target.0,
                        &result.result.0,
                    )
                }
        }
        Accepted | InProgress => {
            result.error.is_none()
                && result.result.0.is_null()
                && completed.is_none()
                && if result.status == Accepted {
                    result.progress.is_none()
                } else {
                    result
                        .progress
                        .as_ref()
                        .is_some_and(|p| p.of > 0 && p.step <= p.of)
                }
        }
        Failed | Rejected | Expired | Cancelled => {
            result.result.0.is_null()
                && result.progress.is_none()
                && (matches!(result.status, Expired | Cancelled) || result.error.is_some())
        }
    }
}

pub(super) fn valid_operation_result(
    operation: &str,
    version: i32,
    params: &Value,
    result: &Value,
) -> bool {
    if operation != "analytics.query" {
        return valid_success(operation, version, result)
            && match operation {
                "player.kick" => {
                    params["expected_session_generation"] == result["fenced_session_generation"]
                }
                "sanction.ban.account"
                | "sanction.ban.character"
                | "sanction.mute"
                | "sanction.unmute"
                | "sanction.revoke" => ["operation_id", "sanction_stream_id", "decision_revision"]
                    .iter()
                    .all(|field| params.get(field) == result.get(field)),
                _ => true,
            };
    }
    query_form(operation, params).is_some_and(|form| {
        result.get("query_id").and_then(Value::as_str) == Some(form)
            && valid_payload(operation, version, Some(form), result)
    })
}

// Game reports completion in whole seconds. Legacy Platform queries could
// store fractional issuance times within that same second.
pub(super) fn completed_after_issuance(
    request: &store::Request,
    completed: OffsetDateTime,
) -> bool {
    completed >= request.issued_at
        || (completed.nanosecond() == 0
            && completed.unix_timestamp() == request.issued_at.unix_timestamp())
}

pub(crate) fn matches_detail_target(
    operation: &str,
    target: &super::Target,
    payload: &Value,
) -> bool {
    let matches = |field, expected| payload.get(field).and_then(Value::as_str) == Some(expected);
    match operation {
        "world.get" => target
            .world_id
            .as_deref()
            .is_some_and(|id| matches("world_id", id)),
        "node.get" => target
            .node_id
            .as_deref()
            .is_some_and(|id| matches("node_id", id)),
        "player.character.get" => {
            target
                .character_id
                .as_deref()
                .is_some_and(|id| matches("character_id", id))
                && target
                    .world_id
                    .as_deref()
                    .is_none_or(|id| matches("world_id", id))
        }
        _ => true,
    }
}

#[test]
fn adm2_player_receipt_binds_effect_identifiers() -> Result<(), serde_json::Error> {
    let params = json!({"expected_session_generation":"15"});
    assert!(valid_operation_result(
        "player.kick",
        1,
        &params,
        &json!({"fenced_session_generation":"15"})
    ));
    assert!(!valid_operation_result(
        "player.kick",
        1,
        &params,
        &json!({"fenced_session_generation":"16"})
    ));
    for (operation, fixture) in [
        (
            "sanction.ban.character",
            include_str!(
                "fixtures/admin-control-v1/vectors/phase-2/sanction.ban.character-valid.json"
            ),
        ),
        (
            "sanction.mute",
            include_str!("fixtures/admin-control-v1/vectors/phase-2/sanction.mute-valid.json"),
        ),
        (
            "sanction.unmute",
            include_str!("fixtures/admin-control-v1/vectors/phase-2/sanction.unmute-valid.json"),
        ),
        (
            "sanction.revoke",
            include_str!("fixtures/admin-control-v1/vectors/phase-2/sanction.revoke-valid.json"),
        ),
    ] {
        let fixture: Value = serde_json::from_str(fixture)?;
        let params = &fixture["request"]["params"];
        let result = &fixture["result"];
        assert!(valid_operation_result(operation, 1, params, result));
        for (field, different) in [
            (
                "operation_id",
                json!("019a5620-0000-7000-8001-000000002000"),
            ),
            (
                "sanction_stream_id",
                json!("019a5620-0000-7000-8001-000000002001"),
            ),
            ("decision_revision", json!(42)),
        ] {
            let mut mismatched = result.clone();
            mismatched[field] = different;
            assert!(valid_success(operation, 1, &mismatched));
            assert!(
                !valid_operation_result(operation, 1, params, &mismatched),
                "{operation} {field}"
            );
        }
    }
    Ok(())
}
