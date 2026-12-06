use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn fixture(query: Analytics, valid: bool) -> Result<Value, Box<dyn std::error::Error>> {
    let suffix = if valid { "valid" } else { "invalid" };
    let path = format!(
        "{}/src/control/fixtures/admin-control-v1/vectors/phase-2/analytics.query.{}-{suffix}.json",
        env!("CARGO_MANIFEST_DIR"),
        query.id()
    );
    Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
}

fn fixture_time() -> OffsetDateTime {
    time::macros::datetime!(2026-11-05 12:00 UTC)
}

#[test]
fn adm3_named_economy_charts_match_pinned_fixtures() -> TestResult {
    use Unit::*;
    let expected = [
        (
            Analytics::GoldSupply,
            &[("gold", Gold, "9007199254740992")][..],
        ),
        (
            Analytics::GoldSourcesSinks,
            &[("minted_gold", Gold, "12"), ("burned_gold", Gold, "0")][..],
        ),
        (Analytics::ItemSupply, &[("quantity", Items, "32")][..]),
        (
            Analytics::MarketPrice,
            &[
                ("min_unit_price_gold", GoldPerItem, "3"),
                ("median_unit_price_gold", GoldPerItem, "4"),
                ("max_unit_price_gold", GoldPerItem, "5"),
            ][..],
        ),
        (
            Analytics::MarketVolume,
            &[
                ("gold_volume", Gold, "10"),
                ("quantity", Items, "3"),
                ("trade_count", Trades, "2"),
            ][..],
        ),
        (
            Analytics::NpcTrade,
            &[
                ("gold_paid_to_npc", Gold, "12"),
                ("gold_received_from_npc", Gold, "5"),
                ("items_bought_from_npc", Items, "2"),
                ("items_sold_to_npc", Items, "1"),
            ][..],
        ),
    ];
    assert!(queries().eq(expected.iter().map(|(query, _)| *query)));
    for (query, expected_series) in expected {
        let vector = fixture(query, true)?;
        let request = &vector["request"];
        let target = serde_json::from_value(request["target"].clone())?;
        let params = &request["params"];
        let now = fixture_time();
        let form = Submission {
            _csrf: String::new(),
            lang: "en".into(),
            query: query.id().into(),
            target: target_world(&target)?,
            range: "24h".into(),
            item_type_id: params["params"]["item_type_id"]
                .as_u64()
                .map(|id| id.to_string()),
            npc_type_id: params["params"]["npc_type_id"].as_str().map(str::to_owned),
            source: params["params"]["source"].as_str().map(str::to_owned),
        };
        let mut expected_request = params.clone();
        expected_request["from"] = json!("2026-11-04T12:00:00Z");
        assert_eq!(form.params(query, now)?, expected_request);
        let evidence = Evidence::from_receipt(query, &target, params, &vector["result"], now, now)?;
        let series = evidence.series.ok_or("expected chart")?;
        assert_eq!(series.len(), expected_series.len(), "{}", query.id());
        for (actual, &(metric, unit, amount)) in series.iter().zip(expected_series) {
            assert_eq!((actual.metric, actual.unit), (metric, unit));
            assert_eq!(actual.points.len(), 1);
            assert_eq!(actual.points[0].amount, amount);
            if query == Analytics::MarketVolume {
                // Gold, items and trades each use their own scale.
                assert_eq!(actual.points[0].share, 1.0);
            }
            assert!(actual.points[0].label.starts_with("2026-11-05T11:00:00Z"));
            for locale in ["en", "pl"] {
                assert!(!text(locale, actual.unit.key()).is_empty());
            }
        }
        let invalid = fixture(query, false)?;
        assert!(
            Evidence::from_receipt(query, &target, params, &invalid["result"], now, now).is_err()
        );
    }
    assert!((share("3", "5") - 0.6).abs() < f64::EPSILON);
    assert_eq!(share("0", "0"), 0.0);
    Ok(())
}

fn target_world(target: &Target) -> Result<String, Box<dyn std::error::Error>> {
    target
        .world_id
        .clone()
        .ok_or_else(|| "expected fixture world".into())
}

