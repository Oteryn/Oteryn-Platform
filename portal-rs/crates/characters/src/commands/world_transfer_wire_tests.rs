use super::*;

const WORLD_TRANSFER_RECEIPTS: &[(&str, &str)] = &[
    (
        "CHAR_CMD_OK",
        include_str!("fixtures-v2/world-transfer-committed.json"),
    ),
    (
        "CHAR_CMD_INTENT_INVALID",
        include_str!("fixtures-v2/world-transfer-intent-invalid.json"),
    ),
    (
        "CHAR_CMD_INTENT_EXPIRED",
        include_str!("fixtures-v2/world-transfer-intent-expired.json"),
    ),
    (
        "CHAR_CMD_UNSUPPORTED",
        include_str!("fixtures-v2/world-transfer-unsupported.json"),
    ),
    (
        "CHAR_CMD_OPERATION_CONFLICT",
        include_str!("fixtures-v2/world-transfer-operation-conflict.json"),
    ),
    (
        "CHAR_CMD_ACCOUNT_NOT_ELIGIBLE",
        include_str!("fixtures-v2/world-transfer-account-not-eligible.json"),
    ),
    (
        "CHAR_CMD_CHARACTER_NOT_FOUND",
        include_str!("fixtures-v2/world-transfer-character-not-found.json"),
    ),
    (
        "CHAR_CMD_OWNER_MISMATCH",
        include_str!("fixtures-v2/world-transfer-owner-mismatch.json"),
    ),
    (
        "CHAR_CMD_CHARACTER_IN_SESSION",
        include_str!("fixtures-v2/world-transfer-character-in-session.json"),
    ),
    (
        "CHAR_CMD_STALE_PRECONDITION",
        include_str!("fixtures-v2/world-transfer-stale-precondition.json"),
    ),
    (
        "CHAR_CMD_LIFECYCLE_CONFLICT",
        include_str!("fixtures-v2/world-transfer-lifecycle-conflict.json"),
    ),
    (
        "CHAR_CMD_WORLD_NOT_ACCEPTED",
        include_str!("fixtures-v2/world-transfer-world-not-accepted.json"),
    ),
    (
        "CHAR_CMD_CHARACTER_NOT_TRANSFERABLE",
        include_str!("fixtures-v2/world-transfer-character-not-transferable.json"),
    ),
    (
        "CHAR_CMD_HOUSING_NOT_PREPARED",
        include_str!("fixtures-v2/world-transfer-housing-not-prepared.json"),
    ),
];

const SEX_CHANGE_RECEIPTS: &[(&str, &str)] = &[
    (
        "CHAR_CMD_OK",
        include_str!("fixtures-v2/sex-change-committed.json"),
    ),
    (
        "CHAR_CMD_INTENT_INVALID",
        include_str!("fixtures-v2/sex-change-intent-invalid.json"),
    ),
    (
        "CHAR_CMD_INTENT_EXPIRED",
        include_str!("fixtures-v2/sex-change-intent-expired.json"),
    ),
    (
        "CHAR_CMD_UNSUPPORTED",
        include_str!("fixtures-v2/sex-change-unsupported.json"),
    ),
    (
        "CHAR_CMD_OPERATION_CONFLICT",
        include_str!("fixtures-v2/sex-change-operation-conflict.json"),
    ),
    (
        "CHAR_CMD_ACCOUNT_NOT_ELIGIBLE",
        include_str!("fixtures-v2/sex-change-account-not-eligible.json"),
    ),
    (
        "CHAR_CMD_CHARACTER_NOT_FOUND",
        include_str!("fixtures-v2/sex-change-character-not-found.json"),
    ),
    (
        "CHAR_CMD_OWNER_MISMATCH",
        include_str!("fixtures-v2/sex-change-owner-mismatch.json"),
    ),
    (
        "CHAR_CMD_CHARACTER_IN_SESSION",
        include_str!("fixtures-v2/sex-change-character-in-session.json"),
    ),
    (
        "CHAR_CMD_STALE_PRECONDITION",
        include_str!("fixtures-v2/sex-change-stale-precondition.json"),
    ),
    (
        "CHAR_CMD_LIFECYCLE_CONFLICT",
        include_str!("fixtures-v2/sex-change-lifecycle-conflict.json"),
    ),
    (
        "CHAR_CMD_SEX_CHANGE_NOT_ALLOWED",
        include_str!("fixtures-v2/sex-change-sex-change-not-allowed.json"),
    ),
];

const WORLD_INTENT: &str = include_str!("fixtures-v2/world-transfer-intent.json");
const SEX_INTENT: &str = include_str!("fixtures-v2/sex-change-intent.json");

fn id(suffix: u128) -> Uuid {
    Uuid::from_u128(0x019b_0000_0000_7000_8000_0000_0000_0000 + suffix)
}

fn capabilities() -> OptionalCapabilities {
    OptionalCapabilities::from_configured(&[WORLD_TRANSFER_CAPABILITY, SEX_CHANGE_CAPABILITY])
}

