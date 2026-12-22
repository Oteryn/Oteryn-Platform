#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;

const SCHEDULE: &str = "019a5620-0000-7000-8000-000000000014";

macro_rules! pinned {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../control/fixtures/admin-control-gpo-v1/fixtures/gpo-6/",
            $name,
            ".json"
        )))
        .unwrap()
    };
}

fn form_with(schedule: &str, case: &str) -> Vec<(String, String)> {
    [
        ("_csrf", "token"),
        ("schedule_operation_id", schedule),
        ("case_ref", case),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .into()
}

#[test]
fn deletion_form_builds_exactly_the_pinned_params() {
    let (schedule, built) = params(form_with(SCHEDULE, "case-17")).unwrap();
    assert_eq!(schedule.to_string(), SCHEDULE);
    assert_eq!(built, pinned!("request")["params"]);
    for (schedule, case) in [
        ("", "case-17"),
        ("not-an-id", "case-17"),
        ("00000000-0000-0000-0000-000000000000", "case-17"),
        ("019a5620-0000-4000-8000-000000000014", "case-17"),
        (SCHEDULE, ""),
        (SCHEDULE, "case 17"),
        (SCHEDULE, &"x".repeat(129)),
    ] {
        assert!(
            params(form_with(schedule, case)).is_none(),
            "{schedule} {case}"
        );
    }
    let mut extra = form_with(SCHEDULE, "case-17");
    extra.push(("account_id".into(), SCHEDULE.into()));
    assert!(params(extra).is_none());
    let mut twice = form_with(SCHEDULE, "case-17");
    twice.push(("case_ref".into(), "case-18".into()));
    assert!(params(twice).is_none());
}

#[test]
fn deletion_status_shows_only_what_game_proved() {
    let at = |seconds| OffsetDateTime::from_unix_timestamp(seconds).unwrap();
    let pending = &pinned!("succeeded-pending")["result"];
    let deadline = 1_793_879_999;
    for (now, expected) in [
        (deadline - 1, "character-deletion-pending"),
        (deadline, "character-deletion-overdue"),
        (deadline + 86_400, "character-deletion-overdue"),
    ] {
        let (state, facts) = status(pending, at(now), at(now)).unwrap();
        assert_eq!(state, expected);
        assert!(
            facts
                .iter()
                .all(|(label, _)| *label != "character-deletion-finalized")
        );
    }
    let (state, facts) = status(
        &pinned!("succeeded-deleted")["result"],
        at(deadline + 5),
        at(deadline + 5),
    )
    .unwrap();
    assert_eq!(state, "character-deletion-deleted");
    assert_eq!(
        facts,
        [
            ("character-deletion-effective", "2026-11-05T11:59:59Z"),
            ("character-deletion-finalized", "2026-11-05T12:00:00Z"),
            ("character-deletion-observed", "2026-11-05T12:00:00Z"),
            ("character-deletion-answered", "2026-11-05T12:00:04Z"),
        ]
        .map(|(label, at)| (label, at.to_owned()))
    );
    let mut unknown = pending.clone();
    unknown["lifecycle"] = "ACTIVE".into();
    assert!(status(&unknown, at(0), at(0)).is_none());
}

#[test]
fn deletion_refusals_never_read_as_a_deletion() {
    for (fixture, expected) in [
        (
            pinned!("deletion-schedule-superseded"),
            "character-deletion-superseded",
        ),
        (pinned!("scope-denied"), "character-deletion-scope"),
        (
            pinned!("deletion-status-unavailable"),
            "character-deletion-unavailable",
        ),
        (pinned!("adm-forbidden"), "character-deletion-refused"),
    ] {
        assert_eq!(refusal(fixture["error"]["code"].as_str()), expected);
    }
    assert_eq!(refusal(None), "character-deletion-unavailable");
    for lang in ["en", "pl"] {
        for key in [
            "title",
            "scope-note",
            "schedule",
            "case",
            "check",
            "pending",
            "overdue",
            "deleted",
            "superseded",
            "scope",
            "unavailable",
            "refused",
            "effective",
            "finalized",
            "observed",
            "answered",
        ] {
            let key = format!("character-deletion-{key}");
            assert!(
                locale::message(lang, &key, None, false).is_some(),
                "{lang} {key}"
            );
        }
    }
}
