use oteryn_world::catalog::{
    Error, Fence, RetryPolicy, Source, refresh_source_in_background, verify,
};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

#[path = "support/catalog.rs"]
mod catalog_fixture;
use catalog_fixture::{Fixture, emit};

// Game 42496a6650d60f7387fe44d6ab89a84394c70f21,
// tools/game-platform-catalog/fixtures/supported-native-input.json (whitespace only reflow).
const GAME_SAMPLE: &str = r#"{
  "authority_epoch": "preproduction-unallocated",
  "capability_manifest": [
    {"capability_id":"achievement","support":"unsupported"},
    {"capability_id":"creature","support":"supported"},
    {"capability_id":"creature_loot","support":"supported"},
    {"capability_id":"item","support":"supported"},
    {"capability_id":"npc","support":"supported"},
    {"capability_id":"npc_shop","support":"supported"},
    {"capability_id":"quest","support":"unsupported"},
    {"capability_id":"spell","support":"unsupported"}
  ],
  "completeness_manifest": [
    {"capability_id":"achievement","state":"unknown"},
    {"capability_id":"creature","state":"partial"},
    {"capability_id":"creature_loot","state":"partial"},
    {"capability_id":"item","state":"partial"},
    {"capability_id":"npc","state":"partial"},
    {"capability_id":"npc_shop","state":"partial"},
    {"capability_id":"quest","state":"unknown"},
    {"capability_id":"spell","state":"unknown"}
  ],
  "content_profile_id": "oteryn:profile.public-content-view-v1",
  "entities": [
    {"capability_id":"creature","content_key":"oteryn:creature.abyssador",
      "data":{"armor":15,"definition_revision":"definition-r1",
        "experience":400000,"health":350000,"name":"Abyssador","payload_revision":1,
        "resistances":[
          {"damage_type":"death","percent":{"denominator":1,"numerator":15}},
          {"damage_type":"earth","percent":{"denominator":1,"numerator":100}},
          {"damage_type":"energy","percent":{"denominator":1,"numerator":15}},
          {"damage_type":"fire","percent":{"denominator":1,"numerator":15}},
          {"damage_type":"ice","percent":{"denominator":1,"numerator":15}},
          {"damage_type":"physical","percent":{"denominator":1,"numerator":10}}
        ],"speed":230},
      "type":"creature"},
    {"capability_id":"item","content_key":"oteryn:item.tibia.i1000","data":{"definition_revision":"definition-r1","materializable":false,"name":"dry grass","payload_revision":1,"stack_class":"Unknown"},"type":"item"},
    {"capability_id":"item","content_key":"oteryn:item.tibia.i16155","data":{"definition_revision":"definition-r1","materializable":false,"name":"decorative ribbon","payload_revision":1,"stack_class":"Unknown"},"type":"item"},
    {"capability_id":"item","content_key":"oteryn:item.tibia.i22516","data":{"definition_revision":"definition-r1","materializable":false,"name":"silver token","payload_revision":1,"stack_class":"Unknown"},"type":"item"},
    {"capability_id":"item","content_key":"oteryn:item.tibia.i22518","data":{"definition_revision":"definition-r1","materializable":false,"name":"Fireheart cuirass","payload_revision":1,"stack_class":"Unknown"},"type":"item"},
    {"capability_id":"npc","content_key":"oteryn:npc.cledwyn","data":{"definition_revision":"definition-r1","payload_revision":1},"type":"npc"}
  ],
  "generated_at": "2026-11-22T12:16:38Z",
  "relations": [
    {"capability_id":"creature_loot","data":{"algorithm":"IndependentBernoulliPpm","max_count":1,"min_count":1,"payload_revision":1,"probability_ppm":27540},"relation_key":"oteryn:creature.abyssador.loot.0","source":"oteryn:creature.abyssador","target":"oteryn:item.tibia.i16155","type":"creature_loot"},
    {"capability_id":"npc_shop","data":{"count":null,"currency":"oteryn:item.tibia.i22516","direction":"SellToPlayer","payload_revision":1,"sub_type":null,"unit_price":100},"relation_key":"oteryn:npc.cledwyn.shop.oteryn.service.trade.cledwyn.row.0","source":"oteryn:npc.cledwyn","target":"oteryn:item.tibia.i22518","type":"npc_shop"}
  ],
  "required_capabilities": [],
  "ruleset_id": "oteryn:ruleset.public-catalog-candidate",
  "source_revision": "3e09916423181c795c829eca5e5414dde3f29a3e",
  "tombstones": []
}"#;

