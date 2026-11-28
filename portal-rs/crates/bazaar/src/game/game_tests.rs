#![allow(clippy::unwrap_used, clippy::panic)]
use super::*;
use crate::{AccountState, Accounts};
use sqlx::{PgConnection, postgres::PgPoolOptions};
use uuid::Uuid;
const HOLD: &str = include_str!("fixtures/hold.json");
const SNAPSHOT: &str = include_str!("fixtures/snapshot.json");
fn uid(suffix: &str) -> Uuid {
    Uuid::parse_str(&format!("0192a000-0000-7000-8000-{suffix:0>12}")).unwrap()
}
#[test]
fn command_golden_and_invalid_input() {
    for raw in [
        HOLD,
        include_str!("fixtures/escrow.json"),
        include_str!("fixtures/deliver.json"),
        include_str!("fixtures/return.json"),
    ] {
        assert!(PreparedIntent::parse(raw).is_ok());
    }
    for raw in [
        HOLD.replace("\"10000\"", "10000"),
        HOLD.replace("\"10000\"", "\"010000\""),
        HOLD.replace("\"10000\"", "\"1000000000000\""),
        HOLD.replace("\"10000\"", "null"),
        HOLD.replace("\"10000\"", "\"1\""),
        HOLD.replace("\"17\"", "\"017\""),
        format!("{HOLD}\n"),
        HOLD.replace(
            "\"contract_version\":2",
            "\"contract_version\":2,\"contract_version\":2",
        ),
        HOLD.replace("\"contract_version\":2", "\"contract_version\":1"),
        HOLD.replace("\"offer_id\"", "\"unknown\""),
        HOLD.replace("000000000013", "000000000011"),
    ] {
        assert!(PreparedIntent::parse(&raw).is_err(), "{raw}");
    }
    assert_eq!(gold_payout(10000).unwrap(), (250, 9750));
    assert_eq!(gold_payout(41).unwrap(), (2, 39));
    assert_eq!(
        gold_payout(999_999_999_999).unwrap(),
        (25_000_000_000, 974_999_999_999)
    );
    for n in [0, 1, 1_000_000_000_000, u64::MAX] {
        assert!(gold_payout(n).is_err());
    }
    assert!(!Settings::default().dispatch_available());
    assert!(
        !Settings {
            preparation_enabled: true,
            game_enabled: true
        }
        .dispatch_available()
    );
}
fn binding() -> SnapshotBinding<'static> {
    SnapshotBinding {
        source_authority: "oteryn:game:primary",
        listing: uid("30"),
        seller: uid("11"),
        character: uid("31"),
        world: uid("12"),
        lock: uid("32"),
        lock_revision: 1,
        character_revision: 7,
        eligibility_revision: 4,
        projection_epoch: 3,
        now: 1790000003,
    }
}
#[test]
fn signed_snapshot_matches_then_denies_tampering_and_wrong_bindings() {
    let key_bytes: [u8; 32] = [
        0xe8, 0xc3, 0x03, 0x90, 0x44, 0x1a, 0x54, 0x64, 0x23, 0x82, 0xf1, 0x5a, 0x78, 0x40, 0x87,
        0xa4, 0x2d, 0xc7, 0x5f, 0x85, 0xf7, 0x75, 0xfd, 0xfc, 0x9e, 0x2a, 0x25, 0xb0, 0xf0, 0x8a,
        0x98, 0x06,
    ];
    let key = ed25519_dalek::VerifyingKey::from_bytes(&key_bytes).unwrap();
    assert!(verify_snapshot(SNAPSHOT.as_bytes(), &binding(), "fixture-example-1", &key).is_ok());
    let tampered = SNAPSHOT.replace("\"100\"", "\"101\"");
    assert!(verify_snapshot(tampered.as_bytes(), &binding(), "fixture-example-1", &key).is_err());
    let mut expected = binding();
    expected.projection_epoch = 4;
    assert!(verify_snapshot(SNAPSHOT.as_bytes(), &expected, "fixture-example-1", &key).is_err());
    expected = binding();
    expected.seller = uid("13");
    assert!(verify_snapshot(SNAPSHOT.as_bytes(), &expected, "fixture-example-1", &key).is_err());
    assert!(verify_snapshot(SNAPSHOT.as_bytes(), &binding(), "revoked", &key).is_err());
    assert!(verify_snapshot(b"{}", &binding(), "fixture-example-1", &key).is_err());
}
struct Account(bool);
impl Accounts for Account {
    async fn state(
        &self,
        _db: &mut PgConnection,
        _account: Uuid,
    ) -> Result<Option<AccountState>, crate::Error> {
        Ok(self.0.then_some(AccountState {
            active: true,
            email_verified: true,
            mfa: true,
            sudo: true,
            bazaar_blocked: false,
        }))
    }
}
#[tokio::test]
async fn postgres_staged_outbox_replay_refusal_conflict_and_restore() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIP PostgreSQL T58: PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    // Transaction rollback isolates this issuer fixture from other tests.
    sqlx::query("DELETE FROM bazaar_game_outbox")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE bazaar_game_issuer SET source_revision=0,projection_epoch=0,recovery_generation=0",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    Outbox::reopen(&mut tx, 3, 1).await.unwrap();
    let outbox = Outbox {
        settings: Settings {
            preparation_enabled: true,
            game_enabled: false,
        },
    };
    let intent = PreparedIntent::parse(HOLD).unwrap();
    assert!(matches!(
        Outbox::default()
            .stage(&mut tx, &Account(true), uid("13"), uid("90"), &intent, 3, 1)
            .await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        outbox
            .stage(
                &mut tx,
                &Account(false),
                uid("13"),
                uid("90"),
                &intent,
                3,
                1
            )
            .await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        outbox
            .stage(&mut tx, &Account(true), uid("11"), uid("90"), &intent, 3, 1)
            .await,
        Err(Error::Denied)
    ));
    let first = outbox
        .stage(&mut tx, &Account(true), uid("13"), uid("90"), &intent, 3, 1)
        .await
        .unwrap();
    assert_eq!(first.state, "STAGED");
    assert_eq!(
        first,
        outbox
            .stage(&mut tx, &Account(true), uid("13"), uid("90"), &intent, 3, 1)
            .await
            .unwrap()
    );
    let changed = PreparedIntent::parse(&HOLD.replace("\"10000\"", "\"10001\"")).unwrap();
    assert!(matches!(
        outbox
            .stage(
                &mut tx,
                &Account(true),
                uid("13"),
                uid("90"),
                &changed,
                3,
                1
            )
            .await,
        Err(Error::Conflict)
    ));
    Outbox::reopen(&mut tx, 4, 2).await.unwrap();
    assert!(matches!(
        Outbox::reopen(&mut tx, 3, 1).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        outbox
            .stage(&mut tx, &Account(true), uid("13"), uid("90"), &intent, 3, 1)
            .await,
        Err(Error::Denied)
    ));
    let state: String =
        sqlx::query_scalar("SELECT state FROM bazaar_game_outbox WHERE operation_id=$1")
            .bind(first.operation_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(state, "REOPENED");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM bazaar_game_outbox")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(count, 1);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn postgres_admission_requires_current_audited_unconflicted_receipts() {
    use prost::Message;
    use sha2::{Digest, Sha256};
    use sqlx::{Acquire, AssertSqlSafe, Connection, postgres::PgConnectOptions};

    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIP PostgreSQL Bazaar admission: PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    let schema = format!("bazaar_admission_{}", Uuid::now_v7().simple());
    let mut root = PgConnection::connect(&url).await.unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&mut root)
        .await
        .unwrap();
    let options = url
        .parse::<PgConnectOptions>()
        .unwrap()
        .options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    Outbox::reopen(&mut tx, 3, 1).await.unwrap();
    let outbox = Outbox {
        settings: Settings {
            preparation_enabled: true,
            game_enabled: false,
        },
    };
    let mut authority = Authority {
        config: AuthorityConfig {
            enabled: true,
            contract_sha256: Some(PINNED_CONTRACT_SHA256),
            v2_receipts_accepted: true,
            eligibility_and_escrow_accepted: true,
            inbox_and_item_classes_accepted: true,
            common_recovery_scope_qualified: true,
            signing_and_retention_accepted: true,
            receipt_authority: "oteryn:character-authority:primary".into(),
            projection_authority: "oteryn:game:primary".into(),
            snapshot_keys: vec![(
                "fixture-example-1".into(),
                ed25519_dalek::SigningKey::from_bytes(&[1; 32]).verifying_key(),
            )],
            ..AuthorityConfig::default()
        },
        fence: RecoveryFence {
            projection_epoch: 3,
            recovery_generation: 1,
        },
    };
    let now = 1790000003;
    let mut staged = Vec::new();
    for offset in 0..24 {
        let actor = if offset < 12 { uid("13") } else { uid("16") };
        let operation = Uuid::now_v7();
        let intent = admission_hold(17 + offset, operation, actor);
        outbox
            .stage(&mut tx, &Account(true), actor, operation, &intent, 3, 1)
            .await
            .unwrap();
        staged.push((operation, intent));
    }
    let next = Uuid::now_v7();
    let candidate = admission_hold(41, next, uid("13"));
    let attempt = async |tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, epoch, generation| {
        outbox
            .stage(
                tx,
                &Account(true),
                uid("13"),
                next,
                &candidate,
                epoch,
                generation,
            )
            .await
    };
    assert!(matches!(attempt(&mut tx, 3, 1).await, Err(Error::Backlog)));
    let receipt = |operation, generation| {
        format!(
            r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV1","source_authority":"oteryn:character-authority:primary","command":"HoldBazaarGold","operation_id":"{operation}","outcome":"REJECTED","result_code":"CHAR_CMD_BAZAAR_HOLD_CONFLICT","result_data":null,"recovery_generation":"{generation}","decided_at":"{now}"}}"#
        )
    };
    for (operation, _) in &staged {
        assert_eq!(
            authority
                .receive(
                    &mut tx,
                    &authority.config.receipt_authority,
                    receipt(operation, 1).as_bytes(),
                    now
                )
                .await
                .unwrap(),
            ReceiptResult::Stored
        );
    }
    assert!(
        matches!(attempt(&mut tx, 3, 1).await, Err(Error::Backlog)),
        "24 unaudited receipts must still fill the backlog"
    );

    let audit_payload = |intent: &PreparedIntent, receipt: &str, generation| {
        BazaarAuthorityDecisionV1 {
            intent_sha256: Sha256::digest(intent.bytes()).to_vec(),
            receipt_sha256: Sha256::digest(receipt.as_bytes()).to_vec(),
            recovery_generation: generation,
        }
        .encode_to_vec()
    };
    for generation in [1, 2] {
        let (operation, intent) = &staged[generation as usize - 1];
        let raw = receipt(operation, generation);
        let fence = authority.fence;
        if generation == 2 {
            assert_eq!(
                authority
                    .receive(
                        &mut tx,
                        &authority.config.receipt_authority,
                        raw.as_bytes(),
                        now
                    )
                    .await
                    .unwrap(),
                ReceiptResult::Stored
            );
        }
        let audit = DecisionIdentity {
            event_id: Uuid::now_v7(),
            transaction_id: Uuid::now_v7(),
            operation_id: *operation,
            ordinal: 1,
            count: 1,
        };
        let payload = audit_payload(intent, &raw, generation);
        let peer = &authority.config.projection_authority;
        assert!(matches!(
            authority
                .decision(
                    &mut tx,
                    peer,
                    &audit,
                    &audit_payload(intent, "", generation),
                    b"audit"
                )
                .await,
            Err(Error::Denied)
        ));
        assert!(matches!(
            attempt(&mut tx, fence.projection_epoch, generation).await,
            Err(Error::Backlog)
        ));
        assert_eq!(
            authority
                .decision(&mut tx, peer, &audit, &payload, b"audit")
                .await
                .unwrap(),
            ReceiptResult::Stored
        );
        let mut probe = tx.begin().await.unwrap();
        attempt(&mut probe, fence.projection_epoch, generation)
            .await
            .unwrap();
        probe.rollback().await.unwrap();

        if generation == 1 {
            assert_eq!(
                authority
                    .decision(&mut tx, peer, &audit, &payload, b"conflicting envelope")
                    .await
                    .unwrap(),
                ReceiptResult::Quarantined
            );
            assert!(matches!(attempt(&mut tx, 3, 1).await, Err(Error::Backlog)));
            // A later matching audit still cannot clear the quarantine.
            let fresh_audit = DecisionIdentity {
                event_id: Uuid::now_v7(),
                transaction_id: Uuid::now_v7(),
                ..audit
            };
            assert_eq!(
                authority
                    .decision(&mut tx, peer, &fresh_audit, &payload, b"audit")
                    .await
                    .unwrap(),
                ReceiptResult::Stored
            );
            assert!(matches!(attempt(&mut tx, 3, 1).await, Err(Error::Backlog)));
            let (other, other_intent) = &staged[1];
            let other_audit = DecisionIdentity {
                event_id: Uuid::now_v7(),
                transaction_id: Uuid::now_v7(),
                operation_id: *other,
                ..audit
            };
            let other_payload = audit_payload(other_intent, &receipt(other, 1), 1);
            authority
                .decision(&mut tx, peer, &other_audit, &other_payload, b"audit")
                .await
                .unwrap();
            Outbox::reopen(&mut tx, 4, 2).await.unwrap();
            authority.fence = RecoveryFence {
                projection_epoch: 4,
                recovery_generation: 2,
            };
            assert!(matches!(attempt(&mut tx, 4, 2).await, Err(Error::Backlog)));
        }
    }
    tx.rollback().await.unwrap();
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&mut root)
        .await
        .unwrap();
}

