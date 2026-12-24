#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use crate::commands::{self, AccountState, AccountStateReader, Commands, Intent};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use oteryn_internal_api::{
    canonical, fixtures,
    guard::{Binding, Identity, IdentityMap, VerifiedClient},
};
use sqlx::{Row, postgres::PgPoolOptions};
use tower::ServiceExt;
const NOTICE: &str = include_str!("fixtures/notice.json");
const CURRENT_INTENT: &str = include_str!(
    "../../../../../docs/contracts/fixtures/character-create-v2/create-intent-knight.json"
);
const RETIRED_INTENT: &str = include_str!("../commands/fixtures/create-intent.json");
const RECEIPT: &str = include_str!("../commands/fixtures/create-receipt.json");
const OP: &str = "0192a000-0000-7000-8000-000000000001";
fn settings() -> Settings {
    Settings {
        enabled: true,
        source_authority: "oteryn-game-eu1".into(),
        exchange_available: true,
        ..Settings::default()
    }
}
fn command_settings() -> commands::Settings {
    commands::Settings {
        enabled: true,
        create_enabled: true,
        source_authority: "oteryn-game-eu1".into(),
        ..commands::Settings::default()
    }
}
fn identities(command: bool) -> Arc<IdentityMap> {
    let mut bindings = vec![
        Binding {
            identity: Identity::spki_sha256([1; 32]),
            group: GROUP.into(),
        },
        Binding {
            identity: Identity::spki_sha256([3; 32]),
            group: "other".into(),
        },
    ];
    if command {
        bindings.push(Binding {
            identity: Identity::spki_sha256([2; 32]),
            group: commands::GROUP.into(),
        });
    }
    Arc::new(IdentityMap::new(bindings).unwrap())
}
pub(super) async fn response(
    app: axum::Router,
    path: &str,
    raw: &str,
    peer: Option<u8>,
) -> (StatusCode, String) {
    let mut request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(raw.to_owned()))
        .unwrap();
    if let Some(peer) = peer {
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(
                Identity::spki_sha256([peer; 32]),
            ));
    }
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        assert_eq!(response.headers()["retry-after"], "60");
    }
    assert_eq!(response.headers()["cache-control"], "no-store, private");
    (
        status,
        String::from_utf8(to_bytes(response.into_body(), 8192).await.unwrap().to_vec()).unwrap(),
    )
}
pub(super) fn app(pool: PgPool) -> axum::Router {
    router(
        Restore::new(pool, settings()),
        command_settings(),
        identities(true),
    )
}
const LIST_PATH: &str = "/internal/v1/game-auth/character-commands/pending";
const READ_PATH: &str = "/internal/v1/game-auth/character-commands/read";
const RECEIPT_PATH: &str = "/internal/v1/game-auth/character-commands/receipt";
fn receipt(generation: u64) -> String {
    RECEIPT
        .replace("oteryn:character-authority:primary", "oteryn-game-eu1")
        .replace(
            "\"recovery_generation\":\"3\"",
            &format!("\"recovery_generation\":\"{generation}\""),
        )
}
fn notice(h: u64, new: u64) -> String {
    NOTICE
        .replace(
            "\"restored_generation\":\"3\"",
            &format!("\"restored_generation\":\"{h}\""),
        )
        .replace(
            "\"new_recovery_generation\":\"4\"",
            &format!("\"new_recovery_generation\":\"{new}\""),
        )
        .replace(
            "018f2a10-0000-7000-8000-000000000001",
            &Uuid::now_v7().to_string(),
        )
}
#[test]
fn golden_vectors_match_game_and_schema_members() {
    let vectors =
        fixtures::load(concat!(env!("CARGO_MANIFEST_DIR"), "/src/restore/fixtures")).unwrap();
    assert_eq!(vectors.len(), 3);
    for f in vectors {
        assert!(f.was_canonical);
        assert_eq!(canonical::encode(&f.value).unwrap(), f.original);
    }
    let n = wire::decode(NOTICE.as_bytes()).unwrap();
    assert_eq!(
        wire::status(n.id, 2, 1),
        include_str!("fixtures/reconciling.json")
    );
    assert_eq!(
        wire::status(n.id, 2, 0),
        include_str!("fixtures/acknowledged.json")
    );
    let schema: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../docs/contracts/fixtures/store-wire-v1/restore-notice.schema.json"
    ))
    .unwrap();
    let value: serde_json::Value = serde_json::from_str(NOTICE).unwrap();
    assert_eq!(
        value.as_object().unwrap().len(),
        schema["required"].as_array().unwrap().len()
    );
    for field in schema["required"].as_array().unwrap() {
        assert!(value.get(field.as_str().unwrap()).is_some());
    }
}
#[test]
fn invalid_notices_and_uint64_boundaries() {
    for raw in [
        format!("{NOTICE}\n"),
        NOTICE.replace("\"3\"", "\"03\""),
        NOTICE.replace("\"3\"", "3"),
        NOTICE.replace("\"4\"", "\"3\""),
        NOTICE.replace("1790000000", "18446744073709551616"),
        NOTICE.replace("nas-2026-11-05.base", "bad label"),
        NOTICE.replace("018f2a10", "018F2A10"),
        NOTICE.replace("-7000-", "-4000-"),
        NOTICE.replace("\"contract_version\":1", "\"contract_version\":2"),
        NOTICE.replace("\"backup_label\"", "\"unknown\""),
        NOTICE.replace("\"operation\":", "\"extra\":0,\"operation\":"),
        NOTICE.replace(",\"operation\"", ", \"operation\""),
        NOTICE.replace("1790000000", "0"),
        NOTICE.replace("\"3\"", "\"-1\""),
    ] {
        assert!(
            matches!(wire::decode(raw.as_bytes()), Err(Error::BadInput)),
            "{raw}"
        );
    }
    assert_eq!(wire::counter("18446744073709551615").unwrap(), u64::MAX);
    assert!(
        wire::decode(
            NOTICE
                .replace("\"4\"", "\"18446744073709551615\"")
                .as_bytes()
        )
        .is_ok()
    );
}
#[tokio::test]
async fn guards_refuse_wrong_identity_bad_schema_source_and_disabled() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unreachable")
        .unwrap();
    let router = app(pool.clone());
    for peer in [None, Some(2), Some(3), Some(4)] {
        assert_eq!(
            response(router.clone(), PATH, NOTICE, peer).await,
            (StatusCode::UNAUTHORIZED, String::new())
        );
    }
    for raw in [
        "{}".to_owned(),
        NOTICE.replace("\"4\"", "\"04\""),
        format!("{NOTICE}\n"),
    ] {
        assert_eq!(
            response(router.clone(), PATH, &raw, Some(1)).await,
            (StatusCode::BAD_REQUEST, String::new())
        );
    }
    assert_eq!(
        response(router.clone(), PATH, &"x".repeat(513), Some(1))
            .await
            .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        response(
            router,
            PATH,
            &NOTICE.replace("oteryn-game-eu1", "other:game"),
            Some(1)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let disabled = super::router(
        Restore::new(pool, Settings::default()),
        command_settings(),
        identities(true),
    );
    assert_eq!(
        response(disabled, PATH, NOTICE, Some(1)).await,
        (StatusCode::SERVICE_UNAVAILABLE, String::new())
    );
}
const MIGRATIONS: &str = concat!(
    include_str!("../../../../migrations/20261105160020_t23_restore_reconciliation.sql"),
    include_str!("../../../../migrations/20261117200005_r7_chr.sql"),
);
async fn database() -> Option<(PgPool, PgPool, String)> {
    database_at(true).await
}
async fn database_at(apply_restore: bool) -> Option<(PgPool, PgPool, String)> {
    database_with_connections(apply_restore, 10).await
}
async fn database_with_connections(
    apply_restore: bool,
    maximum: u32,
) -> Option<(PgPool, PgPool, String)> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED DB test: PORTAL_TEST_DATABASE_URL is unset");
        return None;
    };
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    let schema = format!("t23_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    let search = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(maximum)
        .after_connect(move |conn, _| {
            let search = search.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105160001_t22_character_commands.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    if apply_restore {
        sqlx::raw_sql(MIGRATIONS).execute(&pool).await.unwrap();
    }
    Some((pool, admin, schema))
}
async fn cleanup(pool: PgPool, admin: PgPool, schema: String) {
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
const RETIRED_CREATE: &str = include_str!("../commands/fixtures/create-intent.json");

pub(super) const CURRENT_CREATE: &str = include_str!(
    "../../../../../docs/contracts/fixtures/character-create-v2/create-intent-knight.json"
);

async fn seed(pool: &PgPool) {
    seed_create(pool, CURRENT_CREATE).await;
}

async fn seed_create(pool: &PgPool, intent: &str) {
    let v: serde_json::Value = serde_json::from_str(intent).unwrap();
    let binding = format!(
        "{{\"account_id\":{},\"target_world_id\":{},\"requested_name\":{}}}",
        v["account_id"], v["target_world_id"], v["requested_name"]
    );
    sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json) VALUES ($1,$2,'restore-test','CreateCharacter',$3,$4,$5)").bind(Uuid::parse_str(OP).unwrap()).bind(Uuid::parse_str(v["issuer_decision_id"].as_str().unwrap()).unwrap()).bind(Uuid::parse_str(v["account_id"].as_str().unwrap()).unwrap()).bind(binding).bind(intent).execute(pool).await.unwrap();
}
#[tokio::test]
async fn db_notice_replay_conflict_stale_and_acknowledgement_once() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    let restore = Restore::new(pool.clone(), settings());
    let expected = wire::status(wire::decode(NOTICE.as_bytes()).unwrap().id, 0, 0);
    let (a, b) = tokio::join!(
        restore.notice(NOTICE.as_bytes()),
        restore.notice(NOTICE.as_bytes())
    );
    assert_eq!(a.unwrap(), expected);
    assert_eq!(b.unwrap(), expected);
    let before: String =
        sqlx::query_scalar("SELECT acknowledged_at::text FROM character_restore_notices")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(restore.notice(NOTICE.as_bytes()).await.unwrap(), expected);
    let after: String =
        sqlx::query_scalar("SELECT acknowledged_at::text FROM character_restore_notices")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(before, after);
    assert!(matches!(
        restore
            .notice(NOTICE.replace("nas-2026-11-05.base", "changed").as_bytes())
            .await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        restore.notice(notice(2, 4).as_bytes()).await,
        Err(Error::Conflict)
    ));
    assert_eq!(restore.queue().await.unwrap().len(), 2);
    cleanup(pool, admin, schema).await;
}
#[tokio::test]
async fn db_reopens_receipts_preserves_history_and_queues_reversed_outcome() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    seed(&pool).await;
    let app = app(pool.clone());
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &receipt(3), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    let read = include_str!("../commands/fixtures/read-request.json")
        .replace("oteryn:character-authority:primary", "oteryn-game-eu1");
    let expected = wire::status(wire::decode(NOTICE.as_bytes()).unwrap().id, 1, 1);
    assert_eq!(
        response(app.clone(), PATH, NOTICE, Some(1)).await,
        (StatusCode::OK, expected.clone())
    );
    assert_eq!(
        response(
            app.clone(),
            "/internal/v1/game-auth/character-commands/read",
            &read,
            Some(2)
        )
        .await,
        (StatusCode::OK, CURRENT_INTENT.to_owned())
    );
    assert_eq!(
        response(app.clone(), PATH, NOTICE, Some(1)).await,
        (StatusCode::OK, expected)
    );
    let commands = Commands::new(pool.clone(), command_settings());
    assert!(
        commands
            .status(Uuid::parse_str(OP).unwrap())
            .await
            .unwrap()
            .receipt_json
            .is_none()
    );
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &receipt(3), Some(2))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        response(
            app.clone(),
            RECEIPT_PATH,
            &receipt(4).replace("Aldric", "Baldric"),
            Some(2)
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let rejected = include_str!("../commands/fixtures/rejected-receipt.json")
        .replace("oteryn:character-authority:primary", "oteryn-game-eu1")
        .replace(
            "\"recovery_generation\":\"3\"",
            "\"recovery_generation\":\"4\"",
        );
    for _ in 0..2 {
        assert_eq!(
            response(app.clone(), RECEIPT_PATH, &rejected, Some(2))
                .await
                .0,
            StatusCode::OK
        );
    }
    assert_eq!(
        response(app, PATH, NOTICE, Some(1)).await,
        (
            StatusCode::OK,
            wire::status(wire::decode(NOTICE.as_bytes()).unwrap().id, 1, 0)
        )
    );
    let rows=sqlx::query("SELECT receipt_json,superseded_at IS NOT NULL AS superseded FROM character_restore_receipts ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get::<String, _>("receipt_json"), receipt(3));
    assert!(rows[0].get::<bool, _>("superseded"));
    assert!(!rows[1].get::<bool, _>("superseded"));
    let queue = Restore::new(pool.clone(), settings())
        .queue()
        .await
        .unwrap();
    assert!(queue.iter().any(
        |q| q.reason == "character_authority.restore_outcome_reversed" && q.account_id.is_some()
    ));
    assert!(
        queue
            .iter()
            .any(|q| q.reason == "character_authority.command_receipt_lost_to_restore")
    );
    cleanup(pool, admin, schema).await;
}
#[tokio::test]
async fn db_chained_restores_carry_original_receipt_until_new_decision() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    seed(&pool).await;
    let app = app(pool.clone());
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &receipt(3), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    let notices = [NOTICE.to_owned(), notice(2, 5), notice(5, 6)];
    for raw in &notices {
        let event = wire::decode(raw.as_bytes()).unwrap().id;
        assert_eq!(
            response(app.clone(), PATH, raw, Some(1)).await,
            (StatusCode::OK, wire::status(event, 1, 1))
        );
    }
    let distinct: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT superseded_receipt_id) FROM character_restore_reopens",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(distinct, 1);
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &receipt(5), Some(2))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &receipt(6), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM character_restore_notices WHERE acknowledged_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, 0, "resolved notices still pending");
    for raw in &notices {
        let event = wire::decode(raw.as_bytes()).unwrap().id;
        assert_eq!(
            response(app.clone(), PATH, raw, Some(1)).await,
            (StatusCode::OK, wire::status(event, 1, 0))
        );
    }
    cleanup(pool, admin, schema).await;
}
#[tokio::test]
async fn db_selection_is_numeric_inclusive_and_ignores_restore_time() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    seed(&pool).await;
    let app = app(pool.clone());
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &receipt(9), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    let raw = notice(10, 11).replace("1790000000", "1");
    assert_eq!(
        response(app.clone(), PATH, &raw, Some(1)).await.1,
        wire::status(wire::decode(raw.as_bytes()).unwrap().id, 0, 0)
    );
    // A decision below H stays current, including exact republication below the floor.
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &receipt(9), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    let raw = notice(9, 12).replace("1790000000", "18446744073709551615");
    assert_eq!(
        response(app.clone(), PATH, &raw, Some(1)).await.1,
        wire::status(wire::decode(raw.as_bytes()).unwrap().id, 1, 1)
    );
    assert_eq!(
        response(app, RECEIPT_PATH, &receipt(12), Some(2)).await.0,
        StatusCode::OK
    );
    cleanup(pool, admin, schema).await;
}
#[tokio::test]
async fn db_unavailable_exchange_rolls_back_but_empty_notices_acknowledge() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    let mut s = settings();
    s.exchange_available = false;
    let restore = Restore::new(pool.clone(), s);
    assert!(
        restore
            .notice(NOTICE.as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );
    seed(&pool).await;
    assert_eq!(
        response(app(pool.clone()), RECEIPT_PATH, &receipt(4), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    let raw = notice(4, 5);
    assert!(matches!(
        restore.notice(raw.as_bytes()).await,
        Err(Error::Unavailable)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM character_restore_notices")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    assert!(
        Commands::new(pool.clone(), command_settings())
            .status(Uuid::parse_str(OP).unwrap())
            .await
            .unwrap()
            .receipt_json
            .is_some()
    );
    let missing = router(
        Restore::new(pool.clone(), settings()),
        command_settings(),
        identities(false),
    );
    assert_eq!(
        response(missing, PATH, &raw, Some(1)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(restore.queue().await.unwrap().len(), 1);
    cleanup(pool, admin, schema).await;
}
#[tokio::test]
async fn db_unknown_history_is_denied_and_queued_without_notice() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    seed(&pool).await;
    let app = app(pool.clone());
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &receipt(3), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    sqlx::query("DELETE FROM character_restore_receipts")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json,state,receipt_json) SELECT gen_random_uuid(),issuer_decision_id,'ambiguous-'||n,command,account_id,binding_json,intent_json,'TERMINAL',receipt_json FROM character_commands CROSS JOIN generate_series(1,64) n WHERE id=$1")
        .bind(Uuid::parse_str(OP).unwrap()).execute(&pool).await.unwrap();
    for _ in 0..2 {
        assert_eq!(
            response(app.clone(), PATH, NOTICE, Some(1)).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    let restore = Restore::new(pool.clone(), settings());
    let queued = restore.queue().await.unwrap();
    assert_eq!(queued.len(), 32);
    assert_eq!(
        queued[0].reason,
        "character_authority.restore_state_ambiguous"
    );
    assert!(queued[0].account_id.is_some());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM character_restore_notices")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    eprintln!(
        "db_unknown_history_is_denied_and_queued_without_notice duration={:?}",
        started.elapsed()
    );
    cleanup(pool, admin, schema).await;
}
#[tokio::test]
async fn db_recovery_exchange_does_not_enable_issuance_and_rates_are_per_identity() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    seed(&pool).await;
    let mut cs = command_settings();
    cs.enabled = false;
    let commands = Commands::new(pool.clone(), cs.clone());
    struct Accounts;
    impl AccountStateReader for Accounts {
        async fn state(&self, _: Uuid) -> AccountState {
            AccountState::Unknown
        }
    }
    assert!(matches!(
        commands
            .enqueue(
                &Accounts,
                Uuid::now_v7(),
                "new",
                Intent::Create {
                    account_id: Uuid::now_v7(),
                    world_id: Uuid::now_v7(),
                    name: "Aldric".into(),
                    sex: commands::Sex::Male,
                    vocation: Some(commands::Vocation::Knight),
                }
            )
            .await,
        Err(commands::Error::Unavailable)
    ));
    let mut s = settings();
    s.requests_per_minute = 1;
    let map = Arc::new(
        IdentityMap::new(vec![
            Binding {
                identity: Identity::spki_sha256([1; 32]),
                group: GROUP.into(),
            },
            Binding {
                identity: Identity::spki_sha256([4; 32]),
                group: GROUP.into(),
            },
            Binding {
                identity: Identity::spki_sha256([2; 32]),
                group: commands::GROUP.into(),
            },
        ])
        .unwrap(),
    );
    let app = router(Restore::new(pool.clone(), s), cs, map);
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &receipt(3), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        response(app.clone(), PATH, NOTICE, Some(1)).await.0,
        StatusCode::OK
    );
    assert_eq!(
        response(app.clone(), PATH, NOTICE, Some(1)).await,
        (StatusCode::TOO_MANY_REQUESTS, String::new())
    );
    assert_eq!(response(app, PATH, NOTICE, Some(4)).await.0, StatusCode::OK);
    cleanup(pool, admin, schema).await;
}
#[tokio::test]
async fn db_concurrent_receipt_and_notice_never_lose_a_reopen() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    seed(&pool).await;
    let app = app(pool.clone());
    let raw_receipt = receipt(3);
    let (receipt_result, notice_result) = tokio::join!(
        response(app.clone(), RECEIPT_PATH, &raw_receipt, Some(2)),
        response(app.clone(), PATH, NOTICE, Some(1))
    );
    assert_eq!(notice_result.0, StatusCode::OK);
    assert!(matches!(
        receipt_result.0,
        StatusCode::OK | StatusCode::CONFLICT
    ));
    let row=sqlx::query("SELECT c.state,c.receipt_json,(SELECT count(*) FROM character_restore_reopens WHERE new_receipt_id IS NULL) AS outstanding FROM character_commands c").fetch_one(&pool).await.unwrap();
    assert_eq!(row.get::<String, _>("state"), "PENDING");
    assert!(row.get::<Option<String>, _>("receipt_json").is_none());
    assert_eq!(
        row.get::<i64, _>("outstanding"),
        if receipt_result.0 == StatusCode::OK {
            1
        } else {
            0
        }
    );
    assert_eq!(
        response(app, RECEIPT_PATH, &receipt(4), Some(2)).await.0,
        StatusCode::OK
    );
    cleanup(pool, admin, schema).await;
}
#[tokio::test]
async fn db_migration_preserves_existing_receipts_and_reopens_them() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database_at(false).await else {
        return;
    };
    seed(&pool).await;
    let legacy = commands::router(
        Commands::new(pool.clone(), command_settings()),
        identities(true),
    );
    assert_eq!(
        response(legacy, RECEIPT_PATH, &receipt(3), Some(2)).await.0,
        StatusCode::OK
    );
    sqlx::raw_sql(MIGRATIONS).execute(&pool).await.unwrap();
    let app = app(pool.clone());
    assert_eq!(
        response(app.clone(), PATH, NOTICE, Some(1)).await.1,
        wire::status(wire::decode(NOTICE.as_bytes()).unwrap().id, 1, 1)
    );
    assert_eq!(
        response(app, RECEIPT_PATH, &receipt(4), Some(2)).await.0,
        StatusCode::OK
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM character_restore_receipts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
    cleanup(pool, admin, schema).await;
}
#[tokio::test]
async fn db_invalid_legacy_generation_is_queued_instead_of_guessed() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database_at(false).await else {
        return;
    };
    seed(&pool).await;
    sqlx::query("UPDATE character_commands SET receipt_json=$1,state='TERMINAL'")
        .bind(receipt(3).replace(
            "\"recovery_generation\":\"3\"",
            "\"recovery_generation\":\"03\"",
        ))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(MIGRATIONS).execute(&pool).await.unwrap();
    let restore = Restore::new(pool.clone(), settings());
    assert!(matches!(
        restore.notice(NOTICE.as_bytes()).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        restore.queue().await.unwrap()[0].reason,
        "character_authority.restore_state_ambiguous"
    );
    cleanup(pool, admin, schema).await;
}

#[tokio::test]
async fn db_restore_receipt_with_one_connection() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some((pool, admin, schema)) = database_with_connections(true, 1).await else {
        return;
    };
    seed(&pool).await;
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        response(app(pool.clone()), RECEIPT_PATH, &receipt(3), Some(2)),
    )
    .await
    .unwrap();
    assert_eq!(response.0, StatusCode::OK);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM character_restore_receipts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    cleanup(pool, admin, schema).await;
    eprintln!(
        "db_restore_receipt_with_one_connection duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn db_restore_receipt_with_exhausted_pool() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some((pool, admin, schema)) = database_with_connections(true, 2).await else {
        return;
    };
    seed(&pool).await;
    // The original middleware consumes the last connection before entering
    // the receipt handler, which then waits for another connection forever.
    let held = pool.acquire().await.unwrap();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        response(app(pool.clone()), RECEIPT_PATH, &receipt(3), Some(2)),
    )
    .await
    .unwrap();
    assert_eq!(response.0, StatusCode::OK);
    drop(held);
    cleanup(pool, admin, schema).await;
    eprintln!(
        "db_restore_receipt_with_exhausted_pool duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn audit_a210_rate_admission_precedes_body_validation_v1_and_restore() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    for composite in [false, true] {
        let mut cs = command_settings();
        cs.requests_per_minute = 1;
        let mut rs = settings();
        rs.requests_per_minute = 1;
        let app = if composite {
            router(Restore::new(pool.clone(), rs), cs, identities(true))
        } else {
            commands::router(Commands::new(pool.clone(), cs), identities(true))
        };
        let path = "/internal/v1/game-auth/character-commands/pending";
        for path in [
            path,
            RECEIPT_PATH,
            "/internal/v1/game-auth/character-commands/read",
        ] {
            assert_eq!(
                response(app.clone(), path, "{", Some(2)).await.0,
                StatusCode::BAD_REQUEST
            );
            for body in ["{".to_owned(), "x".repeat(4096)] {
                assert_eq!(
                    response(app.clone(), path, &body, Some(2)).await.0,
                    StatusCode::TOO_MANY_REQUESTS
                );
            }
        }
        if composite {
            assert_eq!(
                response(app.clone(), PATH, "{", Some(1)).await.0,
                StatusCode::BAD_REQUEST
            );
            for body in ["{".to_owned(), "x".repeat(4096)] {
                assert_eq!(
                    response(app.clone(), PATH, &body, Some(1)).await.0,
                    StatusCode::TOO_MANY_REQUESTS
                );
            }
        }
    }
}

