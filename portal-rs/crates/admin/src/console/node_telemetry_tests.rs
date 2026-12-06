use super::*;
use serde_json::{Value, json};

const FIXTURE: &str = include_str!(
    "../control/fixtures/admin-control-v1/vectors/phase-2/ops.metrics.series-valid.json"
);

#[test]
fn adm3_node_series_preserves_null_gaps() -> Result<(), Box<dyn std::error::Error>> {
    let fixture: Value = serde_json::from_str(FIXTURE)?;
    for metric in METRICS {
        let mut result = fixture["result"].clone();
        result["metric"] = json!(metric);
        let points = series_points(metric, &result).ok_or("missing valid series")?;
        assert_eq!(points[0].value, Some("12.5".into()));
        assert_eq!(points[1].value, None);
        assert_eq!(points[1].at, "2026-11-05T12:00:00Z");
        assert!(series_points("other_metric", &result).is_none());
        result["points"][1]
            .as_object_mut()
            .ok_or("point was not an object")?
            .remove("value");
        assert!(series_points(metric, &result).is_none());
    }
    Ok(())
}