fn admission_hold(revision: u64, operation: Uuid, actor: Uuid) -> PreparedIntent {
    PreparedIntent::parse(
        &HOLD
            .replace("\"17\"", &format!("\"{revision}\""))
            .replace(&uid("1").to_string(), &operation.to_string())
            .replace(&uid("13").to_string(), &actor.to_string()),
    )
    .unwrap()
}

#[tokio::test]
async fn postgres_projection_ordering_poison_watermark_and_epoch_fences() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIP PostgreSQL T58: PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    // All issuer users serialize on this row, including other concurrent tests.
    sqlx::query("UPDATE bazaar_game_issuer SET projection_epoch=3,recovery_generation=1")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("DELETE FROM bazaar_game_projections")
        .execute(&mut *tx)
        .await
        .unwrap();
    let outbox = Outbox {
        settings: Settings {
            preparation_enabled: true,
            game_enabled: false,
        },
    };
    let authority = "oteryn:game:primary";
    let policy = r#"{"contract_version":2,"operation":"PublishBazaarTransferabilityV1","source_authority":"oteryn:game:primary","world_id":"0192a000-0000-7000-8000-000000000012","projection_epoch":"3","projection_revision":"4","source_observed_at":"1790000002","eligibility_revision":"4","definitions":[]}"#;
    assert!(matches!(
        outbox
            .ingest(&mut tx, "foreign", policy.as_bytes(), 1790000003)
            .await,
        Err(Error::Denied)
    ));
    assert_eq!(
        outbox
            .ingest(&mut tx, authority, policy.as_bytes(), 1790000003)
            .await
            .unwrap(),
        IngestResult::Applied
    );
    assert_eq!(
        outbox
            .ingest(&mut tx, authority, policy.as_bytes(), 1790000003)
            .await
            .unwrap(),
        IngestResult::Duplicate
    );
    let changed = policy.replace(
        "\"eligibility_revision\":\"4\"",
        "\"eligibility_revision\":\"5\"",
    );
    assert_eq!(
        outbox
            .ingest(&mut tx, authority, changed.as_bytes(), 1790000003)
            .await
            .unwrap(),
        IngestResult::Quarantined
    );
    let old = policy.replace(
        "\"projection_revision\":\"4\"",
        "\"projection_revision\":\"3\"",
    );
    assert_eq!(
        outbox
            .ingest(&mut tx, authority, old.as_bytes(), 1790000003)
            .await
            .unwrap(),
        IngestResult::Superseded
    );
    let malformed = policy.replace(
        "\"projection_revision\":\"4\"",
        "\"projection_revision\":\"04\"",
    );
    assert!(matches!(
        outbox
            .ingest(&mut tx, authority, malformed.as_bytes(), 1790000003)
            .await,
        Err(Error::Invalid)
    ));
    let watermark = r#"{"contract_version":2,"operation":"PublishBazaarWatermarkV1","source_authority":"oteryn:game:primary","projection_epoch":"3","complete_through":"1790000000","observed_at":"1790000003"}"#;
    assert_eq!(
        outbox
            .ingest(&mut tx, authority, watermark.as_bytes(), 1790000003)
            .await
            .unwrap(),
        IngestResult::Applied
    );
    let heartbeat = watermark.replace(
        "\"observed_at\":\"1790000003\"",
        "\"observed_at\":\"1790000004\"",
    );
    assert_eq!(
        outbox
            .ingest(&mut tx, authority, heartbeat.as_bytes(), 1790000004)
            .await
            .unwrap(),
        IngestResult::Duplicate
    );
    let observed: String = sqlx::query_scalar(
        "SELECT source_observed_at::text FROM bazaar_game_projections WHERE kind='WATERMARK'",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(observed, "1790000003");
    let future = watermark.replace(
        "\"complete_through\":\"1790000000\"",
        "\"complete_through\":\"1790000004\"",
    );
    assert!(matches!(
        outbox
            .ingest(&mut tx, authority, future.as_bytes(), 1790000003)
            .await,
        Err(Error::Invalid)
    ));
    let newer = policy.replace("\"projection_epoch\":\"3\"", "\"projection_epoch\":\"4\"");
    assert_eq!(
        outbox
            .ingest(&mut tx, authority, newer.as_bytes(), 1790000003)
            .await
            .unwrap(),
        IngestResult::Applied
    );
    assert_eq!(
        outbox
            .ingest(&mut tx, authority, watermark.as_bytes(), 1790000003)
            .await
            .unwrap(),
        IngestResult::Superseded
    );
    tx.rollback().await.unwrap();
}