#[tokio::test]
async fn fx_store_after_ack() {
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    let restore = Restore::new(pool.clone(), settings());
    let ack = restore.notice(NOTICE.as_bytes()).await.unwrap();
    // Restore reads the four Store evidence tables before accepting a notice.
    sqlx::raw_sql(
        "CREATE TABLE store_operations(operation_id uuid PRIMARY KEY, state text NOT NULL,
             entitlement_id uuid NOT NULL DEFAULT uuidv7());
         CREATE TABLE store_fulfilment_units(entitlement_id uuid PRIMARY KEY, state text NOT NULL);
         CREATE TABLE store_receipts(operation_id uuid, receipt_id uuid, outcome text,
             recovery_generation numeric, superseded_by_restore_event_id uuid);
         CREATE TABLE store_reconcile_state(restore_event_id uuid, resolved_receipt_id uuid);
         WITH effect AS (
             INSERT INTO store_operations VALUES (uuidv7(), 'COMMITTED') RETURNING operation_id
         ) INSERT INTO store_receipts
             SELECT operation_id, uuidv7(), 'COMMITTED', 4, NULL FROM effect;",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(restore.notice(NOTICE.as_bytes()).await.unwrap(), ack);
    assert!(matches!(
        restore.notice(notice(4, 5).as_bytes()).await,
        Err(Error::Unavailable)
    ));
    // A refunded service keeps its receipt and its reopened refund request, and needs no exchange.
    sqlx::raw_sql(
        "INSERT INTO store_operations SELECT uuidv7(), 'REOPENED', entitlement_id FROM store_operations;
         INSERT INTO store_fulfilment_units SELECT DISTINCT entitlement_id, 'DELIVERED' FROM store_operations;",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(matches!(
        restore.notice(notice(4, 5).as_bytes()).await,
        Err(Error::Unavailable)
    ));
    sqlx::raw_sql("UPDATE store_fulfilment_units SET state='REFUNDED'")
        .execute(&pool)
        .await
        .unwrap();
    let accepted = restore.notice(notice(4, 5).as_bytes()).await.unwrap();
    assert!(accepted.contains("ACKNOWLEDGED"));
    cleanup(pool, admin, schema).await;
}