fn sample() -> Result<Value, serde_json::Error> {
    serde_json::from_str(GAME_SAMPLE)
}

fn fence(artifact: &Fixture) -> Fence {
    Fence {
        source_revision: artifact.text("source_revision"),
        authority_epoch: artifact.text("authority_epoch"),
        ruleset_id: artifact.text("ruleset_id"),
        content_profile_id: artifact.text("content_profile_id"),
        snapshot_id: artifact.text("snapshot_id"),
    }
}

#[test]
fn pinned_game_sample_passes_offline_verification() -> Result<(), Box<dyn std::error::Error>> {
    let artifact = emit(sample()?);
    // Byte hash from the pinned Game producer's produce + verify commands.
    assert_eq!(
        artifact.sha256(),
        "1189208acc272e5d84c9269781e36a3b93213ff9ffad3449385b61ac1664ceba"
    );
    let candidate = verify(&artifact.bytes, &artifact.sidecar, &fence(&artifact))?;
    assert_eq!(candidate.snapshot_id(), artifact.text("snapshot_id"));
    assert_eq!(
        candidate.require_complete(&["item"]),
        Err(Error::UnsupportedCapability)
    );
    Ok(())
}

#[test]
fn malformed_worldproject_payloads_fail_with_matching_digests()
-> Result<(), Box<dyn std::error::Error>> {
    let sample = sample()?;
    // None removes the field. JSON null tests its distinct wire meaning.
    let cases = [
        ("/authority_epoch", Some(json!("production-epoch"))),
        ("/completeness_manifest/3/state", Some(json!("unknown"))),
        ("/entities/0/data/payload_revision", Some(json!(2))),
        ("/entities/1/data/payload_revision", None),
        ("/relations/0/data/payload_revision", Some(json!(2))),
        ("/entities/1/data/attack", Some(json!(7))),
        ("/entities/5/data/name", Some(json!("Unexpected NPC name"))),
        ("/entities/1/data/materializable", Some(json!(true))),
        ("/entities/1/data/materializable", Some(json!(0))),
        ("/entities/1/data/stack_class", Some(json!("Stackable"))),
        ("/entities/1/data/name", Some(json!("é".repeat(24)))),
        ("/entities/1/data/name", Some(Value::Null)),
        ("/entities/5/data/definition_revision", Some(json!(""))),
        (
            "/entities/5/data/definition_revision",
            Some(json!("a".repeat(513))),
        ),
        (
            "/entities/5/data/definition_revision",
            Some(json!("definition-TEST-r1")),
        ),
        ("/entities/0/data/health", Some(json!(0))),
        ("/entities/0/data/experience", Some(json!(-1))),
        ("/entities/0/data/speed", Some(json!(4_294_967_296_i64))),
        ("/entities/0/data/armor", Some(Value::Null)),
        (
            "/entities/0/data/resistances/0/percent/denominator",
            Some(json!(0)),
        ),
        (
            "/entities/0/data/resistances/0/percent/denominator",
            Some(json!(5)),
        ),
        ("/entities/0/data/resistances/0/extra", Some(json!(true))),
        (
            "/entities/0/data/resistances/0/damage_type",
            Some(json!("earth")),
        ),
        (
            "/entities/0/data/immunities",
            Some(json!(["fire", "earth"])),
        ),
        ("/entities/0/data/immunities", Some(json!(["ice", "ice"]))),
        ("/entities/0/data/name", Some(json!("Abyssador\u{0085}"))),
        ("/entities/5/type", Some(json!("vendor"))),
        (
            "/relations/0/data/algorithm",
            Some(json!("IndependentBernoulliPercent")),
        ),
        ("/relations/0/data/min_count", Some(json!(0))),
        (
            "/relations/0/data/max_count",
            Some(json!(4_294_967_296_i64)),
        ),
        ("/relations/0/data/max_count", Some(json!(0))),
        ("/relations/0/data/probability_ppm", Some(json!(1_000_001))),
        (
            "/relations/0/relation_key",
            Some(json!("oteryn:creature.abyssador.loot.00")),
        ),
        ("/relations/0/source", Some(json!("oteryn:npc.cledwyn"))),
        ("/relations/0/target", Some(Value::Null)),
        (
            "/relations/1/target",
            Some(json!("oteryn:creature.abyssador")),
        ),
        ("/relations/1/data/direction", Some(json!("Sell"))),
        ("/relations/1/data/unit_price", Some(json!(-1))),
        ("/relations/1/data/count", Some(json!(0))),
        ("/relations/1/data/count", None),
        ("/relations/1/data/sub_type", Some(json!(65_536))),
        ("/relations/1/data/currency", None),
        (
            "/relations/1/data/currency",
            Some(json!("oteryn:item.absent")),
        ),
        (
            "/relations/1/data/currency",
            Some(json!("oteryn:npc.cledwyn")),
        ),
    ];
    let mut accepted = Vec::new();
    for (path, replacement) in cases {
        let mut input = sample.clone();
        let (parent, field) = path.rsplit_once('/').ok_or("invalid test path")?;
        let fields = input
            .pointer_mut(parent)
            .and_then(Value::as_object_mut)
            .ok_or("test path must name an object")?;
        match replacement {
            Some(value) => {
                fields.insert(field.into(), value);
            }
            None => {
                assert!(fields.remove(field).is_some());
            }
        }
        let artifact = emit(input);
        let result = verify(&artifact.bytes, &artifact.sidecar, &fence(&artifact));
        if !matches!(result, Err(Error::InvalidInput)) {
            accepted.push((path, result.err()));
        }
    }
    assert!(
        accepted.is_empty(),
        "expected invalid input for {accepted:?}"
    );
    Ok(())
}

