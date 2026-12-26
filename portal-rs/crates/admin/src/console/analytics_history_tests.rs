use super::*;
use time::macros::datetime;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const WORLD: &str = "019a5620-0000-7000-8000-000000000011";
const NOW: OffsetDateTime = datetime!(2026-12-26 13:45:10.5 UTC);

fn params(form: Form) -> Result<Value, std::io::Error> {
    form.params(Some(3031), NOW)
        .ok_or_else(|| std::io::Error::other(form.id()))
}

/// A body in the pinned shape of the form, with one row in `bucket`.
fn body(form: Form, params: &Value, bucket: &str) -> Value {
    let mut row = serde_json::Map::new();
    if form.activity() {
        row.insert("bucket".into(), json!(bucket));
    } else if form != Form::Economy(Analytics::TopWealth) {
        row.insert("bucket_start".into(), json!(bucket));
    }
    for &label in form.labels() {
        let value = match label {
            "item_type_id" => json!(3031),
            "rank" => json!(1),
            _ => json!("sample"),
        };
        row.insert(label.into(), value);
    }
    for &metric in form.metrics() {
        row.insert(metric.into(), json!("7"));
    }
    if form == Form::SessionLength {
        row.insert("samples".into(), json!("1"));
        row.insert("length_bins".into(), json!(["1", "0", "0", "0", "0"]));
    }
    let context = if form.activity() {
        json!({ "world_id": WORLD })
    } else {
        json!({
            "world_id": WORLD, "world_age_days": 1, "active_characters": null,
            "ruleset_revision": "test-rules", "content_revision": "test-content",
        })
    };
    json!({
        "query_id": form.id(), "filters": params, "metric_revision": "test-revision",
        "watermark": params["from"], "completeness": "PARTIAL",
        "context": context, "rows": [row],
    })
}

#[test]
fn every_form_asks_a_valid_read_within_its_window() -> TestResult {
    for form in Form::ALL {
        let params = params(form)?;
        let version = result_schema::request_version(OPERATION, &params);
        assert_eq!(
            version,
            if form.activity() {
                catalog::ACTIVITY_VERSION
            } else {
                catalog::PHASE2_VERSION
            },
            "{}",
            form.id()
        );
        assert!(
            result_schema::valid_versioned_params(OPERATION, version, &params),
            "{params}"
        );
        let from = stamp(&params["from"]).ok_or("from")?;
        let to = stamp(&params["to"]).ok_or("to")?;
        assert_eq!(form.grain().floor(from), from);
        assert_eq!(form.grain().floor(to), to);
        if form.activity() {
            assert!(to <= NOW, "{} asks for an open bucket", form.id());
        } else {
            assert!(from <= NOW && NOW < to, "{} misses today", form.id());
        }
        assert_eq!(
            to - from,
            if form.snapshot() {
                form.grain().step()
            } else {
                Duration::days(form.window_days())
            }
        );
        assert!(i64::from(form.retention_days()) >= form.window_days());
    }
    // A price query needs its item type.
    assert!(
        Form::Economy(Analytics::MarketPrice)
            .params(None, NOW)
            .is_none()
    );
    Ok(())
}

#[test]
fn an_answer_keeps_only_rows_of_its_own_range_and_grain() -> TestResult {
    for form in Form::ALL {
        let params = params(form)?;
        let from = params["from"].as_str().ok_or("from")?;
        let good = body(form, &params, from);
        let answer = Answer::read(&params, &good, NOW).ok_or_else(|| form.id().to_owned())?;
        assert_eq!(answer.form, form);
        assert_eq!(
            answer.buckets.keys().copied().collect::<Vec<_>>(),
            [answer.from]
        );
        assert_eq!(answer.watermark, stamp(&params["from"]));
        assert_eq!(answer.completeness, "PARTIAL");
        assert_eq!(
            answer.item_type,
            if form == Form::Economy(Analytics::MarketPrice) {
                "3031"
            } else {
                ""
            }
        );

        let mut repeated = good.clone();
        repeated["rows"] = json!([good["rows"][0], good["rows"][0]]);
        assert!(Answer::read(&params, &repeated, NOW).is_none());
        if form != Form::Economy(Analytics::TopWealth) {
            let step = form.grain().step();
            for bucket in [
                answer.from - step,
                answer.to,
                answer.from + Duration::minutes(1),
            ] {
                let bad = body(form, &params, &bucket.format(&Rfc3339)?);
                assert!(
                    Answer::read(&params, &bad, NOW).is_none(),
                    "{} accepts {bucket}",
                    form.id()
                );
            }
        }
        let mut other = good.clone();
        other["query_id"] = json!("kills_by_creature");
        assert!(Answer::read(&params, &other, NOW).is_none());
        // A frontier later than the answer itself is no evidence.
        let mut later = good;
        later["watermark"] = json!((NOW + Duration::hours(1)).format(&Rfc3339)?);
        assert_eq!(
            Answer::read(&params, &later, NOW).ok_or("later")?.watermark,
            None
        );
    }
    let unknown = json!({ "query_id": "kills_by_creature", "grain": "day" });
    assert!(Answer::read(&unknown, &json!({}), NOW).is_none());
    Ok(())
}