#[tokio::test]
async fn fx_closure_at_restored_generation() {
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    let restore = Restore::new(pool.clone(), settings());
    sqlx::raw_sql("CREATE TABLE plat3_closure_receipts(recovery_generation text); INSERT INTO plat3_closure_receipts VALUES ('3')").execute(&pool).await.unwrap();
    assert!(matches!(
        restore.notice(NOTICE.as_bytes()).await,
        Err(Error::Unavailable)
    ));
    assert!(
        restore
            .notice(notice(4, 5).as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );
    cleanup(pool, admin, schema).await;
}

#[tokio::test]
async fn r5_restore_refuses_generation_with_archived_closure_receipt() {
    let _guard = oteryn_db::test_support::global_lock_guard()
        .await
        .unwrap()
        .expect("PostgreSQL required");
    let (pool, admin, schema) = database().await.expect("PostgreSQL required");
    let restore = Restore::new(pool.clone(), settings());
    sqlx::raw_sql(
        "CREATE TABLE plat3_closure_receipts(recovery_generation text);
         INSERT INTO plat3_closure_receipts VALUES ('2');
         CREATE TABLE plat3_closure_receipt_conflicts(receipt bytea);
         INSERT INTO plat3_closure_receipt_conflicts
             VALUES (convert_to('{\"outcome\":\"COMMITTED\",\"recovery_generation\":\"3\"}','UTF8'))",
    )
    .execute(&pool).await.unwrap();
    assert!(matches!(
        restore.notice(NOTICE.as_bytes()).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_restore_notices")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    assert!(
        restore
            .notice(notice(4, 5).as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );
    cleanup(pool, admin, schema).await;
}

#[tokio::test]
async fn db_retired_create_leaves_room_for_v2_and_still_reconciles() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    seed_create(&pool, RETIRED_CREATE).await;
    let retired = Uuid::parse_str(OP).unwrap();
    let commands = Commands::new(
        pool.clone(),
        commands::Settings {
            max_pending: 1,
            ..command_settings()
        },
    );
    struct Eligible;
    impl AccountStateReader for Eligible {
        async fn state(&self, _: Uuid) -> AccountState {
            AccountState::Eligible
        }
    }
    let intent = Intent::Create {
        account_id: Uuid::now_v7(),
        world_id: Uuid::now_v7(),
        name: "Eldric".into(),
        sex: commands::Sex::Male,
        vocation: Some(commands::Vocation::Knight),
    };
    let decision = Uuid::now_v7();
    let current = commands
        .enqueue(&Eligible, decision, "current-create", intent.clone())
        .await
        .unwrap();
    assert_ne!(current.operation_id, retired);
    assert_eq!(
        commands
            .enqueue(&Eligible, decision, "current-create", intent.clone())
            .await
            .unwrap(),
        current
    );
    assert!(matches!(
        commands
            .enqueue(&Eligible, Uuid::now_v7(), "another-create", intent)
            .await,
        Err(commands::Error::BacklogFull)
    ));

    let exchange = app(pool.clone());
    let first = receipt(3);
    assert_eq!(
        response(exchange.clone(), RECEIPT_PATH, &first, Some(2))
            .await
            .0,
        StatusCode::OK
    );
    let event = wire::decode(NOTICE.as_bytes()).unwrap().id;
    for _ in 0..2 {
        assert_eq!(
            response(exchange.clone(), PATH, NOTICE, Some(1)).await,
            (StatusCode::SERVICE_UNAVAILABLE, String::new())
        );
    }
    let (notices, reopens, superseded): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM character_restore_notices),
                (SELECT count(*) FROM character_restore_reopens),
                (SELECT count(*) FROM character_restore_receipts WHERE superseded_at IS NOT NULL)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((notices, reopens, superseded), (0, 0, 0));
    assert_eq!(
        commands.status(retired).await.unwrap().receipt_json,
        Some(first.clone())
    );
    let alarms = Restore::new(pool.clone(), settings())
        .queue()
        .await
        .unwrap();
    assert_eq!(alarms.len(), 1);
    assert_eq!(alarms[0].event_id, Some(event));
    assert_eq!(alarms[0].operation_id, Some(retired));
    assert_eq!(
        alarms[0].reason,
        "character_authority.restore_retired_create_unavailable"
    );

    let queued: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM character_restore_queue WHERE restore_event_id=$1
                        AND operation_id=$2 AND reason='character_authority.restore_retired_create_unavailable')",
    ).bind(event).bind(retired).fetch_one(&pool).await.unwrap();
    assert!(queued);
    // Reproduce an already-committed reopen from before the exchange check.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation,reopened_count)
         VALUES ($1,$2,'00000000000000000004',1)",
    ).bind(event).bind(NOTICE).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO character_restore_reopens(restore_event_id,operation_id,superseded_receipt_id)
         SELECT $1,operation_id,id FROM character_restore_receipts WHERE operation_id=$2",
    )
    .bind(event)
    .bind(retired)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("UPDATE character_commands SET state='PENDING', receipt_json=NULL WHERE id=$1")
        .bind(retired)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Reconstruct the exchange from the persisted reopen before retrying.
    drop(exchange);
    let exchange = app(pool.clone());
    let pending = include_str!("../commands/fixtures/pending-request.json")
        .replace("oteryn:character-authority:primary", "oteryn-game-eu1");
    let retired_read = include_str!("../commands/fixtures/read-request.json")
        .replace("oteryn:character-authority:primary", "oteryn-game-eu1");
    let (status, list) = response(exchange.clone(), LIST_PATH, &pending, Some(2)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(list.contains(&current.operation_id.to_string()));
    assert!(!list.contains(OP));
    assert_eq!(
        response(exchange.clone(), READ_PATH, &retired_read, Some(2)).await,
        (StatusCode::NOT_FOUND, String::new())
    );
    assert_eq!(
        response(exchange.clone(), PATH, NOTICE, Some(1)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(commands.status(retired).await.unwrap().receipt_json, None);
    // The reopen superseded the first receipt. The refused notice replay must
    // preserve those exact bytes and leave the reopen awaiting replacement.
    let (retained, acknowledged, replaced): (String, bool, bool) = sqlx::query_as(
        "SELECT prior.receipt_json, n.acknowledged_at IS NOT NULL,
                r.new_receipt_id IS NOT NULL
         FROM character_restore_reopens r
         JOIN character_restore_notices n USING (restore_event_id)
         JOIN character_restore_receipts prior ON prior.id=r.superseded_receipt_id
         WHERE r.restore_event_id=$1 AND r.operation_id=$2
           AND prior.superseded_at IS NOT NULL",
    )
    .bind(event)
    .bind(retired)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(retained, first);
    assert!(!acknowledged);
    assert!(!replaced);

    // Game can still replace the receipt without a new intent.
    let replacement = receipt(4);
    assert_eq!(
        response(exchange.clone(), RECEIPT_PATH, &replacement, Some(2))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        response(exchange, PATH, NOTICE, Some(1)).await,
        (StatusCode::OK, wire::status(event, 1, 0))
    );
    let history: Vec<String> = sqlx::query_scalar(
        "SELECT receipt_json FROM character_restore_receipts WHERE operation_id=$1 ORDER BY id",
    )
    .bind(retired)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(history, [first, replacement]);
    assert_eq!(
        commands.status(retired).await.unwrap().intent_json,
        RETIRED_INTENT
    );
    cleanup(pool, admin, schema).await;
}

#[tokio::test]
async fn db_owner_sees_retired_create_awaiting_reconciliation() {
    use crate::create_web::{BrowserContext, Settings as WebSettings, router as web_router};
    use axum::Extension;
    use sha2::{Digest, Sha256};

    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    seed_create(&pool, RETIRED_CREATE).await;
    sqlx::raw_sql(concat!(
        include_str!("../../../../migrations/20261105155256_t03_accounts.sql"),
        include_str!(
            "../../../../migrations/20261105220209_accounts_native_security_generation.sql"
        ),
        include_str!("../../../../migrations/20261105220231_t22c_creation_policy.sql"),
        include_str!("../../../../migrations/20261105144852_t02_web_sessions.sql"),
        "ALTER TABLE web_sessions ADD COLUMN authorization_generation bigint;",
    ))
    .execute(&pool)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar("SELECT account_id FROM character_commands WHERE id=$1")
        .bind(Uuid::parse_str(OP).unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    let other = Uuid::now_v7();
    let session_hash = |id: Uuid| Sha256::digest(id.as_bytes()).to_vec();
    for id in [account, other] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES ($1,$2,'test-only','active','en')")
            .bind(id).bind(format!("{id}@example.invalid")).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,id,repeat('a',64),'test',now()+interval '30 minutes',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2")
            .bind(session_hash(id)).bind(id).execute(&pool).await.unwrap();
    }
    let app = web_router::<_, _, _, ()>(
        pool.clone(),
        WebSettings {
            enabled: true,
            commands: command_settings(),
        },
        move |account, _| async move {
            Ok(BrowserContext {
                account_id: Some(account),
                session_hash: Some(session_hash(account)),
                ..Default::default()
            })
        },
    );
    for (lang, message) in [
        ("en", "awaiting reconciliation"),
        ("pl", "oczekuje na uzgodnienie"),
    ] {
        let request = || {
            Request::get(format!("/{lang}/account/characters/requests/{OP}"))
                .body(Body::empty())
                .unwrap()
        };
        let owner = app
            .clone()
            .layer(Extension(account))
            .oneshot(request())
            .await
            .unwrap();
        assert_eq!(owner.status(), StatusCode::OK);
        let body = to_bytes(owner.into_body(), 65536).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains(message));
        assert_eq!(
            app.clone()
                .layer(Extension(other))
                .oneshot(request())
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    cleanup(pool, admin, schema).await;
}

#[tokio::test]
async fn db_missing_intent_receipt_alarms_once_after_validation() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database_with_connections(true, 1).await else {
        return;
    };
    let exchange = app(pool.clone());
    let restore = Restore::new(pool.clone(), settings());
    let raw = receipt(3);
    for (body, peer, expected) in [
        (raw.clone(), None, StatusCode::UNAUTHORIZED),
        (raw.clone(), Some(1), StatusCode::UNAUTHORIZED),
        (
            raw.replace("oteryn-game-eu1", "other-game"),
            Some(2),
            StatusCode::UNAUTHORIZED,
        ),
        (
            raw.replace("CHAR_CMD_OK", "INVALID"),
            Some(2),
            StatusCode::BAD_REQUEST,
        ),
        (format!("{raw}\n"), Some(2), StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(
            response(exchange.clone(), RECEIPT_PATH, &body, peer).await,
            (expected, String::new())
        );
    }
    assert!(restore.queue().await.unwrap().is_empty());

    for _ in 0..2 {
        assert_eq!(
            response(exchange.clone(), RECEIPT_PATH, &raw, Some(2)).await,
            (StatusCode::NOT_FOUND, String::new())
        );
    }
    let queued = restore.queue().await.unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].operation_id, Some(Uuid::parse_str(OP).unwrap()));
    assert_eq!(queued[0].event_id, None);
    assert_eq!(queued[0].account_id, None);
    assert_eq!(
        queued[0].reason,
        "character_authority.command_receipt_without_intent"
    );
    cleanup(pool, admin, schema).await;
}

#[tokio::test]
async fn round2_v1_restore_without_services_exchange() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (pool, admin, schema) = database().await.expect("test PostgreSQL required");
    seed(&pool).await;
    let compose = |identities| {
        crate::services::router_with_restore(
            crate::services::Services::new(pool.clone(), crate::services::Settings::default()),
            settings(),
            None,
            None,
            command_settings(),
            identities,
        )
    };
    let app = compose(identities(true)).await;
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &receipt(3), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    let refused = compose(identities(false)).await;
    assert_eq!(
        response(refused, PATH, NOTICE, Some(1)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let event = wire::decode(NOTICE.as_bytes()).unwrap().id;
    assert_eq!(
        response(app.clone(), PATH, NOTICE, Some(1)).await,
        (StatusCode::OK, wire::status(event, 1, 1))
    );

    let pending = include_str!("../commands/fixtures/pending-request.json")
        .replace("oteryn:character-authority:primary", "oteryn-game-eu1");
    let read = include_str!("../commands/fixtures/read-request.json")
        .replace("oteryn:character-authority:primary", "oteryn-game-eu1");
    let missing_read = read.replace(OP, &Uuid::now_v7().to_string());
    assert_eq!(
        response(app.clone(), READ_PATH, &missing_read, Some(2))
            .await
            .0,
        StatusCode::NOT_FOUND,
    );
    let (status, list) = response(app.clone(), LIST_PATH, &pending, Some(2)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(list.contains(OP));
    assert_eq!(
        response(app.clone(), READ_PATH, &read, Some(2)).await,
        (StatusCode::OK, CURRENT_CREATE.to_owned())
    );
    assert_eq!(
        response(app.clone(), READ_PATH, &read, Some(1)).await,
        (StatusCode::UNAUTHORIZED, String::new())
    );
    assert_eq!(
        response(app.clone(), READ_PATH, "{}", Some(2)).await,
        (StatusCode::BAD_REQUEST, String::new())
    );
    let replacement = receipt(4);
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &replacement, Some(2))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        response(app, PATH, NOTICE, Some(1)).await,
        (StatusCode::OK, wire::status(event, 1, 0))
    );
    let settled = Commands::new(pool.clone(), command_settings())
        .status(Uuid::parse_str(OP).unwrap())
        .await
        .unwrap();
    assert_eq!(settled.receipt_json.as_deref(), Some(replacement.as_str()));
    cleanup(pool, admin, schema).await;
}

#[tokio::test]
async fn round2_v1_poll_budget_preserves_receipt_and_other_publisher() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (pool, admin, schema) = database().await.expect("test PostgreSQL required");
    seed(&pool).await;
    let identities = Arc::new(
        IdentityMap::new(
            [2, 4]
                .into_iter()
                .map(|peer| Binding {
                    identity: Identity::spki_sha256([peer; 32]),
                    group: commands::GROUP.into(),
                })
                .collect(),
        )
        .unwrap(),
    );
    let app = router(
        Restore::new(pool.clone(), settings()),
        commands::Settings {
            requests_per_minute: 1,
            ..command_settings()
        },
        identities,
    );
    let path = "/internal/v1/game-auth/character-commands/pending";
    let pending = include_str!("../commands/fixtures/pending-request.json")
        .replace("oteryn:character-authority:primary", "oteryn-game-eu1");
    for (peer, status) in [
        (Some(3), StatusCode::UNAUTHORIZED),
        (Some(2), StatusCode::OK),
        (Some(2), StatusCode::TOO_MANY_REQUESTS),
        (Some(4), StatusCode::OK),
    ] {
        assert_eq!(response(app.clone(), path, &pending, peer).await.0, status);
    }
    assert_eq!(
        response(app.clone(), RECEIPT_PATH, &receipt(3), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        response(app, RECEIPT_PATH, "{", Some(4)).await.0,
        StatusCode::BAD_REQUEST
    );
    cleanup(pool, admin, schema).await;
}

#[tokio::test]
async fn db_v1_restore_retry_requires_the_mounted_exchange() {
    use crate::services;
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (pool, admin, schema) = database().await.expect("PostgreSQL fixture required");
    seed(&pool).await;
    let mount = |services_enabled, v1_enabled| {
        services::router_with_restore(
            services::Services::new(
                pool.clone(),
                services::Settings {
                    exchange_enabled: services_enabled,
                    command_authority: settings().source_authority,
                    ..services::Settings::default()
                },
            ),
            settings(),
            None,
            None,
            commands::Settings {
                enabled: v1_enabled,
                ..command_settings()
            },
            identities(true),
        )
    };
    let on = mount(true, false).await;
    let event = wire::decode(NOTICE.as_bytes()).unwrap().id;
    assert_eq!(
        response(on.clone(), RECEIPT_PATH, &receipt(3), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    let reconciling = (StatusCode::OK, wire::status(event, 1, 1));
    assert_eq!(response(on, PATH, NOTICE, Some(1)).await, reconciling);

    let off = mount(false, false).await;
    assert_eq!(
        response(off.clone(), RECEIPT_PATH, &receipt(4), Some(2))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        response(off.clone(), PATH, NOTICE, Some(2)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        response(off.clone(), PATH, "{}", Some(1)).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        response(off, PATH, NOTICE, Some(1)).await,
        (StatusCode::SERVICE_UNAVAILABLE, String::new())
    );
    let queue = Restore::new(pool.clone(), settings())
        .queue()
        .await
        .unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].event_id, Some(event));
    assert_eq!(
        queue[0].reason,
        "character_authority.restore_notice_exchange_unavailable"
    );

    let v1_only = mount(false, true).await;
    assert_eq!(
        response(v1_only.clone(), PATH, NOTICE, Some(1)).await,
        reconciling
    );
    assert_eq!(
        response(v1_only.clone(), RECEIPT_PATH, &receipt(4), Some(2))
            .await
            .0,
        StatusCode::OK
    );
    let ack = (StatusCode::OK, wire::status(event, 1, 0));
    assert_eq!(response(v1_only, PATH, NOTICE, Some(1)).await, ack);
    assert_eq!(
        response(mount(false, false).await, PATH, NOTICE, Some(1)).await,
        ack
    );
    let saved: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM character_restore_receipts),
                (SELECT count(*) FROM character_restore_reopens WHERE new_receipt_id IS NOT NULL)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(saved, (2, 1));
    cleanup(pool, admin, schema).await;
}