/// Platform-owned vector (not a Game export): the sample plus one spell of each
/// carrier. Entities stay sorted by type then key.
fn spell_sample() -> Result<Value, serde_json::Error> {
    let mut input = sample()?;
    input["capability_manifest"][7]["support"] = "supported".into();
    input["completeness_manifest"][7]["state"] = "complete".into();
    let spells = [
        json!({"type":"spell","capability_id":"spell","content_key":"oteryn:spell.light_healing",
            "data":{"payload_revision":1,"definition_revision":"definition-r1","name":"Light Healing",
                "carrier":"instant","words":"exura","vocations":["druid","paladin"],"level":8,
                "mana":20,"soul":0,"cooldown_ms":1000,"premium":false,"wheel_unlock":false,
                "groups":[{"group":"healing","cooldown_ms":1000},{"group":"focus","cooldown_ms":0}]}}),
        json!({"type":"spell","capability_id":"spell","content_key":"oteryn:spell.rune.sudden_death",
            "data":{"payload_revision":1,"definition_revision":"definition-r1","name":"Sudden Death",
                "carrier":"rune","magic_level":15,"vocations":["sorcerer"],"level":45,"soul":5,
                "cooldown_ms":4_294_967_295_i64,"premium":true,"wheel_unlock":false,
                "groups":[{"group":"attack","cooldown_ms":2000}]}}),
    ];
    if let Some(entities) = input["entities"].as_array_mut() {
        entities.extend(spells);
    }
    Ok(input)
}

