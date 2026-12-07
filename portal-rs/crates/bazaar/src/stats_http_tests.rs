#![allow(clippy::unwrap_used)]

use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;

async fn request(app: &Router, uri: &str, expected: StatusCode) -> String {
    let response = app
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), expected, "{uri}");
    if expected != StatusCode::NOT_FOUND {
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
    }
    String::from_utf8(
        to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

#[tokio::test]
async fn stats_routes_flag_off_missing_source_and_bad_inputs() {
    for (enabled, expected) in [(false, StatusCode::NOT_FOUND), (true, StatusCode::OK)] {
        let app = router(UnavailableStatsSource, StatsFlags { enabled });
        for suffix in ["", "/estimate", "/compare"] {
            let body = request(&app, &format!("/en/bazaar/stats{suffix}"), expected).await;
            if enabled {
                assert!(body.contains("Data unavailable"));
                assert!(body.contains("Last update"));
                assert!(body.contains("Unknown"));
                assert!(!body.contains("<time"));
            }
        }
    }
    let app = router(UnavailableStatsSource, StatsFlags { enabled: true });
    let id = Uuid::now_v7();
    for uri in [
        "/pl/bazaar/stats?world=invalid".to_owned(),
        format!("/pl/bazaar/stats?world={id}&definition=sword&revision=1&attributes=ż"),
        "/pl/bazaar/stats/estimate?listing=00000000-0000-0000-0000-000000000000".to_owned(),
        format!("/pl/bazaar/stats/compare?left={id}&right={id}"),
        format!("/pl/bazaar/stats/compare?left={id}"),
    ] {
        let body = request(&app, &uri, StatusCode::BAD_REQUEST).await;
        assert!(body.contains("Sprawdź dane raportu"));
    }
    request(&app, "/fr/bazaar/stats", StatusCode::NOT_FOUND).await;
}

struct Source(StatsProjection);
impl StatsSource for Source {
    async fn read(&self) -> Result<Option<StatsProjection>, Error> {
        Ok(Some(self.0.clone()))
    }
}

#[tokio::test]
async fn stats_routes_render_authorized_results_and_empty_cohorts() {
    let cut = OffsetDateTime::now_utc() - Duration::minutes(1);
    let [world, left, right] = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
    let item = StatsAsset::Item {
        definition: "sword".into(),
        revision: "v1".into(),
        attributes_hash: [1; 32],
    };
    let character = StatsAsset::Character {
        vocation: 3,
        level: 100,
    };
    let mut observations = Vec::new();
    for price in 100..106 {
        for asset in [&item, &character] {
            observations.push(StatsObservation {
                world,
                asset: asset.clone(),
                listing: Uuid::now_v7(),
                currency: Currency::Gold,
                closed_at: cut - Duration::days(1),
                auction: true,
                outcome: StatsOutcome::Completed {
                    unit_price: price,
                    quantity: 1,
                },
            });
        }
    }
    let projection = StatsProjection {
        observed_at: cut,
        valid_until: cut + Duration::hours(1),
        observations,
        characters: vec![
            StatsCharacter {
                listing: left,
                world,
                vocation: 3,
                level: 100,
                skills: Some(BTreeMap::from([(StatsSkill::Sword, 70)])),
            },
            StatsCharacter {
                listing: right,
                world,
                vocation: 3,
                level: 108,
                skills: Some(BTreeMap::from([(StatsSkill::Sword, 73)])),
            },
        ],
    };
    let expected_cut = cut.format(&Rfc3339).unwrap();
    let app = router(Source(projection.clone()), StatsFlags { enabled: true });
    for (uri, expected) in [
        (
            format!(
                "/en/bazaar/stats?world={world}&definition=sword&revision=v1&attributes={}",
                "01".repeat(32)
            ),
            "Daily price history (UTC)",
        ),
        (format!("/pl/bazaar/stats?world={world}"), "Profesja 3"),
        (
            format!("/en/bazaar/stats/estimate?listing={left}"),
            "Estimated value",
        ),
        (
            format!("/en/bazaar/stats/compare?left={left}&right={right}"),
            "Sword fighting</dt><dd>3",
        ),
    ] {
        let body = request(&app, &uri, StatusCode::OK).await;
        assert!(body.contains(expected), "{uri}");
        assert!(
            body.contains(&format!("datetime=\"{expected_cut}\"")),
            "{uri}"
        );
        if uri.starts_with("/pl/") {
            assert!(body.contains("102,5 złoto"));
        } else if !uri.contains("/compare?") {
            assert!(body.contains("102.5 gold"));
        } else {
            assert!(body.contains("Level difference (second minus first)</dt><dd>8"));
        }
    }

    let empty = StatsProjection {
        observations: vec![],
        characters: vec![],
        ..projection
    };
    let app = router(Source(empty), StatsFlags { enabled: true });
    for uri in [
        format!("/en/bazaar/stats?world={world}"),
        format!("/en/bazaar/stats/estimate?listing={left}"),
        format!("/en/bazaar/stats/compare?left={left}&right={right}"),
    ] {
        let body = request(&app, &uri, StatusCode::OK).await;
        assert!(body.contains("Data unavailable"));
        assert!(body.contains(&format!("datetime=\"{expected_cut}\"")));
        assert!(!body.contains("<dt>"));
    }
}
