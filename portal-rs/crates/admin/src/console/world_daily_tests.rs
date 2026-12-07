#![allow(clippy::unwrap_used, clippy::panic)]

use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

const WORLD: &str = "01934f10-7c02-7001-805b-3b1122334401";
const OTHER_WORLD: &str = "01934f10-7c02-7001-805b-3b1122334402";
const OBSERVED: i64 = 1_790_003_610;
const COMPLETE_THROUGH: i64 = 1_790_003_620;

fn config() -> Config {
    Config {
        public_enabled: true,
        source_authority: "oteryn:game:primary".to_owned(),
        worlds: [WORLD.parse().unwrap()].into(),
    }
}

fn committed_fixture(resolve_raid: bool) -> Result<DailyView, Error> {
    committed_fixture_with_watermark(resolve_raid, OBSERVED, OBSERVED)
}

fn committed_fixture_with_watermark(
    resolve_raid: bool,
    complete_through: i64,
    watermark_observed: i64,
) -> Result<DailyView, Error> {
    let golden = include_str!(
        "../../../../../docs/contracts/OTERYN_V2_WORLD_DAILY_FAMILY_CONTRACT_PROPOSAL.md"
    )
    .lines()
    .find(|line| line.starts_with("{\"contract_version\":2,\"operation\":\"PublishWorldDailyV2\""))
    .unwrap();
    let schema::Publication::Snapshot(snapshot) =
        schema::decode(golden.as_bytes(), false, OBSERVED)?
    else {
        panic!("expected a world daily snapshot");
    };
    assert_eq!(snapshot.world_id, WORLD);
    assert_eq!(schema::seconds(&snapshot.source_observed_at)?, OBSERVED);
    let mut names = [
        ("Creature", "rat", "Rat"),
        ("Creature", "ferumbras", "Ferumbras"),
        ("Creature", "dragon", "Dragon"),
        ("Creature", "orshabaal", "Orshabaal"),
        ("Raid", "raid:orc_camp", "Orc Camp"),
        ("Raid", "raid:badger", "Badger"),
    ]
    .map(|(kind, key, name)| ((kind.to_owned(), key.to_owned()), name.to_owned()))
    .into_iter()
    .collect::<std::collections::BTreeMap<_, _>>();
    if !resolve_raid {
        names.remove(&("Raid".to_owned(), "raid:orc_camp".to_owned()));
    }
    view::resolve_daily(
        &snapshot.daily[0],
        &names,
        "Fixture World".to_owned(),
        complete_through,
        watermark_observed,
        OBSERVED,
    )
}

async fn body(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 32_768)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

#[tokio::test]
async fn adm3_world_daily_renders_committed_raid_and_boost_fixture() {
    let daily = committed_fixture(true).unwrap();
    for (lang, unknown, history) in [
        ("en", "Unknown time", "Boost history"),
        ("pl", "Nieznany czas", "Historia wzmocnień"),
    ] {
        let config = config();
        let response = render(
            lang,
            &config,
            config.selection(None),
            Ok(Availability::qualify(daily.clone(), OBSERVED)),
            vec![],
        )
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[axum::http::header::CACHE_CONTROL],
            "no-store"
        );
        let html = body(response).await;
        for value in [
            "<dd>Rat</dd>",
            "<dd>Ferumbras</dd>",
            history,
            "Dragon",
            "Orshabaal",
        ] {
            assert!(html.contains(value), "missing {value}");
        }
        let (_, raids) = html.split_once("<strong>Orc Camp</strong>").unwrap();
        let (unknown_raid, known_raid) = raids.split_once("<strong>Badger</strong>").unwrap();
        assert!(unknown_raid.contains(&format!("<dd>{unknown}</dd>")));
        assert!(known_raid.contains(&format!("<dd>{}</dd>", timestamp(OBSERVED - 10).unwrap())));
        assert!(!known_raid.contains(unknown));
    }
}

#[tokio::test]
async fn adm3_world_daily_refuses_stale_or_unqualified_content() {
    let config = config();
    let current = committed_fixture(true).unwrap();
    let fixture = include_str!(
        "../../../../../docs/contracts/OTERYN_V2_WORLD_DAILY_FAMILY_CONTRACT_PROPOSAL.md"
    );
    let watermark = fixture
        .lines()
        .find(|line| {
            line.contains(
                r#""family":"world_daily","projection_epoch":"2","complete_through":"1790003620""#,
            )
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(watermark).unwrap()["complete_through"],
        COMPLETE_THROUGH.to_string()
    );
    let daily =
        committed_fixture_with_watermark(true, COMPLETE_THROUGH, COMPLETE_THROUGH + 3).unwrap();
    for (outcome, last_update) in [
        (
            Ok(Availability::qualify(daily, COMPLETE_THROUGH + 30)),
            true,
        ),
        (Ok(Availability::qualify(current, OBSERVED - 2)), false),
        (
            committed_fixture(false).map(|view| Availability::qualify(view, OBSERVED)),
            false,
        ),
        (Err(Error::Unavailable), false),
    ] {
        let response = render("en", &config, config.selection(None), outcome, vec![]).unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let html = body(response).await;
        assert!(html.contains("World daily data is unavailable."));
        assert_eq!(html.contains("Last update"), last_update);
        assert_eq!(
            html.contains(&timestamp(COMPLETE_THROUGH).unwrap()),
            last_update
        );
        assert!(!html.contains(&timestamp(OBSERVED).unwrap()));
        for value in [
            "Fixture World",
            "Ferumbras",
            "Orshabaal",
            "Orc Camp",
            "Badger",
        ] {
            assert!(!html.contains(value), "disclosed {value}");
        }
    }
}

#[derive(Clone, Copy)]
struct Role(Operation);

impl Permissions for Role {
    async fn check(
        &self,
        _: CheckContext,
        operation: Operation,
    ) -> Result<(), super::super::Error> {
        if self.0 == operation {
            Ok(())
        } else {
            Err(super::super::Error::Denied)
        }
    }
}

#[tokio::test]
async fn adm3_world_daily_denies_wrong_role_and_changed_scope() {
    let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
    let old_world = WORLD.parse().unwrap();
    assert_eq!(config().selection(Some(old_world)), Some(old_world));
    for (operation, removed, expected) in [
        (Operation::Nodes, false, StatusCode::FORBIDDEN),
        (Operation::Worlds, true, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let mut config = config();
        if removed {
            config.worlds = [OTHER_WORLD.parse().unwrap()].into();
            assert_eq!(config.selection(Some(old_world)), None);
        }
        let app = router(
            true,
            Daily {
                pool: pool.clone(),
                permissions: Role(operation),
                config,
            },
        )
        .layer(Extension(CheckContext::new(Uuid::now_v7())));
        let response = app
            .oneshot(
                Request::get(format!("{PATH}?lang=en&world={WORLD}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        let html = body(response).await;
        assert!(!html.contains("Last update"));
        assert!(!html.contains("Current boost"));
    }
}