#[test]
fn spell_payload_accepts_instant_and_rune() -> Result<(), Box<dyn std::error::Error>> {
    let artifact = emit(spell_sample()?);
    let candidate = verify(&artifact.bytes, &artifact.sidecar, &fence(&artifact))?;
    assert_eq!(candidate.require_complete(&["spell"]), Ok(()));
    Ok(())
}

#[test]
fn spell_payload_refusals() -> Result<(), Box<dyn std::error::Error>> {
    let sample = spell_sample()?;
    // Entity 6 is the instant spell, 7 the rune. None removes the field.
    let cases = [
        ("/entities/6/data/price", Some(json!(100))),
        ("/entities/6/data/formula", Some(json!("x"))),
        ("/entities/6/data/power", Some(json!(1))),
        ("/entities/6/data/payload_revision", Some(json!(2))),
        ("/entities/6/data/definition_revision", None),
        ("/entities/6/data/name", None),
        ("/entities/6/data/name", Some(json!(""))),
        ("/entities/6/data/name", Some(json!("n".repeat(257)))),
        ("/entities/6/data/carrier", None),
        ("/entities/6/data/carrier", Some(json!("conjure"))),
        ("/entities/6/data/carrier", Some(json!("rune"))),
        ("/entities/7/data/carrier", Some(json!("instant"))),
        (
            "/entities/6/content_key",
            Some(json!("oteryn:spell.rune.light")),
        ),
        ("/entities/6/content_key", Some(json!("oteryn:spell."))),
        (
            "/entities/7/content_key",
            Some(json!("oteryn:spell.sudden_death")),
        ),
        ("/entities/6/data/words", None),
        ("/entities/6/data/words", Some(json!(" exura"))),
        ("/entities/6/data/magic_level", Some(json!(1))),
        ("/entities/7/data/magic_level", None),
        (
            "/entities/7/data/magic_level",
            Some(json!(4_294_967_296_i64)),
        ),
        ("/entities/6/data/groups", Some(json!(["healing"]))),
        ("/entities/7/data/words", Some(json!("adori"))),
        ("/entities/6/data/vocations", None),
        ("/entities/6/data/vocations", Some(json!([]))),
        (
            "/entities/6/data/vocations",
            Some(json!(["paladin", "druid"])),
        ),
        (
            "/entities/6/data/vocations",
            Some(json!(["druid", "druid"])),
        ),
        ("/entities/6/data/vocations", Some(json!([1]))),
        ("/entities/6/data/level", None),
        ("/entities/6/data/level", Some(json!(-1))),
        ("/entities/6/data/level", Some(json!("8"))),
        ("/entities/6/data/soul", None),
        ("/entities/6/data/soul", Some(json!(4_294_967_296_i64))),
        ("/entities/6/data/mana", Some(Value::Null)),
        ("/entities/6/data/mana", Some(json!(-1))),
        ("/entities/6/data/cooldown_ms", None),
        (
            "/entities/6/data/cooldown_ms",
            Some(json!(4_294_967_296_i64)),
        ),
        ("/entities/6/data/premium", None),
        ("/entities/6/data/premium", Some(json!(0))),
        ("/entities/6/data/wheel_unlock", Some(json!("no"))),
        ("/entities/6/data/groups", None),
        ("/entities/6/data/groups", Some(json!([]))),
        (
            "/entities/6/data/groups",
            Some(json!([{"group":"healing","cooldown_ms":1},{"group":"healing","cooldown_ms":2}])),
        ),
        ("/entities/6/data/groups/0/cooldown_ms", None),
        ("/entities/6/data/groups/0/cooldown_ms", Some(json!(-1))),
        ("/entities/6/data/groups/0/extra", Some(json!(true))),
    ];
    refuse_each(&sample, &cases)
}