fn intent(command: OptionalCommand) -> (Intent<OptionalAction>, IntentEnvelope) {
    let (operation_id, action) = match command {
        OptionalCommand::WorldTransfer => (
            id(4),
            OptionalAction::WorldTransfer {
                expected_from_world_id: id(6),
                target_world_id: id(7),
            },
        ),
        OptionalCommand::SexChange => (
            id(5),
            OptionalAction::SexChange {
                requested_sex: Sex::Male,
            },
        ),
    };
    (
        Intent {
            character_id: id(2),
            account_id: id(3),
            expected_character_revision: 17,
            action,
        },
        IntentEnvelope {
            issuer_decision_id: id(1),
            source_revision: 41,
            operation_id,
            issued_at_source: 1796688000,
            expires_at_source: 1796688300,
        },
    )
}

#[test]
fn canonical_request_receipt_pairs() -> Result<(), Box<dyn std::error::Error>> {
    for (command, expected_intent, receipts) in [
        (
            OptionalCommand::WorldTransfer,
            WORLD_INTENT,
            WORLD_TRANSFER_RECEIPTS,
        ),
        (OptionalCommand::SexChange, SEX_INTENT, SEX_CHANGE_RECEIPTS),
    ] {
        let (intent, envelope) = intent(command);
        let request = intent.encode(capabilities(), envelope)?;
        assert_eq!(request.as_bytes(), expected_intent.as_bytes());
        assert_eq!(encode(&decode(expected_intent.as_bytes(), 4096)?)?, request);
        for &(code, raw) in receipts {
            let decoded = OptionalReceipt::decode(capabilities(), command, Some(raw.as_bytes()))?;
            let receipt = match (code, decoded) {
                ("CHAR_CMD_OK", OptionalReceipt::Committed(receipt))
                | ("CHAR_CMD_OPERATION_CONFLICT", OptionalReceipt::Conflict(receipt)) => receipt,
                (expected, OptionalReceipt::Refused { code, receipt }) => {
                    assert_ne!(expected, "CHAR_CMD_OK");
                    assert_ne!(expected, "CHAR_CMD_OPERATION_CONFLICT");
                    assert_eq!(code, expected);
                    receipt
                }
                (code, outcome) => {
                    return Err(format!("unexpected outcome for {code}: {outcome:?}").into());
                }
            };
            assert_eq!(encode(&receipt)?, raw);
            validate_binding(&receipt, &request)?;
            assert!(super::receipt(raw.as_bytes()).is_err());
        }
        assert_eq!(
            OptionalReceipt::decode(capabilities(), command, None)?,
            OptionalReceipt::Pending
        );
    }
    Ok(())
}

#[test]
fn capabilities_are_independent_and_default_off() {
    for (configured, world, sex) in [
        (OptionalCapabilities::default(), false, false),
        (
            OptionalCapabilities::from_configured(&[WORLD_TRANSFER_CAPABILITY]),
            true,
            false,
        ),
        (
            OptionalCapabilities::from_configured(&[SEX_CHANGE_CAPABILITY]),
            false,
            true,
        ),
        (
            OptionalCapabilities::from_configured(&["unknown"]),
            false,
            false,
        ),
        (capabilities(), true, true),
    ] {
        for (command, selected, raw) in [
            (
                OptionalCommand::WorldTransfer,
                world,
                WORLD_TRANSFER_RECEIPTS[0].1,
            ),
            (OptionalCommand::SexChange, sex, SEX_CHANGE_RECEIPTS[0].1),
        ] {
            let (intent, envelope) = intent(command);
            assert_eq!(configured.permits(command), selected);
            assert_eq!(intent.encode(configured, envelope).is_ok(), selected);
            assert_eq!(
                OptionalReceipt::decode(configured, command, Some(raw.as_bytes())).is_ok(),
                selected
            );
        }
    }
}