#[test]
fn adm3_named_economy_charts_reject_mismatched_query_and_show_watermark() -> TestResult {
    let query = Analytics::MarketPrice;
    let vector = fixture(query, true)?;
    let request = &vector["request"];
    let target = serde_json::from_value(request["target"].clone())?;
    let params = &request["params"];
    let valid = &vector["result"];
    let now = fixture_time();
    let evidence = Evidence::from_receipt(query, &target, params, valid, now, now)?;
    assert_eq!(evidence.watermark.as_deref(), Some("2026-11-05T12:00:00Z"));
    assert_eq!(evidence.completeness.as_deref(), Some(COMPLETE));
    assert!(evidence.series.is_some());
    assert!(
        Evidence::from_receipt(Analytics::GoldSupply, &target, params, valid, now, now).is_err()
    );

    let mut wrong_world = target.clone();
    wrong_world.world_id = Some("other-world".into());
    assert!(Evidence::from_receipt(query, &wrong_world, params, valid, now, now).is_err());
    let mut wrong_filter = valid.clone();
    wrong_filter["filters"]["params"]["item_type_id"] = json!(3032);
    assert!(Evidence::from_receipt(query, &target, params, &wrong_filter, now, now).is_err());

    let stale = Evidence::from_receipt(
        query,
        &target,
        params,
        valid,
        now,
        now + time::Duration::minutes(1),
    )?;
    assert_eq!(stale.watermark, evidence.watermark);
    assert!(stale.series.is_none());
    let mut changed = valid.clone();
    for completeness in ["PARTIAL", "UNKNOWN", "NO_KNOWN_GAP_BEST_EFFORT"] {
        changed["completeness"] = json!(completeness);
        let partial = Evidence::from_receipt(query, &target, params, &changed, now, now)?;
        assert_eq!(partial.completeness.as_deref(), Some(completeness));
        assert_eq!(partial.watermark, evidence.watermark);
        assert!(partial.series.is_none());
    }
    changed["completeness"] = json!(COMPLETE);
    for watermark in [Value::Null, json!("2026-11-05T12:00:01Z"), json!("invalid")] {
        changed["watermark"] = watermark;
        let missing = Evidence::from_receipt(query, &target, params, &changed, now, now)?;
        assert!(missing.watermark.is_none());
        assert!(missing.series.is_none());
    }
    let rendered = ChartPage {
        lang: "en",
        title: "Economy query charts".into(),
        nav: vec![],
        queries: vec![],
        query: query.id(),
        filters: query.filters(),
        price: true,
        targets: vec![],
        csrf: None,
        poll: None,
        state: "unavailable",
        evidence: stale,
    }
    .render()?;
    assert!(rendered.contains("<time datetime=\"2026-11-05T12:00:00Z\">"));
    assert!(rendered.contains(">Unavailable<"));
    assert!(rendered.contains("<dd>2026-11-05T11:00:00Z</dd>"));
    assert!(rendered.contains("<dd>3031</dd>"));
    assert!(!rendered.contains("<meter "));
    Ok(())
}

struct Grant(Permission);
impl Permissions for Grant {
    async fn check(&self, _: CheckContext, _: Operation) -> Result<(), Error> {
        Err(Error::Denied)
    }

    async fn check_report(&self, _: CheckContext, permission: Permission) -> Result<(), Error> {
        if permission == self.0 {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
}

#[tokio::test]
async fn adm3_named_economy_charts_require_analytics_role() -> TestResult {
    let pool =
        sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://unused@localhost/unused")?;
    let channel = StoredChannel::with_phase2_test_config(
        pool.clone(),
        crate::control::Phase2Allowlist::default(),
    );
    for permission in [Permission::GameAnalyticsRead, Permission::GameOpsRead] {
        let router = routes(Console {
            enabled: true,
            pool: pool.clone(),
            channel: channel.clone(),
            permissions: Grant(permission),
        })
        .layer(Extension(CheckContext {
            account: Uuid::now_v7(),
            require_staff_mfa: true,
            mfa_verified: true,
            session_proof: None,
        }));
        let response = router
            .oneshot(
                Request::builder()
                    .uri(format!("{PATH}?lang=en"))
                    .body(Body::empty())?,
            )
            .await?;
        if permission == Permission::GameAnalyticsRead {
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 128 * 1024).await?;
            let body = std::str::from_utf8(&body)?;
            assert!(body.contains(">Unavailable<"));
            assert!(!body.contains("<meter "));
            assert!(!body.contains("method=\"post\""));
        } else {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
    }
    Ok(())
}