/// Every case breaks one member of a valid sample; None removes it.
fn refuse_each(
    sample: &Value,
    cases: &[(&str, Option<Value>)],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut accepted = Vec::new();
    for (path, replacement) in cases {
        let mut input = sample.clone();
        let (parent, field) = path.rsplit_once('/').ok_or("invalid test path")?;
        let fields = input
            .pointer_mut(parent)
            .and_then(Value::as_object_mut)
            .ok_or("test path must name an object")?;
        match replacement {
            Some(value) => {
                fields.insert(field.into(), value.clone());
            }
            None => {
                assert!(fields.remove(field).is_some());
            }
        }
        // A renamed key must keep the envelope order, so only the payload refuses it.
        if let Some(entities) = input["entities"].as_array_mut() {
            entities.sort_by_key(|e| (e["type"].to_string(), e["content_key"].to_string()));
        }
        let artifact = emit(input);
        let result = verify(&artifact.bytes, &artifact.sidecar, &fence(&artifact));
        if !matches!(result, Err(Error::InvalidInput)) {
            accepted.push((path, replacement, result.err()));
        }
    }
    assert!(
        accepted.is_empty(),
        "expected invalid input for {accepted:?}"
    );
    Ok(())
}

/// Platform-owned vector (not a Game export): the sample plus the ninth capability,
/// with one town that has no area and one whose area slug differs from its name.
fn town_sample() -> Result<Value, serde_json::Error> {
    let mut input = sample()?;
    for (manifest, state) in [
        (
            "capability_manifest",
            json!({"capability_id":"town","support":"supported"}),
        ),
        (
            "completeness_manifest",
            json!({"capability_id":"town","state":"complete"}),
        ),
    ] {
        if let Some(entries) = input[manifest].as_array_mut() {
            entries.push(state);
        }
    }
    let towns = [
        json!({"type":"town","capability_id":"town","content_key":"oteryn:town.dawnport_tutorial",
            "data":{"payload_revision":1,"definition_revision":"definition-r1","town_id":0,
                "name":"Dawnport Tutorial"}}),
        json!({"type":"town","capability_id":"town","content_key":"oteryn:town.newhaven",
            "data":{"payload_revision":1,"definition_revision":"definition-r1","town_id":65535,
                "name":"Newhaven","area_key":"oteryn:content.area.subregion.island_port"}}),
    ];
    if let Some(entities) = input["entities"].as_array_mut() {
        entities.extend(towns);
    }
    Ok(input)
}

#[test]
fn town_payload_joins_the_profile_without_refusing_older_exports()
-> Result<(), Box<dyn std::error::Error>> {
    let artifact = emit(town_sample()?);
    let candidate = verify(&artifact.bytes, &artifact.sidecar, &fence(&artifact))?;
    assert_eq!(candidate.require_complete(&["town"]), Ok(()));

    // `town` alone may be absent; every other capability must still be stated.
    let older = emit(sample()?);
    verify(&older.bytes, &older.sidecar, &fence(&older))?;
    for mut input in [sample()?, town_sample()?] {
        for manifest in ["capability_manifest", "completeness_manifest"] {
            if let Some(entries) = input[manifest].as_array_mut() {
                entries.retain(|entry| entry["capability_id"] != "quest");
            }
        }
        let artifact = emit(input);
        assert_eq!(
            verify(&artifact.bytes, &artifact.sidecar, &fence(&artifact)).err(),
            Some(Error::InvalidInput)
        );
    }
    Ok(())
}

