#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::super::EconomyPage;
use super::*;
use crate::analytics::{accepted_volume, store};

const MARKET: &[u8] = include_bytes!("../../tests/fixtures/admin_analytics/economy/market.json");
const CIRCULATION: &[u8] =
    include_bytes!("../../tests/fixtures/admin_analytics/economy/circulation.json");
const COMMIT: &[u8] =
    include_bytes!("../../tests/fixtures/admin_analytics/economy/commit-market.json");
const WATERMARK: &[u8] =
    include_bytes!("../../tests/fixtures/admin_analytics/economy/watermark-market.json");
const OBSERVED: u64 = 1_793_664_600;

#[tokio::test]
async fn adm3_analytics_volume_counts_accepted_envelopes_without_payloads() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/postgres")
        .unwrap();
    pool.close().await;
    let page: wire::Page = serde_json::from_slice(MARKET).unwrap();
    let wrong_policy = store::Store {
        pool,
        authority: page.source_authority,
        privacy: "changed-policy".into(),
        rate: 1200,
        max_staging_bytes: 268_435_456,
    };
    let wrong_authority = store::Store {
        authority: "other-game.example:world-authority".into(),
        privacy: page.privacy_policy_revision,
        ..wrong_policy.clone()
    };
    let mut totals = (0, 0);
    for (operation, raw) in [
        ("page", MARKET),
        ("commit", COMMIT),
        ("watermark", WATERMARK),
    ] {
        let message = wire::parse(operation, raw, OBSERVED).unwrap();
        for store in [&wrong_authority, &wrong_policy] {
            let rejected = store.ingest(message.clone(), raw, OBSERVED).await;
            assert!(matches!(rejected, Err(store::Error::Unavailable)));
            assert_eq!(accepted_volume(&rejected, raw.len()), None);
        }
        let (envelopes, bytes) = accepted_volume(&Ok("accepted"), raw.len()).unwrap();
        totals.0 += envelopes;
        totals.1 += bytes;
        assert_eq!(accepted_volume(&Ok("superseded"), raw.len()), None);
        assert_eq!(
            accepted_volume(&Err(store::Error::Conflict), raw.len()),
            None
        );
    }
    assert_eq!(totals, (3, MARKET.len() + COMMIT.len() + WATERMARK.len()));
}

