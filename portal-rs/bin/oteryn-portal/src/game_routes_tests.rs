//! Composition tests: each mounted router answers through the internal-listener
//! adapter only for its own identity, and is unavailable with its flag off.
//! Guard tests use an unreachable pool. The restore round trip uses PostgreSQL
//! to verify transactional state alongside the mounted responses.
use super::*;
use axum::{
    http::{StatusCode, header},
    routing::post,
};
use oteryn_internal_api::guard::VerifiedClient;
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const AUTHORITY: &str = "oteryn:character-authority:primary";
const COMMAND_A: &str = "char-authority-a.oteryn.internal";
const COMMAND_B: &str = "char-authority-b.oteryn.internal";
const RESTORE: &str = "restore.oteryn.internal";
const SERVICES: &str = "character-services.oteryn.internal";
const BOOTSTRAP: &str = "bootstrap.oteryn.internal";
const PREMIUM: &str = "premium.oteryn.internal";
const LOYALTY: &str = "loyalty.oteryn.internal";
const PROFILE_B_AUTHORITY: &str = "profile-b-authority.oteryn.internal";
const PROFILE_B_CHANGES: &str = "profile-b-changes.oteryn.internal";
const STORE: &str = "store.oteryn.internal";
const PUBLIC: &str = "public.oteryn.internal";
const LCFA: &str = "lcfa.oteryn.internal";
const STRANGER: &str = "stranger.oteryn.internal";
const JOURNAL_ITEMS: &str = "journal-items.oteryn.internal";
const JOURNAL_PROGRESS: &str = "journal-progress.oteryn.internal";
const JOURNAL_ITEMS_PATHS: [&str; 2] = [
    "/internal/v1/playerdata/journal/records",
    "/internal/v1/playerdata/journal/cursor",
];
const JOURNAL_PROGRESS_PATHS: [&str; 2] = [
    "/internal/v1/playerdata/progress/record",
    "/internal/v1/playerdata/progress/watermark",
];

const COMMAND_PATHS: [&str; 6] = [
    "/internal/v1/game-auth/character-commands/pending",
    "/internal/v1/game-auth/character-commands/read",
    "/internal/v1/game-auth/character-commands/receipt",
    "/internal/v2/game-auth/character-commands/pending",
    "/internal/v2/game-auth/character-commands/read",
    "/internal/v2/game-auth/character-commands/receipt",
];
const RESTORE_PATH: &str = "/internal/v1/game-auth/game-restore/notice";
const SERVICES_PATHS: [&str; 2] = [
    "/internal/v2/game-auth/character-services/state",
    "/internal/v2/game-auth/character-services/watermark",
];
const BOOTSTRAP_PATH: &str = "/internal/v1/game-auth/character-bootstrap-intents/read";
const PREMIUM_PATH: &str = "/internal/v1/products-entitlements/premium-snapshots/read";
const LOYALTY_PATH: &str = "/internal/v1/products-entitlements/loyalty-snapshots/read";
const PROFILE_B_AUTHORITY_PATH: &str =
    "/internal/v1/products-entitlements/profile-b/authority/read";
const PROFILE_B_CHANGES_PATH: &str = "/internal/v1/products-entitlements/profile-b/changes/read";
const STORE_PATHS: [&str; 4] = [
    "/internal/v1/products-entitlements/store/operations/pending",
    "/internal/v1/products-entitlements/store/operations/read",
    "/internal/v1/products-entitlements/store/operations/receipt",
    "/internal/v1/products-entitlements/store/operations/reconcile",
];
const PURCHASE_PATHS: [&str; 3] = [
    "/internal/v1/products-entitlements/store/balance/read",
    "/internal/v1/products-entitlements/store/history/read",
    "/internal/v1/products-entitlements/store/purchases",
];
const LCFA_PATH: &str = "/internal/v1/game-auth/native-account-characters";
const STATS_WATERMARK: &str = r#"{"family":"world_daily_kills"}"#;

/// Every flag on, each surface with its own identity, in a qualified environment.
fn enabled() -> Values {
    [
        ("OTERYN_ENV", "testing"),
        ("APP_ENV", "testing"),
        ("PORTAL_CHARACTER_COMMANDS_ENABLED", "true"),
        ("PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY", AUTHORITY),
        (
            CHARACTER_COMMAND_IDENTITIES,
            r#"{"char-authority-a.oteryn.internal":[],"char-authority-b.oteryn.internal":[]}"#,
        ),
        ("PORTAL_CHARACTER_SERVICES_EXCHANGE_ENABLED", "true"),
        ("PORTAL_CHARACTER_SERVICES_PROJECTION_ENABLED", "true"),
        (
            "PORTAL_CHARACTER_SERVICES_PROJECTION_AUTHORITY",
            "oteryn:game:primary",
        ),
        ("PORTAL_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS", "1"),
        ("PORTAL_CHARACTER_SERVICES_FRESHNESS_SECONDS", "30"),
        (SERVICES_IDENTITY, SERVICES),
        ("PORTAL_GAME_RESTORE_NOTICE_ENABLED", "true"),
        ("PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY", AUTHORITY),
        (RESTORE_IDENTITY, RESTORE),
        ("GAME_AUTH_CHARACTER_BOOTSTRAP_INTENT_ENABLED", "true"),
        (BOOTSTRAP_IDENTITY, BOOTSTRAP),
        (
            "PLATFORM_BUILD_REVISION",
            "0123456789abcdef0123456789abcdef01234567",
        ),
        ("PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED", "true"),
        (PREMIUM_IDENTITY, PREMIUM),
        ("PRODUCTS_ENTITLEMENTS_LOYALTY_SNAPSHOT_ENABLED", "true"),
        (LOYALTY_IDENTITY, LOYALTY),
        ("PRODUCTS_ENTITLEMENTS_PROFILE_B_AUTHORITY_ENABLED", "true"),
        (profile_b::http::AUTHORITY_IDENTITY, PROFILE_B_AUTHORITY),
        ("PRODUCTS_ENTITLEMENTS_PROFILE_B_CHANGES_ENABLED", "true"),
        (profile_b::http::CHANGES_IDENTITY, PROFILE_B_CHANGES),
        ("PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED", "true"),
        (
            "PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY",
            "oteryn:game:primary",
        ),
        (STORE_IDENTITY, STORE),
        ("PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED", "true"),
        ("PORTAL_PUBLIC_PROJECTIONS_ENABLED", "true"),
        ("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY", "oteryn:game:primary"),
        ("PORTAL_STATS_ONLINE_INTERVALS_ENABLED", "true"),
        ("PORTAL_STATS_WORLD_TOTALS_ENABLED", "true"),
        ("PORTAL_G4_SKILLS_INGEST_ENABLED", "true"),
        ("PORTAL_G4_ACHIEVEMENTS_INGEST_ENABLED", "true"),
        ("PORTAL_G4_EQUIPMENT_INGEST_ENABLED", "true"),
        ("PORTAL_G4_OUTFIT_INGEST_ENABLED", "true"),
        (PUBLIC_IDENTITY, PUBLIC),
        ("PORTAL_LCFA_INTERNAL_IDENTITY", LCFA),
        ("PORTAL_PLAYERDATA_G10_INGEST_ENABLED", "true"),
        (
            "PORTAL_PLAYERDATA_G10_SOURCE_AUTHORITY",
            "OTERYN_GAME_JOURNAL",
        ),
        ("PORTAL_PLAYERDATA_JOURNAL_ITEMS_SAN", JOURNAL_ITEMS),
        ("PORTAL_PLAYERDATA_PROGRESS_INGEST_ENABLED", "true"),
        (
            "PORTAL_PLAYERDATA_PROGRESS_SOURCE_AUTHORITY",
            "oteryn:journal:primary",
        ),
        ("PORTAL_PLAYERDATA_JOURNAL_PROGRESS_SAN", JOURNAL_PROGRESS),
        ("PORTAL_PLAYERDATA_JOURNAL_FAMILIES", "BANK,ITEMS,stamina"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

fn pool() -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(300))
        .connect_lazy("postgres://game-routes@127.0.0.1:1/game_routes")
}

/// The internal listener's composition: these routes on top of a stand-in for
/// the community watermark dispatcher already merged on the same router.
async fn app(values: &Values) -> Result<Router, Box<dyn std::error::Error>> {
    let community = Router::new().route(
        oteryn_community::v2_watermark::PATH,
        post(|| async { "community" }),
    );
    let app = Routes::configured(pool()?, values, environment(values))
        .await
        .mount(community);
    let lcfa = crate::game_login::lcfa_router(
        pool()?,
        values.get("PORTAL_LCFA_INTERNAL_IDENTITY").cloned(),
        oteryn_characters::lcfa::Settings {
            enabled: true,
            environment: oteryn_core::Environment::Testing,
            source_authority: AUTHORITY.into(),
            ..Default::default()
        },
    )?;
    Ok(match lcfa {
        Some(lcfa) => app.merge(lcfa),
        None => app,
    })
}

/// One request through the internal listener adapter with a verified SAN.
async fn call(
    app: &Router,
    san: &str,
    path: &str,
    body: &str,
) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
    let client = VerifiedClient::from_verified_tls13_http11(Identity::san(san)?);
    let scoped =
        crate::internal_tls::scoped(app.clone(), Some(client), None, "127.0.0.1:9".parse()?);
    let request = axum::http::Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))?;
    let response = scoped.oneshot(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4096).await?;
    Ok((status, String::from_utf8(bytes.to_vec())?))
}