#[test]
fn rejects_noncanonical_and_cross_command_receipts() {
    for (command, other, cases, foreign) in [
        (
            OptionalCommand::WorldTransfer,
            OptionalCommand::SexChange,
            WORLD_TRANSFER_RECEIPTS,
            SEX_CHANGE_RECEIPTS,
        ),
        (
            OptionalCommand::SexChange,
            OptionalCommand::WorldTransfer,
            SEX_CHANGE_RECEIPTS,
            WORLD_TRANSFER_RECEIPTS,
        ),
    ] {
        for &(_, canonical) in cases {
            assert!(
                OptionalReceipt::decode(capabilities(), other, Some(canonical.as_bytes())).is_err()
            );
            for invalid in [
                canonical.replace(
                    "\"contract_version\":2,",
                    "\"contract_version\":2,\"extra\":0,",
                ),
                canonical.replace(
                    "\"contract_version\":2,",
                    "\"contract_version\":2,\"contract_version\":2,",
                ),
                canonical.replace("\"contract_version\":2,", "\"contract_version\":1,"),
                canonical.replace(
                    "\"recovery_generation\":\"7\",\"decided_at\":\"1796688001\"",
                    "\"decided_at\":\"1796688001\",\"recovery_generation\":\"7\"",
                ),
                canonical.replace(
                    "\"recovery_generation\":\"7\"",
                    "\"recovery_generation\":\"0\"",
                ),
                format!("{canonical}\n"),
            ] {
                assert!(
                    matches!(
                        OptionalReceipt::decode(capabilities(), command, Some(invalid.as_bytes())),
                        Err(Error::BadInput)
                    ),
                    "{invalid}"
                );
            }
        }
        for code in foreign
            .iter()
            .map(|(code, _)| *code)
            .filter(|code| !cases.iter().any(|(applicable, _)| code == applicable))
            .chain([
                "CHAR_CMD_NAME_INVALID",
                "CHAR_CMD_DELETION_WINDOW_CLOSED",
                "CHAR_CMD_FUTURE_RESULT",
            ])
        {
            let raw = cases[1].1;
            let invalid = raw.replace("CHAR_CMD_INTENT_INVALID", code);
            assert!(
                matches!(
                    OptionalReceipt::decode(capabilities(), command, Some(invalid.as_bytes())),
                    Err(Error::BadInput)
                ),
                "{invalid}"
            );
        }
        let committed = cases[0].1;
        let refused = cases[1].1;
        for invalid in [
            committed.replace("\"COMMITTED\"", "\"REJECTED\""),
            committed.replace("\"CHAR_CMD_OK\"", "\"CHAR_CMD_OPERATION_CONFLICT\""),
            refused.replace("\"REJECTED\"", "\"PENDING\""),
            refused.replace(
                "\"recovery_generation\"",
                "\"sex\":null,\"recovery_generation\"",
            ),
        ] {
            assert!(
                matches!(
                    OptionalReceipt::decode(capabilities(), command, Some(invalid.as_bytes())),
                    Err(Error::BadInput)
                ),
                "{invalid}"
            );
        }
        assert!(OptionalReceipt::decode(capabilities(), command, Some(b"")).is_err());
    }
    for (command, invalid) in [
        (
            OptionalCommand::SexChange,
            SEX_CHANGE_RECEIPTS[0]
                .1
                .replace("\"sex\":2", "\"sex\":\"2\""),
        ),
        (
            OptionalCommand::SexChange,
            SEX_CHANGE_RECEIPTS[0].1.replace("\"sex\":2", "\"sex\":3"),
        ),
        (
            OptionalCommand::WorldTransfer,
            WORLD_TRANSFER_RECEIPTS[0]
                .1
                .replace(&id(7).to_string(), &Uuid::nil().to_string()),
        ),
    ] {
        assert!(
            matches!(
                OptionalReceipt::decode(capabilities(), command, Some(invalid.as_bytes())),
                Err(Error::BadInput)
            ),
            "{invalid}"
        );
    }
}

#[test]
fn rejects_invalid_intent_and_mismatched_commit_echoes() -> Result<(), Error> {
    let (mut world, envelope) = intent(OptionalCommand::WorldTransfer);
    for (source, target) in [(id(6), id(6)), (Uuid::nil(), id(7))] {
        world.action = OptionalAction::WorldTransfer {
            expected_from_world_id: source,
            target_world_id: target,
        };
        assert!(world.encode(capabilities(), envelope).is_err());
    }
    let (sex, envelope) = intent(OptionalCommand::SexChange);
    for expires_at_source in [
        0,
        envelope.issued_at_source,
        envelope.issued_at_source + 301,
    ] {
        assert!(
            sex.encode(
                capabilities(),
                IntentEnvelope {
                    expires_at_source,
                    ..envelope
                }
            )
            .is_err()
        );
    }

    for (command, cases, request, from, to) in [
        (
            OptionalCommand::WorldTransfer,
            WORLD_TRANSFER_RECEIPTS,
            WORLD_INTENT,
            id(7).to_string(),
            id(8).to_string(),
        ),
        (
            OptionalCommand::SexChange,
            SEX_CHANGE_RECEIPTS,
            SEX_INTENT,
            "requested_sex\":2".into(),
            "requested_sex\":1".into(),
        ),
    ] {
        let decoded =
            OptionalReceipt::decode(capabilities(), command, Some(cases[0].1.as_bytes()))?;
        let OptionalReceipt::Committed(receipt) = decoded else {
            return Err(Error::BadInput);
        };
        for invalid in [
            request.replace(&from, &to),
            request.replace(&id(3).to_string(), &id(8).to_string()),
            request.replace(
                "\"expected_character_revision\":\"17\"",
                "\"expected_character_revision\":\"18\"",
            ),
            request.replace(
                "\"source_revision\":\"41\",\"operation_id\":\"019b0000",
                "\"source_revision\":\"41\",\"operation_id\":\"019c0000",
            ),
        ] {
            assert!(validate_binding(&receipt, &invalid).is_err(), "{invalid}");
        }
    }
    Ok(())
}