#[tokio::test]
async fn adm3_economy_store_preserves_release_and_privacy_fences() {
    let accepted: wire::Watermark = serde_json::from_slice(WATERMARK).unwrap();
    let end = uint(&accepted.complete_through).unwrap();
    let cut = ReadCut {
        start: end - 86400,
        end,
        now: OBSERVED,
    };
    assert_eq!(release_state(end, end + 86400 - 1), (false, false));
    assert_eq!(release_state(end, end + 86400), (false, true));
    assert_eq!(release_state(end, end + 400 * 86400 - 1), (false, true));
    assert_eq!(release_state(end, end + 400 * 86400), (true, true));

    let policy = accepted.privacy_policy_revision;
    let evidence = WatermarkEvidence {
        observed: accepted.observed_at,
        cut: accepted.complete_through,
        active_epoch: accepted.analytics_epoch.clone(),
        epoch: accepted.analytics_epoch,
        privacy: policy.clone(),
        privacy_floor: policy.clone(),
        conflict: false,
    };
    let watermark = evidence
        .clone()
        .in_scope(&policy, cut.now)
        .unwrap()
        .unwrap();
    assert!(watermark.covers(cut, end, end));
    assert!(!watermark.covers(cut, end + 1, end));
    assert!(!watermark.covers(cut, end, end + 1));
    assert!(watermark.covers(
        ReadCut {
            now: cut.now + 120,
            ..cut
        },
        end,
        end
    ));
    let stale = ReadCut {
        now: cut.now + 121,
        ..cut
    };
    assert!(!watermark.covers(stale, end, end));
    assert!(
        evidence
            .clone()
            .in_scope(&policy, stale.now)
            .unwrap()
            .is_some()
    );
    assert!(
        evidence
            .clone()
            .in_scope(&policy, cut.now - 3)
            .unwrap()
            .is_none()
    );
    for invalid in [
        WatermarkEvidence {
            active_epoch: "2".into(),
            ..evidence.clone()
        },
        WatermarkEvidence {
            privacy_floor: "changed-policy".into(),
            ..evidence.clone()
        },
        WatermarkEvidence {
            privacy: "changed-policy".into(),
            ..evidence.clone()
        },
        WatermarkEvidence {
            conflict: true,
            ..evidence
        },
    ] {
        assert!(invalid.in_scope(&policy, cut.now).unwrap().is_none());
    }

    let world = Uuid::parse_str(&accepted.world_id).unwrap();
    let mut group = fixture_group("economy_market_daily", MARKET);
    group.age = 17;
    let audit = audit_metadata(Some(world), cut, &policy, &[group]);
    assert_eq!(audit["world"], world.to_string());
    assert_eq!(audit["privacy_policy_revision"], policy);
    assert_eq!(audit["sources"][0]["epoch"], "1");
    assert_eq!(audit["sources"][0]["revision"], "1");
    assert_eq!(audit["sources"][0]["age_seconds"], 17);
    assert_eq!(
        audit["sources"][0]["last_update"],
        timestamp(OBSERVED + 17).unwrap()
    );
    assert!(audit["sources"][0].get("cells").is_none());

    // A closed pool distinguishes a denied request from a read attempt.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/postgres")
        .unwrap();
    pool.close().await;
    let config = Config {
        present: true,
        authority: accepted.source_authority,
        privacy: policy,
        ..Config::default()
    };
    let store = EconomyReadStore::new(&pool, &config);
    for (scope, expected) in [
        (None, StatusCode::FORBIDDEN),
        (Some(false), StatusCode::FORBIDDEN),
        (Some(true), StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let mut request = Request::new(axum::body::Body::empty());
        if let Some(scope) = scope {
            request.extensions_mut().insert(PlatformAnalytics(scope));
        }
        let context = AuditContext {
            actor: None,
            request_id: Uuid::now_v7(),
        };
        let result = store
            .read(request, context, Some(world), cut.start, cut.end)
            .await;
        assert_eq!(result.err(), Some(expected));
    }
}

fn fixture_group(family: &str, raw: &[u8]) -> Group {
    let page: wire::Page = serde_json::from_slice(raw).unwrap();
    let mut group = Group {
        family: family.into(),
        source: "Game",
        columns: "",
        state: "available",
        unavailable_reason: None,
        epoch: page.analytics_epoch,
        revision: page.snapshot_revision,
        cut: utc(&page.source_observed_at),
        cut_at: timestamp(uint(&page.source_observed_at).unwrap()).unwrap(),
        age: 0,
        last_update: Some(timestamp(OBSERVED + 17).unwrap()),
        cells: Vec::new(),
    };
    group.cells = page
        .rows
        .into_iter()
        .map(|row| group.cell(row.key, row.state, row.values))
        .collect();
    group
}

#[test]
fn adm3_economy_chart_preserves_low_n_and_incomplete() -> Result<(), askama::Error> {
    let circulation = fixture_group("economy_circulation_daily", CIRCULATION);
    let market = fixture_group("economy_market_daily", MARKET);
    let mut store = Group {
        family: "economy_store_daily".into(),
        cells: Vec::new(),
        ..fixture_group("economy_market_daily", MARKET)
    };
    for (key, amount) in [
        ("spent_in_game/coin", "99999"),
        ("refund/coin", "13"),
        ("refund/gem", "70"),
    ] {
        store.cells.push(store.cell(
            key.into(),
            "visible".into(),
            vec!["1".into(), amount.into()],
        ));
    }
    let mut purchased = Group {
        family: "purchased — Platform wallet ledger (all worlds)".into(),
        source: "Platform",
        last_update: None,
        cells: Vec::new(),
        ..fixture_group("economy_market_daily", MARKET)
    };
    for (key, amount) in [
        ("paid/PLN/minor_units", "3000"),
        ("paid/USD/minor_units", "12"),
    ] {
        purchased.cells.push(purchased.cell(
            key.into(),
            "visible".into(),
            vec!["1".into(), amount.into()],
        ));
    }
    let stale = Group {
        state: "unavailable",
        unavailable_reason: Some(UnavailableReason::GameEvidence),
        cells: Vec::new(),
        ..fixture_group("economy_market_daily", MARKET)
    };
    let mut copy = crate::web::translations("en");
    if let Some(bundle) = &mut copy {
        bundle.set_use_isolating(false);
    }
    let html = EconomyPage {
        lang: "en",
        copy,
        world: String::new(),
        from: String::new(),
        to: String::new(),
        policy: String::new(),
        groups: vec![circulation, market, store, purchased, stale],
    }
    .render_with_charts()?;
    let charts = html.split_once("<details").unwrap().1;
    let row = |key: &str| {
        let (_, after) = charts.split_once(&format!("<dt>{key}</dt>")).unwrap();
        after.split_once("</dd>").unwrap().0
    };
    let low_n = row("oteryn:item.tibia.i3725");
    assert!(low_n.contains("low-n (below five)"));
    assert!(low_n.contains(r#"max="20600" value="4500""#));
    assert!(row("depot").contains("coverage not yet delivered by Game"));
    assert!(!row("depot").contains("<meter"));
    assert!(row("oteryn:item.tibia.i7618").contains(r#"value="0""#));
    assert!(row("refund/coin").contains(r#"max="99999" value="13""#));
    assert!(row("refund/gem").contains(r#"max="70" value="70""#));

    assert!(row("paid/PLN/minor_units").contains(r#"max="3000" value="3000""#));
    assert!(row("paid/USD/minor_units").contains(r#"max="12" value="12""#));

    let stale = charts.split_once(r#"data-state="unavailable""#).unwrap().1;
    assert!(stale.contains(&timestamp(OBSERVED + 17).unwrap()));
    assert!(!stale.contains("<meter"));
    assert!(charts.contains(&format!(
        r#"<time datetime="{}">"#,
        timestamp(OBSERVED).unwrap()
    )));
    Ok(())
}