#[test]
fn town_payload_refusals() -> Result<(), Box<dyn std::error::Error>> {
    // Entity 6 has no area, 7 names one.
    refuse_each(
        &town_sample()?,
        &[
            ("/entities/6/data/payload_revision", Some(json!(2))),
            ("/entities/6/data/definition_revision", None),
            ("/entities/6/data/position", Some(json!([1, 2, 7]))),
            ("/entities/6/content_key", Some(json!("oteryn:town."))),
            (
                "/entities/6/content_key",
                Some(json!("oteryn:content.area.city.thais")),
            ),
            ("/entities/6/data/town_id", None),
            ("/entities/6/data/town_id", Some(json!(-1))),
            ("/entities/6/data/town_id", Some(json!(65_536))),
            ("/entities/6/data/town_id", Some(json!("1"))),
            ("/entities/6/data/town_id", Some(json!(65_535))),
            ("/entities/6/data/name", None),
            ("/entities/6/data/name", Some(json!(""))),
            ("/entities/6/data/name", Some(json!(" Thais"))),
            ("/entities/6/data/name", Some(json!("n".repeat(257)))),
            ("/entities/6/data/name", Some(json!("Newhaven"))),
            ("/entities/6/data/area_key", Some(Value::Null)),
            (
                "/entities/6/data/area_key",
                Some(json!("oteryn:content.area.subregion.island_port")),
            ),
            (
                "/entities/7/data/area_key",
                Some(json!("oteryn:content.area.city.")),
            ),
            (
                "/entities/7/data/area_key",
                Some(json!("oteryn:content.area.island.port")),
            ),
            (
                "/entities/7/data/area_key",
                Some(json!("oteryn:content.area.city.port.hope")),
            ),
            ("/entities/7/data/area_key", Some(json!("newhaven"))),
        ],
    )
}

#[tokio::test]
async fn matching_retained_publication_must_pass_current_payload_validation()
-> Result<(), Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!(
            "SKIPPED retained catalog payload PostgreSQL test: PORTAL_TEST_DATABASE_URL unset"
        );
        return Ok(());
    };
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("catalog_payload_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&db)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&db)
        .await?;
    oteryn_db::migrate(&db).await?;

    // Seed the rows an older verifier could have retained and published.
    let mut input = sample()?;
    input["completeness_manifest"][3]["state"] = json!("complete");
    input["entities"][1]["data"]["payload_revision"] = json!(2);
    let artifact = emit(input);
    let directory = tempfile::tempdir()?;
    let source = Source::local(
        directory.path().join("absent.json"),
        fence(&artifact),
        artifact.sha256(),
    );
    let fence = &source.fence;
    let version = Uuid::now_v7();
    sqlx::query("INSERT INTO world_catalog_candidates(snapshot_id,artifact_sha256,source_revision,authority_epoch,ruleset_id,content_profile_id,artifact) VALUES($1,$2,$3,$4,$5,$6,$7)")
        .bind(&fence.snapshot_id).bind(&source.expected_sha256).bind(&fence.source_revision)
        .bind(&fence.authority_epoch).bind(&fence.ruleset_id).bind(&fence.content_profile_id)
        .bind(&artifact.bytes).execute(&db).await?;
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES($1,$2,'ready')")
        .bind(version)
        .bind(&fence.source_revision)
        .execute(&db)
        .await?;
    sqlx::query("INSERT INTO world_catalog_versions(snapshot_id,version_id,capabilities) VALUES($1,$2,ARRAY['item'])")
        .bind(&fence.snapshot_id).bind(version).execute(&db).await?;
    sqlx::query("UPDATE world_catalog_publication SET snapshot_id=$1,configured_snapshot_id=$1,authority_epoch=$2 WHERE singleton")
        .bind(&fence.snapshot_id).bind(&fence.authority_epoch).execute(&db).await?;

    let ready = Arc::new(AtomicBool::new(true));
    let result = refresh_source_in_background(
        db.clone(),
        source,
        true,
        RetryPolicy::new(1, 1, 1)?,
        ready.clone(),
    )
    .await?;
    oteryn_db::test_support::drop_fixture_schema(&db, &schema).await?;
    assert_eq!(result, Err(Error::InvalidInput));
    assert!(!ready.load(Ordering::Acquire));
    Ok(())
}
