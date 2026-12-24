#![allow(clippy::unwrap_used, clippy::panic)]
//! Create intent v3 (no vocation) against `docs/contracts/fixtures/character-create-v3`,
//! byte for byte through the real serializer and validator.
use super::tests::{Accounts, cleanup, create, database, identities, response, settings};
use super::*;
use axum::http::StatusCode;
use oteryn_internal_api::canonical::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::PathBuf};

const REJECTED: &str = include_str!("fixtures/rejected-receipt.json");

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../docs/contracts/fixtures/character-create-v3")
}
fn vocationless() -> Settings {
    Settings {
        vocationless_enabled: true,
        ..settings()
    }
}
fn without_vocation() -> Intent {
    let mut intent = create();
    if let Intent::Create { vocation, .. } = &mut intent {
        *vocation = None;
    }
    intent
}
fn reserialize(v: &Value) -> String {
    let id = |k| Uuid::parse_str(wire::get(v, k).unwrap()).unwrap();
    let number = |k| wire::get(v, k).unwrap().parse::<i64>().unwrap();
    let intent = Intent::Create {
        account_id: id("account_id"),
        world_id: id("target_world_id"),
        name: wire::get(v, "requested_name").unwrap().into(),
        sex: Sex::parse(wire::get(v, "requested_sex").unwrap()).unwrap(),
        vocation: None,
    };
    intent.validate().unwrap();
    wire::intent(
        intent.command(),
        id("issuer_decision_id"),
        number("source_revision"),
        id("operation_id"),
        wire::binding(&intent),
        number("issued_at_source"),
        number("expires_at_source"),
    )
    .unwrap()
}

#[test]
fn create_v3_fixtures_match_serializer_and_validator() {
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root().join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["contract_version"], 3);
    let members: Vec<&str> = manifest["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert_eq!(members, wire::CREATE_V3_MEMBERS);
    let mut listed = BTreeSet::new();
    let mut sexes = BTreeSet::new();
    let mut rejected = 0;
    for entry in manifest["files"].as_array().unwrap() {
        let name = entry["file"].as_str().unwrap();
        let raw = std::fs::read(root().join(name)).unwrap();
        assert_eq!(raw.len() as u64, entry["bytes"].as_u64().unwrap(), "{name}");
        let digest: String = Sha256::digest(&raw)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(digest, entry["sha256"].as_str().unwrap(), "{name}");
        assert!(listed.insert(name.to_owned()), "{name}");
        match entry["expected"].as_str().unwrap() {
            "accepted" => {
                let v = wire::create_intent(&raw).unwrap();
                assert_eq!(reserialize(&v).as_bytes(), raw.as_slice(), "{name}");
                sexes.insert(wire::get(&v, "requested_sex").unwrap().to_owned());
            }
            "rejected" => {
                assert!(wire::create_intent(&raw).is_err(), "{name}");
                rejected += 1;
            }
            other => panic!("{name}: {other}"),
        }
    }
    let on_disk: BTreeSet<String> = std::fs::read_dir(root())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != "manifest.json" && n != "README.md")
        .collect();
    assert_eq!(listed, on_disk, "every vector is listed once");
    assert_eq!(sexes, Sex::ALL.map(|s| s.wire().to_owned()).into());
    assert_eq!(rejected, 6);
}

#[test]
fn vocation_mode_mismatch_is_a_create_only_refusal() {
    let refused = REJECTED.replace(
        "CHAR_CMD_NAME_UNAVAILABLE",
        "CHAR_CMD_VOCATION_MODE_MISMATCH",
    );
    assert_ne!(refused, REJECTED);
    assert!(wire::receipt(refused.as_bytes()).is_ok());
    assert!(wire::receipt(refused.replace(CREATE, TRANSFER).as_bytes()).is_err());
}

#[tokio::test]
async fn missing_vocation_is_refused_before_storage_while_the_feature_is_off() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unreachable")
        .unwrap();
    assert!(matches!(
        Commands::new(pool, settings())
            .enqueue(
                &Accounts(AccountState::Eligible),
                Uuid::now_v7(),
                "key",
                without_vocation()
            )
            .await,
        Err(Error::Unavailable)
    ));
}

#[tokio::test]
async fn db_v3_is_listed_and_read_in_its_own_version() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, admin, schema)) = database().await else {
        return;
    };
    let commands = Commands::new(pool.clone(), vocationless());
    let eligible = Accounts(AccountState::Eligible);
    let decision = Uuid::now_v7();
    commands
        .enqueue(&eligible, decision, "key", without_vocation())
        .await
        .unwrap();
    // The same request with a vocation is another decision, never a converted one.
    assert!(matches!(
        commands.enqueue(&eligible, decision, "key", create()).await,
        Err(Error::Conflict)
    ));
    let (operation, raw): (Uuid, String) =
        sqlx::query_as("SELECT id,intent_json FROM character_commands")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(raw.starts_with("{\"contract_version\":3,"));
    assert!(!raw.contains("requested_vocation"));
    wire::create_intent(raw.as_bytes()).unwrap();
    let app = router(commands, identities());
    let (status, listed) = response(
        app.clone(),
        "pending",
        include_str!("fixtures/pending-request.json"),
        Some(1),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(listed.contains(&operation.to_string()));
    let read = include_str!("fixtures/read-request.json").replace(
        "0192a000-0000-7000-8000-000000000001",
        &operation.to_string(),
    );
    assert_eq!(
        response(app, "read", &read, Some(1)).await,
        (StatusCode::OK, raw)
    );
    cleanup(pool, admin, schema).await;
}