#[test]
fn remaining_command_variants_validate_exact_closed_members_and_payout() {
    let prefix = HOLD.split("\"buyer_account_id\"").next().unwrap();
    let tail = HOLD.split("\"issued_at_source\"").nth(1).unwrap();
    for (command, fields) in [
        (
            Command::Lock,
            r#""character_id":"0192a000-0000-7000-8000-000000000031","expected_character_revision":"7","eligibility_revision":"4","snapshot_schema_version":1,"#,
        ),
        (
            Command::Unlock,
            r#""character_id":"0192a000-0000-7000-8000-000000000031","lock_id":"0192a000-0000-7000-8000-000000000032","expected_lock_revision":"1","#,
        ),
        (
            Command::Bind,
            r#""character_id":"0192a000-0000-7000-8000-000000000031","lock_id":"0192a000-0000-7000-8000-000000000032","expected_lock_revision":"1","transfer_operation_id":"0192a000-0000-7000-8000-000000000033","transfer_binding_digest":"1111111111111111111111111111111111111111111111111111111111111111","purpose":"BAZAAR_LISTING_ESCROW","sale_id":null,"funding":null,"#,
        ),
        (
            Command::Release,
            r#""buyer_account_id":"0192a000-0000-7000-8000-000000000013","hold_id":"0192a000-0000-7000-8000-000000000035","expected_hold_revision":"1","release_reason":"EXCESS","amount":"1","#,
        ),
        (
            Command::Payout,
            r#""buyer_account_id":"0192a000-0000-7000-8000-000000000013","hold_id":"0192a000-0000-7000-8000-000000000035","expected_hold_revision":"1","sale_id":"0192a000-0000-7000-8000-000000000036","gross_amount":"10000","fee_bps":250,"fee_amount":"250","seller_amount":"9750","delivery_operation_id":"0192a000-0000-7000-8000-000000000037","delivery_receipt_digest":"1111111111111111111111111111111111111111111111111111111111111111","#,
        ),
    ] {
        let raw = format!(
            "{}{fields}\"issued_at_source\"{tail}",
            prefix.replace(Command::Hold.wire(), command.wire())
        );
        assert_eq!(PreparedIntent::parse(&raw).unwrap().command(), command);
        assert!(
            PreparedIntent::parse(
                &raw.replace("\"source_revision\":\"17\"", "\"source_revision\":\"0\"")
            )
            .is_err()
        );
        if command == Command::Payout {
            assert!(
                PreparedIntent::parse(
                    &raw.replace("\"250\"", "\"249\"")
                        .replace("\"9750\"", "\"9751\"")
                )
                .is_err()
            );
        }
        if command == Command::Bind {
            assert!(
                PreparedIntent::parse(&raw.replace("BAZAAR_LISTING_ESCROW", "BAZAAR_SETTLEMENT"))
                    .is_err()
            );
        }
    }
}
