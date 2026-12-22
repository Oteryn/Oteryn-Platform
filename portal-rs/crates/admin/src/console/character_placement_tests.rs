#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;

const OPERATION: &str = "019a0ea7-0000-7000-8000-000000000028";
const TARGET: &str = "019a0ea7-0000-7000-8000-000000000026";
const CHANNEL: &str = "019a0ea7-0000-7000-8000-000000000024";
const PERMIT: &str = "019a0ea7-0000-7000-8000-00000000002a";
const DECISION: &str = "019a0ea7-0000-7000-8000-000000000029";

fn filled(kind: &str) -> Vec<(String, String)> {
    let mut form = vec![
        ("_csrf", "token"),
        ("kind", kind),
        ("expected_revision", "4"),
        ("transfer_operation_id", OPERATION),
        ("capacity_reservation_ref", PERMIT),
        ("transfer_policy_revision", "2"),
        ("repair_decision_ref", DECISION),
        ("target_id", TARGET),
    ];
    if kind == "channel" {
        form.push(("from_channel_id", CHANNEL));
    }
    form.into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

#[test]
fn placement_form_reads_both_moves() {
    let world = input(filled("world")).unwrap();
    assert!(matches!(world.movement, Move::World { target } if target.to_string() == TARGET));
    assert_eq!(world.transfer_operation.to_string(), OPERATION);
    assert_eq!(world.capacity_reservation.to_string(), PERMIT);
    assert_eq!(world.repair_decision.to_string(), DECISION);
    assert_eq!((world.expected_revision, world.policy_revision), (4, 2));
    let channel = input(filled("channel")).unwrap();
    assert!(matches!(channel.movement, Move::Channel { from, target }
        if from.to_string() == CHANNEL && target.to_string() == TARGET));
}

#[test]
fn placement_form_refuses_anything_else() {
    for kind in ["world", "channel"] {
        for index in 0..filled(kind).len() {
            let mut missing = filled(kind);
            let (field, _) = missing.remove(index);
            assert!(input(missing).is_none(), "{kind} without {field}");
            let mut twice = filled(kind);
            twice.push(twice[index].clone());
            assert!(input(twice).is_none(), "{kind} twice {field}");
            if field == "_csrf" {
                continue;
            }
            for wrong in ["", "other", "0", "018a0ea7-0000-4000-8000-000000000028"] {
                let mut form = filled(kind);
                form[index].1 = wrong.into();
                assert!(input(form).is_none(), "{kind} {field}={wrong}");
            }
        }
        for forged in ["account_id", "preview_digest", "profile"] {
            let mut extra = filled(kind);
            extra.push((forged.into(), TARGET.into()));
            assert!(input(extra).is_none(), "{kind} {forged}");
        }
    }
    let mut crossed = filled("channel");
    crossed[1].1 = "world".into();
    assert!(input(crossed).is_none());
}

#[test]
fn placement_texts_exist_in_both_languages() {
    for lang in ["en", "pl"] {
        for key in [
            "title",
            "scope",
            "world",
            "channel",
            "current",
            "operation",
            "operation-hint",
            "permit",
            "policy",
            "decision",
            "target-world",
            "from-channel",
            "target-channel",
            "queued",
            "held",
            "unsent",
        ] {
            let key = format!("character-placement-{key}");
            assert_ne!(text(lang, &key), key, "{lang}");
        }
        assert_ne!(
            text(lang, "character-transfer-placement"),
            "character-transfer-placement"
        );
    }
}