async fn status(
    app: &Router,
    san: &str,
    path: &str,
) -> Result<StatusCode, Box<dyn std::error::Error>> {
    let body = if path == oteryn_community::v2_watermark::PATH {
        STATS_WATERMARK
    } else {
        "not json"
    };
    Ok(call(app, san, path, body).await?.0)
}

type Surface = (
    &'static str,
    &'static str,
    &'static [&'static str],
    StatusCode,
);

/// Route, its own identity, the flags that turn it off and the status a
/// request with the right identity gets once past the identity check. The v1
/// command exchange also opens while the restore notice is enabled, so both
/// flags close it.
fn surfaces() -> Vec<Surface> {
    let mut surfaces: Vec<Surface> = Vec::new();
    for path in &COMMAND_PATHS[..3] {
        surfaces.push((
            *path,
            COMMAND_A,
            &[
                "PORTAL_CHARACTER_COMMANDS_ENABLED",
                "PORTAL_GAME_RESTORE_NOTICE_ENABLED",
            ],
            StatusCode::BAD_REQUEST,
        ));
    }
    for path in &COMMAND_PATHS[3..] {
        surfaces.push((
            *path,
            COMMAND_B,
            &["PORTAL_CHARACTER_SERVICES_EXCHANGE_ENABLED"],
            StatusCode::BAD_REQUEST,
        ));
    }
    surfaces.push((
        RESTORE_PATH,
        RESTORE,
        &["PORTAL_GAME_RESTORE_NOTICE_ENABLED"],
        StatusCode::BAD_REQUEST,
    ));
    for path in SERVICES_PATHS {
        surfaces.push((
            path,
            SERVICES,
            &["PORTAL_CHARACTER_SERVICES_PROJECTION_ENABLED"],
            StatusCode::BAD_REQUEST,
        ));
    }
    surfaces.push((
        BOOTSTRAP_PATH,
        BOOTSTRAP,
        &["GAME_AUTH_CHARACTER_BOOTSTRAP_INTENT_ENABLED"],
        StatusCode::BAD_REQUEST,
    ));
    surfaces.push((
        PREMIUM_PATH,
        PREMIUM,
        &["PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED"],
        StatusCode::BAD_REQUEST,
    ));
    surfaces.push((
        LOYALTY_PATH,
        LOYALTY,
        &["PRODUCTS_ENTITLEMENTS_LOYALTY_SNAPSHOT_ENABLED"],
        StatusCode::BAD_REQUEST,
    ));
    surfaces.push((
        PROFILE_B_AUTHORITY_PATH,
        PROFILE_B_AUTHORITY,
        &["PRODUCTS_ENTITLEMENTS_PROFILE_B_AUTHORITY_ENABLED"],
        StatusCode::BAD_REQUEST,
    ));
    surfaces.push((
        PROFILE_B_CHANGES_PATH,
        PROFILE_B_CHANGES,
        &["PRODUCTS_ENTITLEMENTS_PROFILE_B_CHANGES_ENABLED"],
        StatusCode::BAD_REQUEST,
    ));
    for path in STORE_PATHS {
        // Past the identity check the Store budget needs the database, absent here.
        surfaces.push((
            path,
            STORE,
            &["PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED"],
            StatusCode::SERVICE_UNAVAILABLE,
        ));
    }
    for path in PURCHASE_PATHS {
        // Purchases share the Store identity (wire contract §4.1) and budget.
        surfaces.push((
            path,
            STORE,
            &["PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED"],
            StatusCode::SERVICE_UNAVAILABLE,
        ));
    }
    for path in [
        ONLINE_SESSION_PATH,
        WORLD_DAILY_KILLS_PATH,
        oteryn_community::v2_watermark::PATH,
    ] {
        surfaces.push((
            path,
            PUBLIC,
            &["PORTAL_PUBLIC_PROJECTIONS_ENABLED"],
            StatusCode::BAD_REQUEST,
        ));
    }
    for path in JOURNAL_ITEMS_PATHS {
        surfaces.push((
            path,
            JOURNAL_ITEMS,
            &["PORTAL_PLAYERDATA_G10_INGEST_ENABLED"],
            StatusCode::BAD_REQUEST,
        ));
    }
    for path in JOURNAL_PROGRESS_PATHS {
        surfaces.push((
            path,
            JOURNAL_PROGRESS,
            &["PORTAL_PLAYERDATA_PROGRESS_INGEST_ENABLED"],
            StatusCode::BAD_REQUEST,
        ));
    }
    surfaces
}

#[tokio::test]
async fn each_route_answers_its_identity_refuses_others_and_is_off_without_its_flag() -> TestResult
{
    let app = app(&enabled()).await?;
    for (path, identity, flags, reached) in surfaces() {
        assert_eq!(
            status(&app, identity, path).await?,
            reached,
            "{path} own identity"
        );
        assert_eq!(
            status(&app, STRANGER, path).await?,
            StatusCode::UNAUTHORIZED,
            "{path} unknown identity"
        );
        let mut off = enabled();
        for flag in flags {
            off.remove(*flag);
        }
        let off = app_without_lcfa(&off).await?;
        assert_eq!(
            status(&off, identity, path).await?,
            StatusCode::SERVICE_UNAVAILABLE,
            "{path} with {flags:?} unset"
        );
    }
    Ok(())
}

async fn app_without_lcfa(values: &Values) -> Result<Router, Box<dyn std::error::Error>> {
    let community = Router::new().route(
        oteryn_community::v2_watermark::PATH,
        post(|| async { "community" }),
    );
    Ok(Routes::configured(pool()?, values, environment(values))
        .await
        .mount(community))
}

