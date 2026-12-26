//! ADM-01 receipts selected by the stored operation and version.
use super::catalog::{
    GAME_OPERATIONS, GPO_OPERATIONS, GameOperation, PHASE2_VERSION, STAFF_OPERATIONS,
    analytics_queries, analytics_query,
};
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

pub(super) fn valid_preview(value: &Value) -> bool {
    static PREVIEW: LazyLock<Option<jsonschema::Validator>> = LazyLock::new(|| {
        let schema: Value = serde_json::from_str(PINNED).ok()?;
        jsonschema::validator_for(&json!({
            "$defs": schema["$defs"],
            "$ref": "#/$defs/Preview"
        }))
        .ok()
    });
    PREVIEW
        .as_ref()
        .is_some_and(|schema| schema.is_valid(value))
}

type Validators = HashMap<(&'static str, Option<&'static str>), jsonschema::Validator>;

static V1: LazyLock<Option<Validators>> =
    LazyLock::new(|| operation_schemas(|op| op.result_schema, |query| query.result_schema, ""));

static PARAMS: LazyLock<Option<Validators>> = LazyLock::new(|| {
    operation_schemas(
        |op| op.params_schema,
        |query| query.params_schema,
        "/properties/params",
    )
});

fn operation_schemas(
    operation_schema: impl Fn(&GameOperation) -> &'static str,
    named_schema: impl Fn(&super::catalog::EconomyQuery) -> &'static str,
    staff_part: &str,
) -> Option<Validators> {
    GAME_OPERATIONS
        .iter()
        .chain(GPO_OPERATIONS)
        .map(|op| ((op.name, None), operation_schema(op), ""))
        .chain(
            analytics_queries()
                .map(|query| (("analytics.query", Some(query.id)), named_schema(query), "")),
        )
        .chain(
            STAFF_OPERATIONS
                .iter()
                .map(|op| ((op.name, None), operation_schema(op), staff_part)),
        )
        .map(|(key, schema, part)| {
            let schema: Value = serde_json::from_str(schema).ok()?;
            let mut schema = schema.pointer(part)?.clone();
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
            || analytics_queries().all(|query| has_pair(Some(query.id))))
}

pub(super) fn query_form<'a>(operation: &str, params: &'a Value) -> Option<&'a str> {
    (operation == "analytics.query")
        .then(|| params.get("query_id").and_then(Value::as_str))
        .flatten()
}

/// The wire version of a request: a named analytics form fixes its own.
pub(crate) fn request_version(operation: &str, params: &Value) -> i32 {
    query_form(operation, params)
        .and_then(analytics_query)
        .map_or(PHASE2_VERSION, |query| query.version)
}

pub(crate) fn valid_phase2_params(operation: &str, params: &Value) -> bool {
    valid_versioned_params(operation, PHASE2_VERSION, params)
}

