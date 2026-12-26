use super::*;
use crate::control::{Phase2Allowlist, catalog};
use sha2::{Digest, Sha256};
use std::path::Path;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const OPERATION: &str = "analytics.query";
const FORMS: &str = "src/control/fixtures/analytics-forms";
const ACTIVITY: [&str; 5] = [
    "ccu_peak",
    "dau",
    "players_online",
    "queue_drops",
    "session_length",
];

fn house() -> Result<(Value, Value), serde_json::Error> {
    Ok((
        serde_json::from_str(include_str!(
            "fixtures/analytics-forms/house_occupancy.params.json"
        ))?,
        serde_json::from_str(include_str!(
            "fixtures/analytics-forms/house_occupancy.result.json"
        ))?,
    ))
}

/// Game publishes no activity example, so this body follows the pinned schema.
fn activity(form: &str) -> (Value, Value) {
    let params = json!({
        "query_id": form,
        "params": {},
        "from": "2026-11-05T00:00:00Z",
        "to": "2026-11-07T00:00:00Z",
        "grain": "day",
    });
    let row = match form {
        "session_length" => json!({
            "bucket": "2026-11-05T00:00:00Z",
            "value": "90000",
            "samples": "3",
            "length_bins": ["1", "2", "0", "0", "0"],
        }),
        _ => json!({ "bucket": "2026-11-05T00:00:00Z", "value": "0" }),
    };
    let result = json!({
        "context": { "world_id": "019a5620-0000-7000-8000-000000000011" },
        "filters": params,
        "query_id": form,
        "rows": [row],
        "metric_revision": "1",
        "watermark": null,
        "completeness": "PARTIAL",
    });
    (params, result)
}

#[test]
fn later_analytics_fixtures_match_their_source_note() -> TestResult {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(FORMS);
    let source = std::fs::read_to_string(root.join("SOURCE.md"))?;
    let mut noted = std::collections::BTreeSet::from(["SOURCE.md".to_owned()]);
    for line in source.lines().filter(|line| line.starts_with("| `")) {
        let cells: Vec<_> = line
            .split('|')
            .map(|cell| cell.trim().trim_matches('`'))
            .filter(|cell| !cell.is_empty())
            .collect();
        let [file, _, digest, _] = cells.as_slice() else {
            return Err(format!("malformed source row: {line}").into());
        };
        let body = std::fs::read(root.join(file))?;
        assert_eq!(hex::encode(Sha256::digest(&body)), *digest, "{file}");
        noted.insert((*file).to_owned());
    }
    let mut stored = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir(&root)? {
        stored.insert(entry?.file_name().to_string_lossy().into_owned());
    }
    assert_eq!(stored, noted);
    Ok(())
}

#[test]
fn house_occupancy_uses_its_pinned_form_at_version_one() -> TestResult {
    let (params, result) = house()?;
    assert_eq!(request_version(OPERATION, &params), 1);
    assert!(valid_phase2_params(OPERATION, &params));
    assert!(valid_operation_result(OPERATION, 1, &params, &result));
    assert!(!valid_versioned_params(OPERATION, 2, &params));
    assert!(!valid_operation_result(OPERATION, 2, &params, &result));

    let mut hourly = params.clone();
    hourly["grain"] = json!("hour");
    assert!(!valid_phase2_params(OPERATION, &hourly));
    let mut empty = result.clone();
    empty["rows"] = json!([]);
    assert!(!valid_operation_result(OPERATION, 1, &params, &empty));
    Ok(())
}

#[test]
fn activity_forms_are_valid_at_version_two_alone() -> TestResult {
    for form in ACTIVITY {
        let (params, result) = activity(form);
        assert_eq!(request_version(OPERATION, &params), 2, "{form}");
        assert!(valid_versioned_params(OPERATION, 2, &params), "{form}");
        assert!(
            valid_operation_result(OPERATION, 2, &params, &result),
            "{form}"
        );
        assert!(!valid_phase2_params(OPERATION, &params), "{form}");
        assert!(
            !valid_operation_result(OPERATION, 1, &params, &result),
            "{form}"
        );

        let mut unknown = result.clone();
        unknown["rows"] = json!([]);
        unknown["completeness"] = json!("UNKNOWN");
        assert!(
            valid_operation_result(OPERATION, 2, &params, &unknown),
            "{form}"
        );
        for (pointer, bad) in [
            ("/rows/0/value", json!(5)),
            ("/rows/0/value", json!("05")),
            ("/rows/0/length_bins", json!(["1"])),
            ("/completeness", json!("COMPLETE")),
            ("/query_id", json!("gold_supply")),
            ("/filters/to", json!("2026-11-08T00:00:00Z")),
        ] {
            let mut changed = result.clone();
            if let Some(field) = changed.pointer_mut(pointer) {
                *field = bad;
            } else {
                changed["rows"][0]["length_bins"] = bad;
            }
            assert!(
                !valid_operation_result(OPERATION, 2, &params, &changed),
                "{form} {pointer}"
            );
        }
        let mut filtered = params.clone();
        filtered["params"] = json!({ "world": "other" });
        assert!(!valid_versioned_params(OPERATION, 2, &filtered), "{form}");
    }
    Ok(())
}

#[test]
fn economy_and_unknown_forms_stay_out_of_version_two() -> TestResult {
    let vector: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/analytics.query.gold_supply-valid.json"
    ))?;
    let params = &vector["request"]["params"];
    assert!(valid_versioned_params(OPERATION, 1, params));
    assert!(!valid_versioned_params(OPERATION, 2, params));
    for form in ["kills_by_creature", "level_distribution"] {
        let (mut params, mut result) = activity("dau");
        params["query_id"] = json!(form);
        result["query_id"] = json!(form);
        result["filters"] = params.clone();
        for version in [1, 2] {
            assert!(!valid_versioned_params(OPERATION, version, &params));
            assert!(!valid_operation_result(
                OPERATION, version, &params, &result
            ));
        }
    }
    Ok(())
}

#[test]
fn activity_version_needs_both_the_allowlist_and_the_switch() -> TestResult {
    let listed = Phase2Allowlist::new(vec![OPERATION.into(), "ops.metrics.series".into()])?;
    assert!(listed.operation(OPERATION, 1).is_some());
    assert!(
        listed
            .operation(OPERATION, catalog::ACTIVITY_VERSION)
            .is_none()
    );
    let active = listed.with_activity(true);
    assert!(active.operation(OPERATION, 1).is_some());
    assert!(
        active
            .operation(OPERATION, catalog::ACTIVITY_VERSION)
            .is_some()
    );
    assert!(active.operation(OPERATION, 3).is_none());
    assert!(active.operation("ops.metrics.series", 2).is_none());
    let unlisted = Phase2Allowlist::default().with_activity(true);
    assert!(unlisted.operation(OPERATION, 2).is_none());
    Ok(())
}