#[tokio::test]
async fn defaults_leave_every_route_unavailable() -> TestResult {
    let app = app_without_lcfa(&Values::new()).await?;
    for (path, identity, _, _) in surfaces() {
        assert_eq!(
            status(&app, identity, path).await?,
            StatusCode::SERVICE_UNAVAILABLE,
            "{path}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn character_command_identities_reach_only_the_command_routes() -> TestResult {
    let app = app(&enabled()).await?;
    for identity in [COMMAND_A, COMMAND_B] {
        for path in COMMAND_PATHS {
            assert_eq!(
                status(&app, identity, path).await?,
                StatusCode::BAD_REQUEST,
                "{path}"
            );
        }
        let mut others: Vec<&str> = surfaces()
            .into_iter()
            .map(|(path, ..)| path)
            .filter(|path| !COMMAND_PATHS.contains(path))
            .collect();
        others.push(LCFA_PATH);
        for path in others {
            assert_eq!(
                status(&app, identity, path).await?,
                StatusCode::UNAUTHORIZED,
                "{identity} on {path}"
            );
        }
    }
    // And no other purpose reaches the command routes.
    for identity in [
        RESTORE, SERVICES, BOOTSTRAP, PREMIUM, LOYALTY, STORE, PUBLIC, LCFA,
    ] {
        for path in COMMAND_PATHS {
            assert_eq!(
                status(&app, identity, path).await?,
                StatusCode::UNAUTHORIZED,
                "{identity} on {path}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn reused_or_malformed_identities_keep_every_route_unavailable() -> TestResult {
    let mut cases = Vec::new();
    // A Character Authority host reused by another purpose, here or elsewhere.
    for key in [
        PREMIUM_IDENTITY,
        "PORTAL_LCFA_INTERNAL_IDENTITY",
        "PORTAL_SANCTION_EXPORT_IDENTITY",
    ] {
        let mut values = enabled();
        values.insert(key.into(), COMMAND_A.into());
        cases.push(values);
    }
    // The two Profile-B groups have separate identities (owner decision P8).
    let mut values = enabled();
    values.insert(
        profile_b::http::CHANGES_IDENTITY.into(),
        PROFILE_B_AUTHORITY.into(),
    );
    cases.push(values);
    for raw in [
        r#"["char-authority-a.oteryn.internal"]"#,
        r#"{"char-authority-a.oteryn.internal":true}"#,
        r#"{"Char-Authority-A.oteryn.internal":[]}"#,
        r#"{"char-authority-a.oteryn.internal":[],"char-authority-a.oteryn.internal":[]}"#,
        "not json",
    ] {
        let mut values = enabled();
        values.insert(CHARACTER_COMMAND_IDENTITIES.into(), raw.into());
        cases.push(values);
    }
    for values in cases {
        assert!(bindings(&values).is_err());
        let app = app_without_lcfa(&values).await?;
        for (path, identity, _, _) in surfaces() {
            assert_eq!(
                status(&app, identity, path).await?,
                StatusCode::SERVICE_UNAVAILABLE,
                "{path}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn character_commands_stay_off_outside_testing_and_preproduction() -> TestResult {
    let mut values = enabled();
    values.insert("OTERYN_ENV".into(), "production".into());
    let app = app_without_lcfa(&values).await?;
    for path in COMMAND_PATHS.iter().chain(&SERVICES_PATHS) {
        assert_eq!(
            status(&app, COMMAND_A, path).await?,
            StatusCode::SERVICE_UNAVAILABLE,
            "{path}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn v2_watermark_reaches_stats_only_for_its_families() -> TestResult {
    let app = app_without_lcfa(&enabled()).await?;
    let path = oteryn_community::v2_watermark::PATH;
    for family in ["character_online_sessions", "world_daily_kills"] {
        let body = format!(r#"{{"family":"{family}"}}"#);
        let (code, _) = call(&app, PUBLIC, path, &body).await?;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{family}");
        let (code, _) = call(&app, STRANGER, path, &body).await?;
        assert_eq!(code, StatusCode::UNAUTHORIZED, "{family}");
    }
    for body in [
        r#"{"family":"guild"}"#,
        r#"{"family":"world_daily"}"#,
        "{}",
        "not json",
    ] {
        assert_eq!(
            call(&app, PUBLIC, path, body).await?,
            (StatusCode::OK, "community".to_owned()),
            "{body}"
        );
    }
    Ok(())
}

/// G-4: the character family routes and their watermarks answer only the
/// public projection identity, and only with their flags on.
#[tokio::test]
async fn g4_character_families_bind_the_public_identity_and_flags() -> TestResult {
    let path = oteryn_community::v2_watermark::PATH;
    let app = app_without_lcfa(&enabled()).await?;
    for family in families::Family::ALL {
        let route = format!("/internal/v2/game-public/{}", family.path());
        assert_eq!(
            call(&app, PUBLIC, &route, "not json").await?.0,
            StatusCode::BAD_REQUEST,
            "{route}"
        );
        assert_eq!(
            call(&app, STRANGER, &route, "not json").await?.0,
            StatusCode::UNAUTHORIZED,
            "{route}"
        );
        assert_eq!(
            call(&app, STORE, &route, "not json").await?.0,
            StatusCode::UNAUTHORIZED,
            "{route}"
        );
        let body = format!(r#"{{"family":"{}"}}"#, family.name());
        assert_eq!(
            call(&app, PUBLIC, path, &body).await?.0,
            StatusCode::BAD_REQUEST,
            "{body}"
        );
        assert_eq!(
            call(&app, STRANGER, path, &body).await?.0,
            StatusCode::UNAUTHORIZED,
            "{body}"
        );
    }
    for (flag, family) in [
        ("PORTAL_G4_SKILLS_INGEST_ENABLED", families::Family::Skills),
        (
            "PORTAL_G4_ACHIEVEMENTS_INGEST_ENABLED",
            families::Family::Achievements,
        ),
        (
            "PORTAL_G4_EQUIPMENT_INGEST_ENABLED",
            families::Family::Equipment,
        ),
        ("PORTAL_G4_OUTFIT_INGEST_ENABLED", families::Family::Outfit),
    ] {
        let mut values = enabled();
        values.remove(flag);
        let app = app_without_lcfa(&values).await?;
        let route = format!("/internal/v2/game-public/{}", family.path());
        assert_eq!(
            call(&app, PUBLIC, &route, "not json").await?.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "{flag}"
        );
    }
    for (key, value) in [
        ("APP_ENV", Some("production")),
        ("PORTAL_PUBLIC_PROJECTIONS_ENABLED", None),
    ] {
        let mut values = enabled();
        match value {
            Some(value) => values.insert(key.into(), value.into()),
            None => values.remove(key),
        };
        let app = app_without_lcfa(&values).await?;
        for family in families::Family::ALL {
            let route = format!("/internal/v2/game-public/{}", family.path());
            assert_eq!(
                call(&app, PUBLIC, &route, "not json").await?.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "{key}"
            );
            let body = format!(r#"{{"family":"{}"}}"#, family.name());
            assert_eq!(
                call(&app, PUBLIC, path, &body).await?.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "{key}"
            );
        }
    }
    Ok(())
}

/// T72: each journal purpose answers only its own identity and source, stays
/// off outside testing/preproduction and without its source authority, and
/// with no ownership adapter a valid contract record is 503, never accepted.
#[tokio::test]
async fn journal_ingest_binds_its_purpose_source_and_environment() -> TestResult {
    let app = app_without_lcfa(&enabled()).await?;
    for (own, other, paths, source) in [
        (
            JOURNAL_ITEMS,
            JOURNAL_PROGRESS,
            JOURNAL_ITEMS_PATHS,
            "OTERYN_GAME_JOURNAL",
        ),
        (
            JOURNAL_PROGRESS,
            JOURNAL_ITEMS,
            JOURNAL_PROGRESS_PATHS,
            "oteryn:journal:primary",
        ),
    ] {
        for path in paths {
            let named = format!(r#"{{"source_authority":"{source}"}}"#);
            assert_eq!(
                call(&app, own, path, &named).await?.0,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                call(&app, own, path, r#"{"source_authority":"oteryn:other"}"#).await?,
                (StatusCode::UNAUTHORIZED, String::new()),
                "{path}"
            );
            assert_eq!(
                call(&app, other, path, &named).await?.0,
                StatusCode::UNAUTHORIZED,
                "{other} on {path}"
            );
        }
    }
    let bank = concat!(
        r#"{"contract_version":1,"operation":"PublishGameJournalRecordV1","source_authority":"OTERYN_GAME_JOURNAL","#,
        r#""account_id":"019a0000-0000-7000-8000-000000000001","world_id":"019a0000-0000-7000-8000-000000000002","#,
        r#""character_id":null,"character_revision":null,"from_projection_revision":null,"to_projection_revision":null,"#,
        r#""projection_epoch":null,"family":"BANK","recovery_generation":"1","source_revision":"1","#,
        r#""record_id":"019a0000-0000-7000-8000-000000000007","occurred_at":"1793836800","coverage_start_at":"1793836800","#,
        r#""kind":"BANK_ENTRY","payload":{"operation_occurrence_id":"019a0000-0000-7000-8000-000000000008","#,
        r#""event_id":"019a0000-0000-7000-8000-000000000009","entry_id":"019a0000-0000-7000-8000-00000000000a","#,
        r#""previous_entry_id":null,"kind":"DEPOSIT","direction":"CREDIT","amount":"100","balance_before":"0","balance_after":"100"}}"#
    );
    assert_eq!(
        call(&app, JOURNAL_ITEMS, JOURNAL_ITEMS_PATHS[0], bank).await?,
        (StatusCode::SERVICE_UNAVAILABLE, String::new())
    );
    for (key, value) in [
        ("OTERYN_ENV", Some("production")),
        ("OTERYN_ENV", None),
        ("PORTAL_PLAYERDATA_G10_SOURCE_AUTHORITY", None),
        ("PORTAL_PLAYERDATA_JOURNAL_ITEMS_SAN", None),
    ] {
        let mut values = enabled();
        match value {
            Some(value) => values.insert(key.into(), value.into()),
            None => values.remove(key),
        };
        let off = app_without_lcfa(&values).await?;
        assert_eq!(
            status(&off, JOURNAL_ITEMS, JOURNAL_ITEMS_PATHS[0]).await?,
            StatusCode::SERVICE_UNAVAILABLE,
            "{key}={value:?}"
        );
    }
    for (key, value) in [
        ("OTERYN_ENV", Some("production")),
        ("OTERYN_ENV", None),
        ("PORTAL_PLAYERDATA_PROGRESS_SOURCE_AUTHORITY", None),
        ("PORTAL_PLAYERDATA_JOURNAL_PROGRESS_SAN", None),
    ] {
        let mut values = enabled();
        match value {
            Some(value) => values.insert(key.into(), value.into()),
            None => values.remove(key),
        };
        let off = app_without_lcfa(&values).await?;
        for path in JOURNAL_PROGRESS_PATHS {
            assert_eq!(
                status(&off, JOURNAL_PROGRESS, path).await?,
                StatusCode::SERVICE_UNAVAILABLE,
                "{path} {key}={value:?}"
            );
        }
    }
    // A journal identity reused by another purpose disables every route.
    let mut values = enabled();
    values.insert(PREMIUM_IDENTITY.into(), JOURNAL_PROGRESS.into());
    assert!(bindings(&values).is_err());
    Ok(())
}

#[tokio::test]
async fn journal_records_use_the_configured_peer_purpose_while_paused() -> TestResult {
    let sessions_san = "sessions.oteryn.internal";
    let mut values = enabled();
    values.insert(sessions::IDENTITY.into(), sessions_san.into());
    values.insert(
        "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY".into(),
        "game.test".into(),
    );
    for (sessions_on, items_on) in [(true, false), (false, true), (true, true)] {
        values.insert(
            "PORTAL_PLAYERDATA_G9_INGEST_ENABLED".into(),
            sessions_on.to_string(),
        );
        values.insert(
            "PORTAL_PLAYERDATA_G10_INGEST_ENABLED".into(),
            items_on.to_string(),
        );
        let app = app_without_lcfa(&values).await?;
        for (san, on) in [(sessions_san, sessions_on), (JOURNAL_ITEMS, items_on)] {
            let expected = if on {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            assert_eq!(status(&app, san, sessions::RECORDS).await?, expected);
        }
        assert_eq!(
            status(&app, STRANGER, sessions::RECORDS).await?,
            StatusCode::UNAUTHORIZED
        );
        if !items_on {
            assert_eq!(
                status(&app, JOURNAL_ITEMS, JOURNAL_ITEMS_PATHS[1]).await?,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn disabled_bazaar_routes_are_mounted_on_the_san_listener() -> TestResult {
    let app = app_without_lcfa(&Values::new()).await?;
    for suffix in [
        "commands/pending",
        "commands/read",
        "commands/reconcile",
        "transferability",
        "status",
        "watermark",
    ] {
        let scoped = crate::internal_tls::scoped(
            app.clone(),
            Some(VerifiedClient::from_verified_tls13_http11(
                Identity::dns_san(STRANGER)?,
            )),
            None,
            "127.0.0.1:9".parse()?,
        );
        let request =
            Request::post(format!("/internal/v1/bazaar/{suffix}")).body(Body::from("bad input"))?;
        let response = scoped.oneshot(request).await?;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{suffix}"
        );
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert!(to_bytes(response.into_body(), 1).await?.is_empty());
    }
    assert_eq!(
        status(&app, STRANGER, "/internal/v1/bazaar/unknown").await?,
        StatusCode::NOT_FOUND
    );
    Ok(())
}

#[tokio::test]
async fn store_purchases_stay_off_outside_testing_and_preproduction() -> TestResult {
    // On, a stranger is refused at the identity check: the route is mounted.
    let app = app_without_lcfa(&enabled()).await?;
    for path in PURCHASE_PATHS {
        assert_eq!(
            status(&app, STRANGER, path).await?,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
    }
    // Off, the surface answers 503 before any identity check.
    for (key, value) in [
        ("OTERYN_ENV", Some("production")),
        ("OTERYN_ENV", None),
        ("APP_ENV", Some("production")),
        ("APP_ENV", None),
        ("PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED", None),
    ] {
        let mut values = enabled();
        match value {
            Some(value) => values.insert(key.into(), value.into()),
            None => values.remove(key),
        };
        let app = app_without_lcfa(&values).await?;
        for path in PURCHASE_PATHS {
            for identity in [STORE, STRANGER] {
                assert_eq!(
                    status(&app, identity, path).await?,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{path} {identity} with {key}={value:?}"
                );
            }
        }
    }
    Ok(())
}

pub(super) fn environment(values: &Values) -> oteryn_core::Environment {
    oteryn_core::Environment::parse(
        values
            .get("OTERYN_ENV")
            .map(String::as_str)
            .unwrap_or("local"),
    )
    .unwrap_or(oteryn_core::Environment::Local)
}

#[tokio::test]
async fn preprod_reaches_every_enabled_environment_gated_surface() -> TestResult {
    let mut values = enabled();
    values.insert("OTERYN_ENV".into(), "preprod".into());
    let app = app_without_lcfa(&values).await?;
    for (path, identity, _, expected) in surfaces() {
        assert_eq!(status(&app, identity, path).await?, expected, "{path}");
        assert_eq!(
            status(&app, STRANGER, path).await?,
            StatusCode::UNAUTHORIZED,
            "{path} enabled guard"
        );
    }
    Ok(())
}

const ENFORCEMENT_READER: &str = "enforcement-reader.oteryn.internal";
const ENFORCEMENT_RESULTS: &str = "enforcement-results.oteryn.internal";
const ENFORCEMENT_READER_PATHS: [&str; 3] = [
    "/internal/v1/support/enforcement-commands/stream/read",
    "/internal/v1/support/enforcement-commands/commands/read",
    "/internal/v1/support/enforcement-commands/reconcile/read",
];
const ENFORCEMENT_RESULTS_PATH: &str = "/internal/v1/support/enforcement-commands/results";

fn enforcement_on(restore_notice: bool) -> Values {
    let mut values = enabled();
    if !restore_notice {
        values.remove("PORTAL_GAME_RESTORE_NOTICE_ENABLED");
    }
    for (key, value) in [
        ("PORTAL_GAME_ENFORCEMENT_ENABLED", "true"),
        ("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE","JAIL"]"#),
        (enforcement::READER_IDENTITY, ENFORCEMENT_READER),
        (enforcement::RESULTS_IDENTITY, ENFORCEMENT_RESULTS),
    ] {
        values.insert(key.into(), value.into());
    }
    values
}

#[test]
fn enforcement_expiry_requires_a_qualified_exchange() -> TestResult {
    let mut values = enforcement_on(true);
    values.insert(
        "PORTAL_GAME_ENFORCEMENT_PROFILES".into(),
        r#"["MUTE"]"#.into(),
    );
    values.extend(
        [
            ("OTERYN_INTERNAL_TLS_BIND", "127.0.0.1:0"),
            ("OTERYN_INTERNAL_TLS_CERT_FILE", "test-cert.pem"),
            ("OTERYN_INTERNAL_TLS_KEY_FILE", "test-key.pem"),
            ("OTERYN_INTERNAL_TLS_CLIENT_CA_FILE", "test-ca.pem"),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned())),
    );
    let wanted = enforcement::Profiles::parse(Some(r#"["MUTE"]"#))?;
    let config = Configuration::new(values.clone())?;
    assert_eq!(config.enforcement_expiry_profiles(), wanted);
    assert!(config.enforcement_browser_available());

    let mut without_restore = values.clone();
    without_restore.remove("PORTAL_GAME_RESTORE_NOTICE_ENABLED");
    let config = Configuration::new(without_restore)?;
    assert_eq!(config.enforcement_expiry_profiles(), wanted);
    assert!(config.enforcement_browser_available());

    for (key, value) in [
        ("OTERYN_ENV", "production"),
        ("PORTAL_GAME_ENFORCEMENT_ENABLED", "false"),
        ("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["BAN"]"#),
        ("PORTAL_GAME_ENFORCEMENT_REQUESTS_PER_MINUTE", "0"),
        ("PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY", "?"),
        (RESTORE_IDENTITY, ENFORCEMENT_RESULTS),
        (enforcement::READER_IDENTITY, ""),
        (enforcement::RESULTS_IDENTITY, ""),
    ] {
        let mut invalid = values.clone();
        invalid.insert(key.into(), value.into());
        assert_eq!(
            Configuration::new(invalid)?.enforcement_expiry_profiles(),
            enforcement::Profiles::default(),
            "{key}"
        );
    }

    let mut no_tls = values.clone();
    no_tls.retain(|key, _| !key.starts_with("OTERYN_INTERNAL_TLS_"));
    assert_eq!(
        Configuration::new(no_tls.clone())?.enforcement_expiry_profiles(),
        wanted
    );
    assert!(crate::internal_tls::Config::from_lookup(|key| no_tls.get(key).cloned())?.is_none());
    values.remove("OTERYN_INTERNAL_TLS_BIND");
    assert!(crate::internal_tls::Config::from_lookup(|key| values.get(key).cloned()).is_err());
    assert_eq!(
        Configuration::new(values)?.enforcement_expiry_profiles(),
        wanted
    );
    Ok(())
}

#[test]
fn staff_enforcement_profiles_survive_qualified_restore_notices() -> TestResult {
    for env in ["testing", "preprod"] {
        for restore in [true, false] {
            let mut values = enforcement_on(restore);
            values.insert("OTERYN_ENV".into(), env.into());
            assert!(
                Configuration::new(values)?.enforcement_browser_available(),
                "{env}, restore={restore}"
            );
        }
    }

    for (key, value) in [
        ("OTERYN_ENV", "production"),
        ("PORTAL_GAME_ENFORCEMENT_ENABLED", "false"),
        (
            "PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY",
            "invalid authority",
        ),
        (RESTORE_IDENTITY, ENFORCEMENT_RESULTS),
    ] {
        let mut values = enforcement_on(true);
        values.insert(key.into(), value.into());
        assert!(
            !Configuration::new(values)?.enforcement_browser_available(),
            "{key}"
        );
    }
    let mut values = enforcement_on(true);
    values.remove(RESTORE_IDENTITY);
    assert!(
        !Configuration::new(values)?.enforcement_browser_available(),
        "missing restore identity"
    );
    Ok(())
}

#[tokio::test]
async fn enforcement_routes_bind_their_two_identities_behind_their_flag() -> TestResult {
    let app = app_without_lcfa(&enforcement_on(false)).await?;
    let all = ENFORCEMENT_READER_PATHS
        .iter()
        .map(|path| (*path, ENFORCEMENT_READER, ENFORCEMENT_RESULTS))
        .chain([(
            ENFORCEMENT_RESULTS_PATH,
            ENFORCEMENT_RESULTS,
            ENFORCEMENT_READER,
        )]);
    for (path, own, foreign) in all.clone() {
        assert_eq!(
            status(&app, own, path).await?,
            StatusCode::BAD_REQUEST,
            "{path}"
        );
        for identity in [foreign, STRANGER, PREMIUM, STORE] {
            assert_eq!(
                status(&app, identity, path).await?,
                StatusCode::UNAUTHORIZED,
                "{identity} on {path}"
            );
        }
    }
    // Neither enforcement identity reaches another purpose's route.
    for path in [PREMIUM_PATH, LOYALTY_PATH, STORE_PATHS[0]] {
        for identity in [ENFORCEMENT_READER, ENFORCEMENT_RESULTS] {
            assert_eq!(
                status(&app, identity, path).await?,
                StatusCode::UNAUTHORIZED,
                "{identity} on {path}"
            );
        }
    }
    // Off by default, off without the flag, and off for a bad or reused identity.
    let mut cases = vec![Values::new(), enabled()];
    let mut flag_off = enforcement_on(false);
    flag_off.insert("PORTAL_GAME_ENFORCEMENT_ENABLED".into(), "1".into());
    cases.push(flag_off);
    let mut unknown = enforcement_on(false);
    unknown.insert(
        "PORTAL_GAME_ENFORCEMENT_PROFILES".into(),
        r#"["BAN"]"#.into(),
    );
    cases.push(unknown);
    for (key, value) in [
        (enforcement::RESULTS_IDENTITY, ENFORCEMENT_READER),
        (enforcement::READER_IDENTITY, PREMIUM),
        (
            enforcement::READER_IDENTITY,
            "Enforcement-Reader.oteryn.internal",
        ),
    ] {
        let mut values = enforcement_on(false);
        values.insert(key.into(), value.into());
        assert!(bindings(&values).is_err(), "{key}={value}");
        cases.push(values);
    }
    for values in cases {
        let app = app_without_lcfa(&values).await?;
        for (path, own, _) in all.clone() {
            assert_eq!(
                status(&app, own, path).await?,
                StatusCode::SERVICE_UNAVAILABLE,
                "{path}"
            );
        }
    }
    // Results and restore can coexist when both have a qualified identity.
    let app = app_without_lcfa(&enforcement_on(true)).await?;
    assert_eq!(
        status(&app, ENFORCEMENT_RESULTS, ENFORCEMENT_RESULTS_PATH).await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status(&app, RESTORE, ENFORCEMENT_RESULTS_PATH).await?,
        StatusCode::UNAUTHORIZED
    );
    // Results stay off while the restore notice cannot reopen them (§6.4).
    let mut values = enforcement_on(true);
    values.remove(RESTORE_IDENTITY);
    let app = app_without_lcfa(&values).await?;
    assert_eq!(
        status(&app, ENFORCEMENT_RESULTS, ENFORCEMENT_RESULTS_PATH).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        status(&app, ENFORCEMENT_READER, ENFORCEMENT_READER_PATHS[0]).await?,
        StatusCode::BAD_REQUEST
    );
    Ok(())
}

#[tokio::test]
async fn blank_analytics_san_does_not_block_game_routes_when_ingest_is_off() -> TestResult {
    let mut values = enabled();
    values.insert("OTERYN_ADMIN_ANALYTICS_PEER_SAN".into(), String::new());
    let analytics = oteryn_admin::analytics::router(
        pool()?,
        oteryn_admin::analytics::Config::default(),
        Arc::new(IdentityMap::default()),
    );
    let app = build(
        pool()?,
        environment(&values),
        Configuration::new(values.clone())?,
    )
    .await
    .mount(analytics);
    assert_eq!(
        status(&app, PREMIUM, PREMIUM_PATH).await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status(&app, STRANGER, PREMIUM_PATH).await?,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(
            &app,
            "game-admin-analytics",
            "/internal/v1/admin-analytics/page"
        )
        .await?,
        StatusCode::SERVICE_UNAVAILABLE
    );

    values.insert("OTERYN_ADMIN_ANALYTICS_INGEST".into(), "true".into());
    let app = build(pool()?, environment(&values), Configuration::new(values)?)
        .await
        .mount(Router::new());
    assert_eq!(
        status(&app, PREMIUM, PREMIUM_PATH).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    Ok(())
}

#[test]
fn host_relay_san_is_checked_only_while_its_facility_is_on() -> TestResult {
    const SAN: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_RELAY_SAN";
    const FLAG: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_ENABLED";
    for invalid in ["", "invalid\n"] {
        let mut values = enabled();
        values.insert(SAN.into(), invalid.into());
        assert!(Configuration::new(values.clone())?.identities_valid());
        values.insert(FLAG.into(), "true".into());
        assert!(!Configuration::new(values)?.identities_valid());
    }
    let mut values = enabled();
    values.insert(FLAG.into(), "true".into());
    values.insert(SAN.into(), "relay.host.test".into());
    assert!(Configuration::new(values.clone())?.identities_valid());
    values.insert(
        "OTERYN_ADMIN_ANALYTICS_PEER_SAN".into(),
        "relay.host.test".into(),
    );
    assert!(!Configuration::new(values)?.identities_valid());
    Ok(())
}

#[tokio::test]
async fn global_registry_refuses_analytics_and_public_before_dispatch() -> TestResult {
    let mut values = enabled();
    values.remove("PORTAL_GAME_RESTORE_NOTICE_ENABLED");
    values.insert(
        "OTERYN_ADMIN_ANALYTICS_PEER_SAN".into(),
        "game-admin-analytics".into(),
    );
    let analytics = oteryn_admin::analytics::router(
        pool()?,
        oteryn_admin::analytics::Config {
            ingest: true,
            authority: AUTHORITY.into(),
            privacy: "test-policy".into(),
            requests_per_minute: 1200,
            max_staging_bytes: 268435456,
            ..Default::default()
        },
        Arc::new(IdentityMap::new(vec![Binding {
            identity: Identity::san("game-admin-analytics")?,
            group: "game-admin-analytics".into(),
        }])?),
    );
    assert_eq!(
        call(
            &analytics,
            "game-admin-analytics",
            "/internal/v1/admin-analytics/page",
            "not json"
        )
        .await?
        .0,
        StatusCode::BAD_REQUEST,
        "the independent analytics guard would accept this overlapping identity"
    );
    let configuration = Configuration::new(values.clone())?;
    assert!(configuration.identities_valid());
    let app = build(pool()?, oteryn_core::Environment::Testing, configuration)
        .await
        .mount(analytics.clone());
    let path = "/internal/v1/admin-analytics/page";
    assert_eq!(
        call(&app, "game-admin-analytics", path, "not json")
            .await?
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&app, PUBLIC, path, "not json").await?.0,
        StatusCode::UNAUTHORIZED
    );

    values.insert(PUBLIC_IDENTITY.into(), "game-admin-analytics".into());
    let configuration = Configuration::new(values)?;
    assert!(!configuration.identities_valid());
    let app = build(pool()?, oteryn_core::Environment::Testing, configuration)
        .await
        .mount(analytics);
    for path in [
        "/internal/v1/admin-analytics/page",
        ONLINE_SESSION_PATH,
        oteryn_community::v2_watermark::PATH,
    ] {
        let (status, body) = call(&app, "game-admin-analytics", path, "not json").await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert!(body.is_empty());
    }
    Ok(())
}

#[test]
fn binary_configuration_refuses_store_with_unbound_restore() -> TestResult {
    let mut values = enabled();
    assert!(Configuration::new(values.clone()).is_ok());
    values.remove("PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY");
    assert!(Configuration::new(values.clone()).is_err());
    values.remove("PORTAL_GAME_RESTORE_NOTICE_ENABLED");
    assert!(Configuration::new(values.clone()).is_ok());
    values.insert("PORTAL_GAME_RESTORE_NOTICE_ENABLED".into(), "true".into());
    values.remove("PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED");
    assert!(Configuration::new(values).is_ok());
    Ok(())
}

#[test]
fn global_registry_includes_control_agent_identities() -> TestResult {
    let mut values = Values::new();
    values.insert(
        "OTERYN_ADMIN_ANALYTICS_PEER_SAN".into(),
        "game-admin-analytics".into(),
    );
    values.insert(
        "PORTAL_ADMIN_CONTROL_AGENTS_JSON".into(),
        r#"[{"cn":"oteryn-admin-agent/agent-a","identity":{"san":"game-admin-analytics"}}]"#.into(),
    );
    assert!(bindings(&values).is_err());
    values.remove("OTERYN_ADMIN_ANALYTICS_PEER_SAN");
    assert!(bindings(&values).is_ok());
    values.insert(
        "PORTAL_ADMIN_CONTROL_AGENTS_JSON".into(),
        r#"[{"identity":{"spki":"BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc"}}]"#.into(),
    );
    assert!(bindings(&values).is_ok());
    Ok(())
}

#[tokio::test]
async fn watermark_dispatch_refuses_before_polling_disabled_or_wrong_peer() -> TestResult {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    for (enabled, peer, expected) in [
        (false, PUBLIC, StatusCode::SERVICE_UNAVAILABLE),
        (true, STRANGER, StatusCode::UNAUTHORIZED),
    ] {
        let mut settings = enabled_values_for_watermark();
        settings.insert(
            "PORTAL_PUBLIC_PROJECTIONS_ENABLED".into(),
            enabled.to_string(),
        );
        let app = app_without_lcfa(&settings).await?;
        for oversized in [false, true] {
            let count = Arc::new(AtomicUsize::new(0));
            let observed = count.clone();
            let body = if oversized {
                Body::from(vec![b'x'; WATERMARK_BUFFER + 1])
            } else {
                Body::from_stream(futures_util::stream::poll_fn(move |_| {
                    observed.fetch_add(1, Ordering::SeqCst);
                    std::task::Poll::Ready(Some(Err::<axum::body::Bytes, _>(
                        std::io::Error::other("body polled"),
                    )))
                }))
            };
            let request = Request::post(oteryn_community::v2_watermark::PATH)
                .extension(VerifiedClient::from_verified_tls13_http11(Identity::san(
                    peer,
                )?))
                .body(body)?;
            let r = app.clone().oneshot(request).await?;
            assert_eq!(r.status(), expected);
            assert_eq!(count.load(Ordering::SeqCst), 0);
            assert!(r.headers()["cache-control"].to_str()?.contains("no-store"));
        }
    }
    Ok(())
}
fn enabled_values_for_watermark() -> Values {
    let mut values = enabled();
    values.insert("APP_ENV".into(), "testing".into());
    values
}

#[tokio::test]
async fn production_vetoes_family_and_stats_ingest_with_testing_app_env() -> TestResult {
    for canonical in ["production", "local"] {
        let mut values = enabled();
        values.insert("OTERYN_ENV".into(), canonical.into());
        values.remove("PORTAL_GAME_RESTORE_NOTICE_ENABLED");
        let app = app_without_lcfa(&values).await?;
        for path in [
            ONLINE_SESSION_PATH,
            WORLD_DAILY_KILLS_PATH,
            "/internal/v2/game-public/character-skills",
            "/internal/v2/game-public/character-achievements",
            "/internal/v2/game-public/character-equipment",
            "/internal/v2/game-public/character-outfit",
        ] {
            assert_eq!(
                status(&app, PUBLIC, path).await?,
                StatusCode::SERVICE_UNAVAILABLE,
                "{canonical} {path}"
            );
        }
    }
    Ok(())
}
#[tokio::test]
async fn recovery_locator_metadata_preserves_unrelated_purpose_admission() -> TestResult {
    let mut values = enabled();
    values.remove("PORTAL_GAME_RESTORE_NOTICE_ENABLED");
    values.insert("PORTAL_NATIVE_PROTOCOL3_ENABLED".into(), "true".into());
    values.insert("PORTAL_NATIVE_RECOVERY_ENABLED".into(), "false".into());
    let locator = oteryn_gameauth::locator::IDENTITIES;
    let nodes = oteryn_gameauth::locator::NODES;
    let runtime = "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES";
    let peer = values[PREMIUM_IDENTITY].clone();
    let scopes = r#"["019c0000-0000-7000-8000-000000000001/019c0000-0000-7000-8000-000000000002"]"#;
    values.insert(locator.into(), format!(r#"{{"{peer}":{scopes}}}"#));
    values.insert(nodes.into(), "invalid locator metadata".into());
    values.insert(
        runtime.into(),
        format!(r#"{{"reports.example.test":{scopes}}}"#),
    );
    values.insert(
        "GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED".into(),
        "true".into(),
    );

    // A stale SAN overlaps premium, then a malformed identity map also remains inert.
    for bad in [false, true] {
        if bad {
            values.insert(locator.into(), "invalid locator identities".into());
        }
        let app = app_without_lcfa(&values).await?;
        for (path, identity, _, expected) in surfaces() {
            if path != RESTORE_PATH {
                assert_eq!(status(&app, identity, path).await?, expected, "{path}");
            }
        }
        let runtime: Router =
            oteryn_gameauth::runtime::configured_routes(pool()?, |k| values.get(k).cloned());
        assert_eq!(
            status(
                &runtime,
                STRANGER,
                "/internal/v1/game-auth/native-runtime-status"
            )
            .await?,
            StatusCode::UNAUTHORIZED
        );
    }

    values.insert("PORTAL_NATIVE_RECOVERY_ENABLED".into(), "true".into());
    values.insert(
        locator.into(),
        format!(r#"{{"locator.oteryn.internal":{scopes}}}"#),
    );
    values.insert(
        nodes.into(),
        r#"{"locator.oteryn.internal":"game-node-1"}"#.into(),
    );
    let app = app_without_lcfa(&values).await?;
    for (path, identity, _, expected) in surfaces() {
        if path != RESTORE_PATH {
            assert_eq!(status(&app, identity, path).await?, expected, "{path}");
        }
    }
    values.insert(locator.into(), format!(r#"{{"{peer}":{scopes}}}"#));
    assert!(bindings(&values).is_err()); // Enabled SAN overlap with premium.
    values.insert(
        locator.into(),
        format!(r#"{{"reports.example.test":{scopes}}}"#),
    );
    let runtime: Router =
        oteryn_gameauth::runtime::configured_routes(pool()?, |k| values.get(k).cloned());
    assert_eq!(
        status(
            &runtime,
            STRANGER,
            "/internal/v1/game-auth/native-runtime-status"
        )
        .await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    values.insert(
        locator.into(),
        format!(r#"{{"locator.oteryn.internal":{scopes}}}"#),
    );
    values.insert(nodes.into(), "invalid locator metadata".into());
    assert!(!oteryn_gameauth::runtime::configured_settings(|k| values.get(k).cloned()).enabled);
    Ok(())
}

const ENFORCEMENT_APPLY: &str =
    include_str!("../../../../docs/contracts/fixtures/game-enforcement-wire-v1/command-apply.json");
const ENFORCEMENT_RESULT: &str = include_str!(
    "../../../../docs/contracts/fixtures/game-enforcement-wire-v1/result-applied.json"
);
const ENFORCEMENT_ACK: &str =
    include_str!("../../../../docs/contracts/fixtures/game-enforcement-wire-v1/result-ack.json");
const ENFORCEMENT_RESTORE: &str =
    include_str!("../../../crates/characters/src/restore/fixtures/notice.json");

#[tokio::test]
async fn enforcement_restore_notice_reconciles_through_mounted_routes() -> TestResult {
    use uuid::Uuid;

    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIP mounted enforcement restore: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (admin, pool, schema, _) = enforcement_restore_fixture(&url, None).await?;
    let initial = ENFORCEMENT_RESULT
        .replace("\"state\":\"APPLIED\"", "\"state\":\"ACCEPTED_PENDING\"")
        .replace(
            "\"result_code\":\"OK\"",
            "\"result_code\":\"PENDING_RUNTIME\"",
        );
    let mut values = enforcement_on(false);
    values.insert("OTERYN_ADMIN_ANALYTICS_PEER_SAN".into(), String::new());
    let app = Routes::configured(pool.clone(), &values, environment(&values))
        .await
        .mount(Router::new());
    assert_eq!(
        call(
            &app,
            ENFORCEMENT_RESULTS,
            ENFORCEMENT_RESULTS_PATH,
            &initial
        )
        .await?,
        (StatusCode::OK, ENFORCEMENT_ACK.into())
    );

    let notice = ENFORCEMENT_RESTORE
        .replace("oteryn-game-eu1", AUTHORITY)
        .replace(
            "\"restored_generation\":\"3\"",
            "\"restored_generation\":\"1\"",
        );
    let mut disabled = enforcement_on(true);
    disabled.remove("PORTAL_GAME_ENFORCEMENT_ENABLED");
    let disabled_app = Routes::configured(pool.clone(), &disabled, environment(&disabled))
        .await
        .mount(Router::new());
    assert_eq!(
        call(&disabled_app, RESTORE, RESTORE_PATH, &notice).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let values = enforcement_on(true);
    let app = Routes::with_registry(
        pool.clone(),
        &values,
        environment(&values),
        bindings(&values),
        None,
    )
    .await
    .mount(Router::new());
    let without_participant = call(&app, RESTORE, RESTORE_PATH, &notice).await?.0;
    let notices_without_participant: i64 =
        sqlx::query_scalar("SELECT count(*) FROM character_restore_notices")
            .fetch_one(&pool)
            .await?;
    assert_eq!(without_participant, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(notices_without_participant, 0);

    sqlx::query(
        "CREATE TABLE test_enforcement_reopens (
             event uuid REFERENCES character_restore_notices,
             operation uuid REFERENCES support_enforcement_commands(operation_id),
             generation bigint NOT NULL,
             PRIMARY KEY (event, operation)
         )",
    )
    .execute(&pool)
    .await?;

    let participant = Arc::new(TestEnforcementReconciliation);
    let mut missing_results_identity = values.clone();
    missing_results_identity.remove(enforcement::RESULTS_IDENTITY);
    let app = Routes::with_registry(
        pool.clone(),
        &missing_results_identity,
        environment(&missing_results_identity),
        bindings(&missing_results_identity),
        Some(participant.clone()),
    )
    .await
    .mount(Router::new());
    assert_eq!(
        call(&app, RESTORE, RESTORE_PATH, &notice).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        status(&app, ENFORCEMENT_RESULTS, ENFORCEMENT_RESULTS_PATH).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let rolled_back: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM character_restore_notices),
                (SELECT count(*) FROM test_enforcement_reopens)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(rolled_back, (0, 0));

    let app = Routes::with_registry(
        pool.clone(),
        &values,
        environment(&values),
        bindings(&values),
        Some(participant),
    )
    .await
    .mount(Router::new());
    let expected = include_str!("../../../crates/characters/src/restore/fixtures/reconciling.json")
        .replace("\"reopened\":2", "\"reopened\":1");
    let response = call(&app, RESTORE, RESTORE_PATH, &notice).await?;
    assert_eq!(response, (StatusCode::OK, expected));
    assert_eq!(call(&app, RESTORE, RESTORE_PATH, &notice).await?, response);
    // Simulate the character receipt trigger's character-only acknowledgement
    // to verify that the mounted notice still reports open enforcement work.
    sqlx::query("UPDATE character_restore_notices SET acknowledged_at=clock_timestamp()")
        .execute(&pool)
        .await?;
    assert_eq!(call(&app, RESTORE, RESTORE_PATH, &notice).await?, response);

    let fresh = ENFORCEMENT_RESULT
        .replace("\"receipt_revision\":1", "\"receipt_revision\":2")
        .replace("\"recovery_generation\":1", "\"recovery_generation\":4");
    assert_eq!(
        call(&app, RESTORE, ENFORCEMENT_RESULTS_PATH, &fresh)
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&app, ENFORCEMENT_RESULTS, ENFORCEMENT_RESULTS_PATH, &fresh).await?,
        (StatusCode::OK, ENFORCEMENT_ACK.into())
    );
    let expected =
        include_str!("../../../crates/characters/src/restore/fixtures/acknowledged.json")
            .replace("\"reopened\":2", "\"reopened\":1");
    let response = call(&app, RESTORE, RESTORE_PATH, &notice).await?;
    assert_eq!(response, (StatusCode::OK, expected));
    assert_eq!(call(&app, RESTORE, RESTORE_PATH, &notice).await?, response);

    // The next notice loses a character receipt, but no enforcement evidence.
    let intent = include_str!(
        "../../../../docs/contracts/fixtures/character-create-v2/create-intent-knight.json"
    );
    let intent_fields: serde_json::Value = serde_json::from_str(intent)?;
    let field_id = |key: &str| -> Result<Uuid, Box<dyn std::error::Error>> {
        Ok(intent_fields[key]
            .as_str()
            .ok_or("character intent ID")?
            .parse()?)
    };
    let character_operation = field_id("operation_id")?;
    sqlx::query(
        "INSERT INTO character_commands
        (id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
        VALUES($1,$2,'restore-with-enforcement-off','CreateCharacter',$3,'{}',$4)",
    )
    .bind(character_operation)
    .bind(field_id("issuer_decision_id")?)
    .bind(field_id("account_id")?)
    .bind(intent)
    .execute(&pool)
    .await?;
    let receipt =
        include_str!("../../../crates/characters/src/commands/fixtures/create-receipt.json")
            .replace(
                "\"recovery_generation\":\"3\"",
                "\"recovery_generation\":\"5\"",
            );
    sqlx::query("UPDATE character_commands SET state='TERMINAL',receipt_json=$2 WHERE id=$1")
        .bind(character_operation)
        .bind(receipt)
        .execute(&pool)
        .await?;

    // Preserve the canonical field order and byte format of the notice.
    let old: serde_json::Value = serde_json::from_str(&notice)?;
    let old_id = old["restore_event_id"].as_str().ok_or("restore event ID")?;
    let new_id = Uuid::now_v7().to_string();
    let later_notice = notice
        .replace(old_id, &new_id)
        .replace(
            "\"restored_generation\":\"1\"",
            "\"restored_generation\":\"5\"",
        )
        .replace(
            "\"new_recovery_generation\":\"4\"",
            "\"new_recovery_generation\":\"6\"",
        );
    let response = call(&disabled_app, RESTORE, RESTORE_PATH, &later_notice).await?;
    assert_eq!(response.0, StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&response.1)?;
    assert_eq!(body["status"], "RECONCILING");
    assert_eq!(body["reopened"], 1);
    assert_eq!(body["outstanding"], 1);
    let command_state: String =
        sqlx::query_scalar("SELECT state FROM character_commands WHERE id=$1")
            .bind(character_operation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(command_state, "PENDING");
    assert_eq!(
        call(&disabled_app, RESTORE, RESTORE_PATH, &later_notice).await?,
        response
    );

    let wide_notice = later_notice
        .replace(&new_id, &Uuid::now_v7().to_string())
        .replace(
            "\"restored_generation\":\"5\"",
            "\"restored_generation\":\"9223372036854775808\"",
        )
        .replace(
            "\"new_recovery_generation\":\"6\"",
            "\"new_recovery_generation\":\"9223372036854775809\"",
        );
    assert_eq!(
        call(&disabled_app, RESTORE, RESTORE_PATH, &wide_notice)
            .await?
            .0,
        StatusCode::OK
    );

    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}

const IP_BAN_APPLY: &str = include_str!(
    "../../../../docs/contracts/fixtures/game-enforcement-wire-v2/command-apply-ipv4.json"
);
const IP_BAN_RESULT: &str = include_str!(
    "../../../../docs/contracts/fixtures/game-enforcement-wire-v2/result-applied.json"
);
const IP_BAN_READER: &str = "ip-ban-reader.game.example.invalid";
const IP_BAN_RESULTS: &str = "ip-ban-results.game.example.invalid";

#[tokio::test]
async fn a_restore_notice_waits_for_reopened_ip_bans() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIP IP ban restore: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (admin, pool, schema, _) = enforcement_restore_fixture(&url, None).await?;
    let command: serde_json::Value = serde_json::from_str(IP_BAN_APPLY)?;
    let member = |name: &str| command[name].as_str().unwrap_or_default().to_owned();
    sqlx::query(
        "WITH staff AS (
             INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
             VALUES ('ip-ban-restore@example.test',now(),'fixture','active','en') RETURNING id
         )
         INSERT INTO ip_bans
             (sanction_stream_id,source_address,state,decision_revision,policy_revision,
              effective_at_ms,expires_at_ms,reason_code,note,decided_by,decided_at_ms,audit_ref)
         SELECT $1::uuid,$2,'ACTIVE',1,1,1,2,1,'fixture',id,1,$3::uuid FROM staff",
    )
    .bind(member("sanction_stream_id"))
    .bind(member("source_address"))
    .bind(member("audit_ref"))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO ip_ban_commands
             (position,operation_id,sanction_stream_id,decision_revision,intent,command,command_digest)
         VALUES(1,$1::uuid,$2::uuid,1,'APPLY',$3,$4)",
    )
    .bind(member("operation_id"))
    .bind(member("sanction_stream_id"))
    .bind(IP_BAN_APPLY.as_bytes())
    .bind(enforcement::digest(IP_BAN_APPLY.as_bytes()))
    .execute(&pool)
    .await?;

    // The IP ban routes are on; the v1 enforcement routes stay off.
    let mut values = enforcement_on(true);
    for key in [
        "PORTAL_GAME_ENFORCEMENT_ENABLED",
        "PORTAL_GAME_ENFORCEMENT_PROFILES",
        enforcement::READER_IDENTITY,
        enforcement::RESULTS_IDENTITY,
    ] {
        values.remove(key);
    }
    let off = values.clone();
    for (key, value) in [
        ("OTERYN_IP_BANS_ENABLED", "true"),
        ("OTERYN_IP_BANS_POLICY_REVISION", "1"),
        (ip_bans::READER_IDENTITY, IP_BAN_READER),
        (ip_bans::RESULTS_IDENTITY, IP_BAN_RESULTS),
    ] {
        values.insert(key.into(), value.into());
    }
    let mount = async |values: &Values| {
        Routes::configured(pool.clone(), values, environment(values))
            .await
            .mount(Router::new())
    };
    let (app, off) = (mount(&values).await, mount(&off).await);
    let report = async |body: &str| -> Result<StatusCode, Box<dyn std::error::Error>> {
        Ok(call(&app, IP_BAN_RESULTS, ip_bans::RESULTS_PATH, body)
            .await?
            .0)
    };
    assert_eq!(report(IP_BAN_RESULT).await?, StatusCode::OK);

    let notice = ENFORCEMENT_RESTORE
        .replace("oteryn-game-eu1", AUTHORITY)
        .replace(
            "\"restored_generation\":\"3\"",
            "\"restored_generation\":\"1\"",
        );
    // Nothing could settle the ban while its routes are off.
    assert_eq!(
        call(&off, RESTORE, RESTORE_PATH, &notice).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let notices: i64 = sqlx::query_scalar("SELECT count(*) FROM character_restore_notices")
        .fetch_one(&pool)
        .await?;
    assert_eq!(notices, 0);

    let answer = async |expected: &str| -> TestResult {
        let expected = expected.replace("\"reopened\":2", "\"reopened\":1");
        for _ in 0..2 {
            assert_eq!(
                call(&app, RESTORE, RESTORE_PATH, &notice).await?,
                (StatusCode::OK, expected.clone())
            );
        }
        Ok(())
    };
    let reconciling =
        include_str!("../../../crates/characters/src/restore/fixtures/reconciling.json");
    answer(reconciling).await?;
    let mut tx = pool.begin().await?;
    assert!(!enforcement::lock_expiry_publication(&mut tx).await?);
    tx.rollback().await?;
    // The lost generation cannot settle it, the new one can.
    assert_eq!(report(IP_BAN_RESULT).await?, StatusCode::CONFLICT);
    answer(reconciling).await?;
    let again = IP_BAN_RESULT.replace("\"recovery_generation\":1", "\"recovery_generation\":4");
    assert_eq!(report(&again).await?, StatusCode::OK);
    answer(include_str!(
        "../../../crates/characters/src/restore/fixtures/acknowledged.json"
    ))
    .await?;
    let mut tx = pool.begin().await?;
    assert!(enforcement::lock_expiry_publication(&mut tx).await?);
    tx.rollback().await?;

    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}

async fn enforcement_restore_fixture(
    url: &str,
    through: Option<i64>,
) -> Result<(PgPool, PgPool, String, uuid::Uuid), Box<dyn std::error::Error>> {
    use uuid::Uuid;
    let admin = PgPoolOptions::new().max_connections(1).connect(url).await?;
    let schema = format!("enforcement_restore_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(url)
        .await?;
    if let Some(version) = through {
        oteryn_db::MIGRATOR.run_to(version, &pool).await?;
    } else {
        oteryn_db::migrate(&pool).await?;
    }

    let command: serde_json::Value = serde_json::from_str(ENFORCEMENT_APPLY)?;
    let id = |field: &str| -> Result<Uuid, Box<dyn std::error::Error>> {
        Ok(command[field]
            .as_str()
            .ok_or("expected fixture identifier")?
            .parse()?)
    };
    let operation = id("operation_id")?;
    sqlx::query("INSERT INTO support_enforcement_commands(position,operation_id,sanction_stream_id,decision_revision,intent,profile,account_id,character_id,command,command_digest) VALUES(1,$1,$2,1,'APPLY','MUTE',$3,$4,$5,$6)")
        .bind(operation)
        .bind(id("sanction_stream_id")?)
        .bind(id("account_id")?)
        .bind(id("character_id")?)
        .bind(ENFORCEMENT_APPLY.as_bytes())
        .bind(enforcement::digest(ENFORCEMENT_APPLY.as_bytes()))
        .execute(&pool)
        .await?;
    Ok((admin, pool, schema, operation))
}

// This participant exercises notice composition against the base A3 route,
// which already permits a pending result to be followed by a terminal result.
#[derive(Debug)]
struct TestEnforcementReconciliation;

impl restore::EnforcementReconciliation for TestEnforcementReconciliation {
    fn reopen<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: uuid::Uuid,
        restored: u64,
        generation: u64,
    ) -> restore::CountFuture<'a> {
        Box::pin(async move {
            let inserted = sqlx::query(
                "INSERT INTO test_enforcement_reopens(event, operation, generation)
                 SELECT DISTINCT $1::uuid, operation_id, $3::bigint FROM support_enforcement_results
                 WHERE (convert_from(result, 'UTF8')::jsonb->>'recovery_generation')::bigint >= $2",
            )
            .bind(event)
            .bind(i64::try_from(restored).map_err(|_| restore::Error::BadInput)?)
            .bind(i64::try_from(generation).map_err(|_| restore::Error::BadInput)?)
            .execute(&mut **tx)
            .await?;
            Ok(inserted.rows_affected())
        })
    }

    fn outstanding<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: uuid::Uuid,
    ) -> restore::CountFuture<'a> {
        Box::pin(async move {
            let pending: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM test_enforcement_reopens e WHERE event=$1 AND NOT EXISTS (
                     SELECT 1 FROM support_enforcement_results r
                     WHERE r.operation_id=e.operation AND r.terminal
                       AND (convert_from(r.result, 'UTF8')::jsonb->>'recovery_generation')::bigint >= e.generation
                 )",
            )
            .bind(event)
            .fetch_one(&mut **tx)
            .await?;
            u64::try_from(pending).map_err(|_| restore::Error::Unavailable)
        })
    }
}

#[tokio::test]
async fn documented_restore_environment_configures_guard_and_rate() -> TestResult {
    let contract = include_str!(
        "../../../../docs/contracts/OTERYN_V2_GAME_RESTORE_RECONCILIATION_CONTRACT.md"
    );
    let mut values: Values = contract
        .lines()
        .filter_map(|line| line.strip_prefix("export "))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    assert_eq!(values.len(), 4);
    let peer = values
        .get(RESTORE_IDENTITY)
        .ok_or("restore identity")?
        .clone();
    let notice = include_str!("../../../crates/characters/src/restore/fixtures/notice.json");
    let wrong_source = notice.replace("oteryn-game-eu1", "other-game");
    values.insert(
        "PORTAL_GAME_RESTORE_NOTICE_REQUESTS_PER_MINUTE".into(),
        "2".into(),
    );
    let router = app(&values).await?;
    assert_eq!(
        call(&router, STRANGER, RESTORE_PATH, notice).await?.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&router, &peer, RESTORE_PATH, &wrong_source).await?.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(&router, &peer, RESTORE_PATH).await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&router, &peer, RESTORE_PATH, notice).await?.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    values.insert(
        "PORTAL_GAME_RESTORE_NOTICE_REQUESTS_PER_MINUTE".into(),
        "601".into(),
    );
    assert_eq!(
        call(&app(&values).await?, &peer, RESTORE_PATH, notice)
            .await?
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    Ok(())
}

#[tokio::test]
async fn enforcement_upgrade_records_historical_late_receipt_alarm() -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (admin, pool, schema, operation) =
        enforcement_restore_fixture(&url, Some(20261207200221)).await?;
    sqlx::query(
        "ALTER TABLE support_enforcement_results
                 ALTER COLUMN received_at SET DEFAULT clock_timestamp() + interval '6 minutes'",
    )
    .execute(&pool)
    .await?;
    let values = enforcement_on(false);
    let app = Routes::configured(pool.clone(), &values, environment(&values))
        .await
        .mount(Router::new());
    let receipt = call(
        &app,
        ENFORCEMENT_RESULTS,
        ENFORCEMENT_RESULTS_PATH,
        ENFORCEMENT_RESULT,
    )
    .await?;
    assert_eq!(receipt, (StatusCode::OK, ENFORCEMENT_ACK.into()));

    let alarms = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT after->>'result_epoch' FROM audit_log
             WHERE action='support.enforcement_result_overdue' AND request_id=$1",
        )
        .bind(operation)
        .fetch_all(&pool)
        .await
    };
    assert!(alarms().await?.is_empty());
    oteryn_db::migrate(&pool).await?;
    assert_eq!(alarms().await?, ["0"]);
    assert_eq!(
        call(
            &app,
            ENFORCEMENT_RESULTS,
            ENFORCEMENT_RESULTS_PATH,
            ENFORCEMENT_RESULT,
        )
        .await?,
        receipt
    );
    assert_eq!(alarms().await?, ["0"]);
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}

#[test]
fn a_catalogue_publisher_identity_is_not_shared_with_another_route() {
    let push = |san: &str| {
        let mut values: Values = [
            ("OTERYN_ENV", "testing"),
            ("APP_ENV", "testing"),
            ("OTERYN_WORLD_CATALOG_PUSH_ENABLED", "true"),
            (
                "OTERYN_WORLD_CATALOG_PRIMARY_WORLD",
                "019ad000-0000-7000-8000-000000000001",
            ),
            (CHARACTER_COMMAND_IDENTITIES, r#"{"game-commands.test":[]}"#),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
        values.insert(
            "OTERYN_WORLD_CATALOG_PUBLISHERS".to_owned(),
            format!(
                r#"[{{"publisher_id":"one","san":"{san}","worlds":["019ad000-0000-7000-8000-000000000001"],"authority_epoch":"native-epoch-1","ruleset_id":"oteryn:ruleset.reference_v1","content_profile_id":"oteryn:profile.reference_v1"}}]"#
            ),
        );
        bindings(&values)
    };
    assert!(push("game-content.test").is_ok());
    assert!(push("game-commands.test").is_err());
}