/// A named form is valid at its own version alone, in both directions.
pub(crate) fn valid_versioned_params(operation: &str, version: i32, params: &Value) -> bool {
    let form = query_form(operation, params);
    if form.is_some() && request_version(operation, params) != version {
        return false;
    }
    (operation != "analytics.query" || form.is_some())
        && (operation != "player.kick"
            || params["expected_session_generation"]
                .as_str()
                .is_some_and(|generation| generation.parse::<u64>().is_ok()))
        && PARAMS.as_ref().is_some_and(|schemas| {
            // The unnamed schema lists version 1. A later version has only its named form.
            (form.is_some() && version != PHASE2_VERSION
                || schemas
                    .get(&(operation, None))
                    .is_some_and(|schema| schema.is_valid(params)))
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
    let served = query_id
        .and_then(analytics_query)
        .map_or(PHASE2_VERSION, |query| query.version);
    version == served
        && V1
            .as_ref()
            .and_then(|schemas| schemas.get(&(operation, query_id)))
            .is_some_and(|validator| validator.is_valid(payload))
}

pub(crate) fn qualified_read(request: &store::Request) -> bool {
    request.kind == store::Kind::Query
        && !request.dry_run
        && (super::catalog::advertised_kind(&request.operation, request.operation_version)
            == Some(signer::Kind::Query)
            || (request.operation_version == 1
                && super::catalog::AGENT_CATALOG_READS.contains(&request.operation.as_str())
                && request.target.0 == super::Target::default()))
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
    if !valid_operation_frame(request, result, payload, now) {
        return false;
    }
    use signer::Status::*;
    match result.status {
        Succeeded => {
            result.error.is_none()
                && result.progress.is_none()
                && (request.operation != super::catalog::PLACEMENT
                    || placement_receipt(request, result))
                && if request.dry_run {
                    result.result.0.is_null()
                        || result
                            .dry_run_preview
                            .as_ref()
                            .is_some_and(|preview| previewed(request, &preview.0, &result.result.0))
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
                && result.completed_at.is_none()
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

pub(super) fn valid_operation_frame(
    request: &store::Request,
    result: &signer::ResultEnvelope,
    payload: &Value,
    now: OffsetDateTime,
) -> bool {
    use signer::Status::Succeeded;
    // The operation body is checked separately against its selected schema.
    let mut frame = payload.clone();
    let Some(fields) = frame.as_object_mut() else {
        return false;
    };
    fields.insert("result".into(), Value::Null);
    if result.request_id != request.request_id
        || result.admin_operation_id != request.admin_operation_id
        || result.dry_run_preview.is_some() != (request.dry_run && result.status == Succeeded)
        || !ENVELOPE
            .as_ref()
            .is_some_and(|schema| schema.is_valid(&frame))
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
    let admitted_command = request.kind == store::Kind::Command
        && !request.dry_run
        && matches!(
            request.status,
            store::Status::Accepted | store::Status::InProgress
        );
    result.status != Succeeded
        || completed.is_some_and(|at| at < request.expires_at || admitted_command)
}

pub(crate) fn analytics_filters_match(params: &Value, result: &Value) -> bool {
    let Some(applied) = result.get("filters").and_then(Value::as_object) else {
        return false;
    };
    applied.len() == 5
        && ["query_id", "grain", "params"].iter().all(|key| {
            applied
                .get(*key)
                .is_some_and(|value| Some(value) == params.get(*key))
        })
        && ["from", "to"].iter().all(|key| {
            let stamp = |value: &Value| OffsetDateTime::parse(value.as_str()?, &Rfc3339).ok();
            params
                .get(*key)
                .and_then(stamp)
                .is_some_and(|at| applied.get(*key).and_then(stamp) == Some(at))
        })
}

pub(crate) fn valid_operation_result(
    operation: &str,
    version: i32,
    params: &Value,
    result: &Value,
) -> bool {
    if operation == "sanction.revoke" && result.get("profile") != params.get("profile") {
        return false;
    }
    let staff = super::catalog::StaffOperation::lookup(operation).is_some();
    // The profile maps `pending` to accepted/in-progress, never to success.
    if staff && result.get("enforcement").and_then(Value::as_str) != Some("applied") {
        return false;
    }
    if operation == super::catalog::RENAME && !renamed(params, result) {
        return false;
    }
    if !corrected(operation, params, result) {
        return false;
    }
    if operation == super::catalog::PLACEMENT && !placed(params, result) {
        return false;
    }
    if operation == super::catalog::DELETION_STATUS && !deletion_status(params, result) {
        return false;
    }
    let echoes: &[(&str, &str)] = match operation {
        "analytics.query" => {
            return query_form(operation, params).is_some_and(|form| {
                result.get("query_id").and_then(Value::as_str) == Some(form)
                    && analytics_filters_match(params, result)
                    && valid_payload(operation, version, Some(form), result)
            });
        }
        "ops.alerts.ack" => &[("alert_id", "alert_id")],
        "sanction.ban.account" | "sanction.ban.character" | "sanction.mute" | "sanction.unmute" => {
            &[
                ("operation_id", "operation_id"),
                ("sanction_stream_id", "sanction_stream_id"),
                ("decision_revision", "decision_revision"),
            ]
        }
        "sanction.revoke" => &[
            ("operation_id", "operation_id"),
            ("sanction_stream_id", "sanction_stream_id"),
            ("decision_revision", "decision_revision"),
            ("profile", "profile"),
        ],
        "player.kick" => &[("expected_session_generation", "fenced_session_generation")],
        "world.state.set" => &[("state", "state")],
        "world.motd.set" => &[("text", "text")],
        _ if staff => &[
            ("sanction_id", "sanction_id"),
            ("sanction_revision", "sanction_revision"),
        ],
        _ => &[],
    };
    valid_success(operation, version, result)
        && echoes.iter().all(|(expected, actual)| {
            params
                .get(expected)
                .is_some_and(|value| result.get(actual) == Some(value))
        })
}

/// The effect names what was asked for. The pinned result schemas also admit a
/// dry-run body, which is never the result of an executed correction.
fn corrected(operation: &str, params: &Value, result: &Value) -> bool {
    use super::catalog::{COMPENSATE, CONFISCATE, OUTFIT};
    let same = |result: &Value, keys: &[&str]| keys.iter().all(|key| result[key] == params[key]);
    match operation {
        OUTFIT => {
            let look = &result["display_look"];
            // Without a requested mount, Game reports the one it kept.
            same(look, &["outfit_key", "colours", "addons"])
                && (params["mount_key"].is_null() || same(look, &["mount_key"]))
        }
        COMPENSATE => {
            result.get("preview").is_none()
                && same(result, &["quantity"])
                && result["remaining_quantity"]
                    .as_i64()
                    .is_some_and(|left| left >= 0)
        }
        CONFISCATE => {
            result.get("preview").is_none() && same(result, &["quantity", "item_instance_id"])
        }
        _ => true,
    }
}

/// An item correction's dry run may carry the pinned preview body. It has to
/// preview this request, under the preview that the approver will accept.
fn previewed(request: &store::Request, preview: &Value, body: &Value) -> bool {
    use super::catalog::{COMPENSATE, CONFISCATE};
    let echoes: &[(&str, &str)] = match request.operation.as_str() {
        COMPENSATE => &[
            ("loss_id", "loss_id"),
            ("provenance_ref", "provenance_ref"),
            ("item_definition_key", "definition_key"),
            ("definition_revision", "definition_revision"),
            ("quantity", "quantity"),
            ("expected_inventory_revision", "inventory_revision"),
            ("expected_loss_revision", "loss_revision"),
        ],
        CONFISCATE => &[
            ("item_instance_id", "item_instance_id"),
            ("item_definition_key", "item_definition_key"),
            ("definition_revision", "definition_revision"),
            ("quantity", "quantity"),
            ("provenance_ref", "provenance_ref"),
            ("line_id", "line_id"),
            ("custody_location", "custody_location"),
            ("expected_inventory_revision", "inventory_revision"),
            ("expected_custody_revision", "custody_revision"),
        ],
        _ => return false,
    };
    // The schema also admits the executed effect, which has no `preview`.
    body.get("preview") == Some(preview)
        && valid_success(&request.operation, request.operation_version, body)
        && body
            .get("remaining_quantity")
            .is_none_or(|left| left.as_i64().is_some_and(|left| left >= 0))
        && echoes.iter().all(|(asked, answered)| {
            request
                .params
                .get(asked)
                .is_some_and(|value| body.get(answered) == Some(value))
        })
}

/// Game moved this character, once, from and to what was asked for.
fn placed(params: &Value, result: &Value) -> bool {
    let (asked, moved) = (&params["placement"], &result["placement"]);
    let places = if asked["command"] == "TransferCharacterWorld" {
        moved["from_world_id"] == asked["expected_from_world_id"]
            && moved["world_id"] == asked["target_world_id"]
    } else {
        moved["world_id"] == asked["world_id"]
            && moved["from_channel_id"] == asked["expected_from_channel_id"]
            && moved["channel_id"] == asked["target_channel_id"]
    };
    places
        && moved["command"] == asked["command"]
        && ["account_id", "character_id"]
            .iter()
            .all(|key| result[key] == params[key])
        && decimal(&params["expected_character_revision"])
            .zip(decimal(&result["character_revision"]))
            .is_some_and(|(before, after)| before < after)
        && [
            "projection_epoch",
            "projection_revision",
            "recovery_generation",
        ]
        .iter()
        .all(|key| decimal(&result[key]).is_some())
}

/// Both stages name the Game ledger. A dry run states the one effect that the
/// approver accepts.
fn placement_receipt(request: &store::Request, result: &signer::ResultEnvelope) -> bool {
    let effects = result
        .dry_run_preview
        .as_ref()
        .and_then(|preview| preview.0["effects"].as_array());
    let expected = &request.params["expected_character_revision"];
    result
        .game_ledger_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty())
        && (!request.dry_run
            || effects.is_some_and(|effects| {
                effects.len() == 1
                    && effects.iter().all(|effect| {
                        effect["aggregate"] == "character_placement"
                            && effect["id"] == request.params["character_id"]
                            && effect["before_revision"] == *expected
                            && decimal(expected)
                                .zip(decimal(&effect["after_revision"]))
                                .is_some_and(|(before, after)| before < after)
                    })
            }))
}

/// A tombstone belongs to the schedule that was asked about.
fn deletion_status(params: &Value, result: &Value) -> bool {
    result.as_object().is_some_and(|fields| {
        fields.iter().all(|(key, value)| match key.as_str() {
            "lifecycle" => true,
            "tombstone_ref" => Some(value) == params.get("schedule_operation_id"),
            "deletion_effective_at" | "finalized_at" | "source_observed_at" => decimal(value)
                .and_then(|at| i64::try_from(at).ok())
                .is_some_and(|at| OffsetDateTime::from_unix_timestamp(at).is_ok()),
            _ => decimal(value).is_some(),
        })
    })
}

/// A positive number in the one spelling Game sends.
fn decimal(value: &Value) -> Option<u64> {
    let text = value.as_str()?;
    text.parse::<u64>()
        .ok()
        .filter(|number| *number > 0 && number.to_string() == text)
}

/// Whether the pinned envelope names this refusal.
pub(crate) fn known_error(code: &str) -> bool {
    static CODES: LazyLock<Vec<String>> = LazyLock::new(|| {
        serde_json::from_str::<Value>(PINNED)
            .ok()
            .and_then(|schema| {
                serde_json::from_value(schema.pointer("/$defs/ErrorCode/enum")?.clone()).ok()
            })
            .unwrap_or_default()
    });
    CODES.iter().any(|known| known == code)
}

/// Game returns the canonical spelling of the requested name at a later revision.
fn renamed(params: &Value, result: &Value) -> bool {
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let number = |value: &Value, key: &str| text(value, key)?.parse::<u64>().ok();
    text(params, "requested_name")
        .zip(text(result, "name"))
        .is_some_and(|(asked, name)| asked.eq_ignore_ascii_case(&name))
        && number(params, "expected_character_revision")
            .zip(number(result, "character_revision"))
            .is_some_and(|(before, after)| before < after)
        && ["projection_epoch", "projection_revision"]
            .iter()
            .all(|key| number(result, key).is_some())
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
        "analytics.query" => target
            .world_id
            .as_deref()
            .is_some_and(|id| payload["context"]["world_id"].as_str() == Some(id)),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletion_status_result_belongs_to_the_schedule() -> Result<(), serde_json::Error> {
        const OPERATION: &str = "character.deletion.status.get";
        let read = |fixture: &str| serde_json::from_str::<Value>(fixture);
        let request = read(include_str!(
            "fixtures/admin-control-gpo-v1/fixtures/gpo-6/request.json"
        ))?;
        let params = &request["params"];
        let pending = read(include_str!(
            "fixtures/admin-control-gpo-v1/fixtures/gpo-6/succeeded-pending.json"
        ))?["result"]
            .clone();
        let deleted = read(include_str!(
            "fixtures/admin-control-gpo-v1/fixtures/gpo-6/succeeded-deleted.json"
        ))?["result"]
            .clone();
        assert!(valid_phase2_params(OPERATION, params));
        for result in [&pending, &deleted] {
            assert!(valid_operation_result(OPERATION, 1, params, result));
        }
        for (result, field, wrong) in [
            (
                &deleted,
                "tombstone_ref",
                json!("019a5620-0000-7000-8000-000000000015"),
            ),
            (&deleted, "tombstone_ref", Value::Null),
            (&deleted, "finalized_at", json!("9223372036854775807")),
            (
                &pending,
                "tombstone_ref",
                params["schedule_operation_id"].clone(),
            ),
            (&pending, "character_revision", json!("0")),
            (&pending, "projection_epoch", json!("18446744073709551616")),
            (&pending, "source_observed_at", json!("01")),
            (&pending, "lifecycle", json!("ACTIVE")),
        ] {
            let mut changed = result.clone();
            changed[field] = wrong;
            assert!(
                !valid_operation_result(OPERATION, 1, params, &changed),
                "{field}"
            );
        }
        Ok(())
    }

    #[test]
    fn adm2_receipt_requires_matching_effects_and_filters() -> Result<(), serde_json::Error> {
        for (operation, params, result, wrong_field, wrong_value) in [
            (
                "ops.alerts.ack",
                json!({"alert_id":"alert-1"}),
                json!({"alert_id":"alert-1","acknowledged_at":"2026-11-05T12:00:00Z"}),
                "alert_id",
                json!("alert-2"),
            ),
            (
                "player.kick",
                json!({"expected_session_generation":"4"}),
                json!({"fenced_session_generation":"4"}),
                "fenced_session_generation",
                json!("5"),
            ),
            (
                "world.state.set",
                json!({"state":"maintenance"}),
                json!({"previous_state":"closed","state":"maintenance","sessions_kicked":0}),
                "state",
                json!("open"),
            ),
            (
                "world.motd.set",
                json!({"text":""}),
                json!({"text":""}),
                "text",
                json!("other"),
            ),
        ] {
            assert!(
                valid_operation_result(operation, 1, &params, &result),
                "{operation}"
            );
            let mut mismatched = result;
            mismatched[wrong_field] = wrong_value;
            assert!(valid_success(operation, 1, &mismatched), "{operation}");
            assert!(
                !valid_operation_result(operation, 1, &params, &mismatched),
                "{operation}"
            );
        }
        for (operation, profile, state) in [
            ("sanction.ban.character", "ban_character", "active"),
            ("sanction.mute", "mute", "active"),
            ("sanction.unmute", "mute", "revoked"),
            ("sanction.revoke", "ban_character", "revoked"),
        ] {
            let operation_id = uuid::Uuid::now_v7();
            let stream_id = uuid::Uuid::now_v7();
            let params = json!({
                "operation_id": operation_id, "sanction_stream_id": stream_id, "decision_revision": 2,
                "profile": profile,
            });
            let valid = json!({
                "operation_id": operation_id, "sanction_stream_id": stream_id, "decision_revision": 2,
                "profile": profile, "sanction_state": state, "runtime_effect": "none",
            });
            assert!(
                valid_operation_result(operation, 1, &params, &valid),
                "{operation}"
            );
            for (key, value) in [
                ("operation_id", json!(uuid::Uuid::now_v7())),
                ("sanction_stream_id", json!(uuid::Uuid::now_v7())),
                ("decision_revision", json!(3)),
            ] {
                let mut wrong = valid.clone();
                wrong[key] = value;
                assert!(valid_success(operation, 1, &wrong), "{operation}.{key}");
                assert!(
                    !valid_operation_result(operation, 1, &params, &wrong),
                    "{operation}.{key}"
                );
            }
        }
        let vector: Value = serde_json::from_str(include_str!(
            "fixtures/admin-control-v1/vectors/phase-2/analytics.query.top_wealth-valid.json"
        ))?;
        let params = &vector["request"]["params"];
        let mut result = vector["result"].clone();
        assert!(valid_operation_result(
            "analytics.query",
            1,
            params,
            &result
        ));
        result["filters"]["params"]["limit"] = json!(5);
        assert!(valid_payload(
            "analytics.query",
            1,
            Some("top_wealth"),
            &result
        ));
        assert!(!valid_operation_result(
            "analytics.query",
            1,
            params,
            &result
        ));
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn adm2_frozen_regression_rejects_same_form_mismatched_filters() -> Result<(), serde_json::Error> {
    let fixture: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/analytics.query.top_wealth-valid.json"
    ))?;
    let params = &fixture["request"]["params"];
    let mut result = fixture["result"].clone();
    assert!(valid_operation_result(
        "analytics.query",
        1,
        params,
        &result
    ));
    result["filters"]["from"] = serde_json::json!("2026-11-05T11:01:00Z");
    assert!(valid_payload(
        "analytics.query",
        1,
        Some("top_wealth"),
        &result
    ));
    assert!(!valid_operation_result(
        "analytics.query",
        1,
        params,
        &result
    ));
    Ok(())
}

#[cfg(test)]
#[test]
fn adm2_receipt_checks_echoed_alert_id() {
    let params = serde_json::json!({"alert_id":"expected"});
    let mut result =
        serde_json::json!({"alert_id":"expected","acknowledged_at":"2026-11-05T12:00:00Z"});
    assert!(valid_operation_result(
        "ops.alerts.ack",
        1,
        &params,
        &result
    ));
    result["alert_id"] = serde_json::json!("different");
    assert!(!valid_operation_result(
        "ops.alerts.ack",
        1,
        &params,
        &result
    ));
}

#[cfg(test)]
#[test]
fn adm2_receipt_checks_echoed_analytics_filters() -> Result<(), serde_json::Error> {
    let vector: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/analytics.query.top_wealth-valid.json"
    ))?;
    let params = &vector["request"]["params"];
    let mut result = vector["result"].clone();
    assert!(valid_operation_result(
        "analytics.query",
        1,
        params,
        &result
    ));
    result["filters"]["params"]["limit"] = serde_json::json!(9);
    assert!(!valid_operation_result(
        "analytics.query",
        1,
        params,
        &result
    ));
    Ok(())
}

#[cfg(test)]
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

#[cfg(test)]
#[test]
fn adm2_analytics_filter_instants_accept_equivalent_offsets() -> Result<(), serde_json::Error> {
    let vector: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/analytics.query.top_wealth-valid.json"
    ))?;
    let params = &vector["request"]["params"];
    let mut result = vector["result"].clone();
    let from = params["from"].as_str().unwrap_or_default();
    result["filters"]["from"] = serde_json::json!(from.replace('Z', "+00:00"));
    assert_ne!(result["filters"]["from"], params["from"]);
    assert!(analytics_filters_match(params, &result));
    assert!(valid_operation_result(
        "analytics.query",
        1,
        params,
        &result
    ));
    result["filters"]["from"] = serde_json::json!("2026-11-05T11:01:00Z");
    assert!(!analytics_filters_match(params, &result));
    Ok(())
}

#[cfg(test)]
#[path = "analytics_forms_tests.rs"]
mod analytics_forms_tests;
