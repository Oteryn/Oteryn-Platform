use super::*;
use time::macros::datetime;

const NOW: OffsetDateTime = datetime!(2026-12-26 13:45 UTC);

fn bucket(at: OffsetDateTime, rows: Value) -> Bucket {
    Bucket {
        bucket: at,
        rows,
        completeness: "PARTIAL".into(),
        metric_revision: "test-revision".into(),
        watermark: None,
        observed_at: NOW,
    }
}

fn selection(from: &str, to: &str) -> OverviewSelection {
    OverviewSelection {
        from: Some(from.into()),
        to: Some(to.into()),
        ..OverviewSelection::default()
    }
}

#[test]
fn every_text_has_both_languages() {
    fn keys(resource: &str) -> BTreeSet<&str> {
        resource
            .lines()
            .filter_map(|line| line.split_once(" =").map(|(key, _)| key))
            .filter(|key| key.starts_with("ana-"))
            .collect()
    }
    let en = keys(include_str!("en.ftl"));
    assert_eq!(en, keys(include_str!("pl.ftl")));
    for lang in ["en", "pl"] {
        for key in &en {
            assert!(!text(lang, key).is_empty(), "{lang}: {key}");
        }
        for form in Form::ALL {
            let id = form.id().replace('_', "-");
            for key in [format!("ana-form-{id}"), format!("ana-note-{id}")] {
                assert!(en.contains(key.as_str()), "{key}");
            }
            for column in columns(form).into_iter().filter(|key| *key != "value") {
                let column = column.replace('_', "-");
                assert!(
                    [
                        format!("ana-field-{column}"),
                        format!("report-field-{column}")
                    ]
                    .iter()
                    .any(|key| !text(lang, key).is_empty()),
                    "{lang}: {column}"
                );
            }
        }
        for value in [
            "PROVEN_COMPLETE_FOR_DECLARED_DURABLE_SCOPE",
            "NO_KNOWN_GAP_BEST_EFFORT",
            "PARTIAL",
            "UNKNOWN",
        ] {
            assert!(!coverage(lang, value).is_empty(), "{lang}: {value}");
        }
        for state in [
            "waiting", "sending", "sent", "stored", "refused", "expired", "skipped",
        ] {
            assert!(!text(lang, &format!("ana-state-{state}")).is_empty());
        }
    }
}

#[test]
fn the_date_range_is_bounded() -> Result<(), Error> {
    let (from, to) = range(&OverviewSelection::default(), NOW)?;
    assert_eq!(
        (from.to_string(), to.to_string()),
        ("2026-11-27".to_owned(), "2026-12-26".to_owned())
    );
    range(&selection("2025-11-22", "2026-12-26"), NOW)?;
    for (from, to) in [
        ("2025-11-21", "2026-12-26"),
        ("2026-12-02", "2026-12-01"),
        ("2026-12-01", "2026-12-27"),
        ("yesterday", "2026-12-26"),
    ] {
        assert!(matches!(
            range(&selection(from, to), NOW),
            Err(Error::Invalid)
        ));
    }
    assert_eq!(item_type(Some(""))?, None);
    assert_eq!(item_type(Some("3031"))?, Some(3031));
    assert!(matches!(item_type(Some("-1")), Err(Error::Invalid)));
    Ok(())
}

#[test]
fn a_form_ends_at_the_last_bucket_it_can_have() {
    let range = (
        datetime!(2026-10-01 0:00 UTC),
        datetime!(2026-12-27 0:00 UTC),
    );
    assert_eq!(
        window(Form::DailyPlayers, range, NOW),
        (range.0, datetime!(2026-12-26 0:00 UTC))
    );
    assert_eq!(
        window(Form::PlayersOnline, range, NOW),
        (
            datetime!(2026-11-26 13:00 UTC),
            datetime!(2026-12-26 13:00 UTC)
        )
    );
    assert_eq!(
        window(Form::Economy(Analytics::GoldSupply), range, NOW),
        range
    );
}

#[test]
fn a_zero_is_drawn_and_a_missing_or_null_value_is_a_gap() {
    let day = |day: i64| datetime!(2026-12-01 0:00 UTC) + Span::days(day);
    let rows = |value: Value| json!([{ "value": value }]);
    let stored = [
        bucket(day(1), rows(json!("0"))),
        bucket(day(3), rows(Value::Null)),
        bucket(day(4), rows(json!("10"))),
    ];
    let drawn = charts(Form::DailyPlayers, &stored, day(0), 6);
    let [chart] = drawn.as_slice() else {
        unreachable!("one metric")
    };
    assert_eq!(
        chart.marks.iter().map(|mark| mark.zero).collect::<Vec<_>>(),
        [true, false]
    );
    assert_eq!(chart.maximum, "10");
    assert_eq!(
        chart.newest,
        Some(("10".to_owned(), "2026-12-05".to_owned()))
    );

    let (table, truncated) = lines(Form::DailyPlayers, &stored, (day(0), day(6)), |value| {
        value.to_owned()
    });
    assert!(!truncated);
    let shape: Vec<_> = table
        .iter()
        .map(|line| match line {
            Line::Data(row) => (row.bucket.clone(), row.cells.join(",")),
            Line::Gap { from, to } => (from.clone(), format!("gap to {to}")),
        })
        .collect();
    let expected = [
        ("2026-12-06", "gap to 2026-12-06"),
        ("2026-12-05", "10"),
        ("2026-12-04", "—"),
        ("2026-12-03", "gap to 2026-12-03"),
        ("2026-12-02", "0"),
        ("2026-12-01", "gap to 2026-12-01"),
    ]
    .map(|(at, cells)| (at.to_owned(), cells.to_owned()));
    assert_eq!(shape, expected);
}

#[test]
fn totals_stay_exact_and_overflow_is_no_value() {
    let largest = u128::MAX.to_string();
    let rows = [json!({ "gold": largest }), json!({ "gold": "1" })];
    assert_eq!(total(&rows[..1], "gold"), Some(u128::MAX));
    assert_eq!(total(&rows, "gold"), None);
    assert_eq!(
        shown(Form::SessionLength, "value", 3_723_000),
        "3723000 ms (1:02:03)"
    );
}

#[test]
fn a_ranking_follows_its_own_order() {
    let wealth = bucket(
        NOW,
        json!([
            { "rank": 2, "analytics_actor_id": "b", "gold": "5" },
            { "rank": 1, "analytics_actor_id": "a", "gold": "5" },
        ]),
    );
    let supply = bucket(
        NOW,
        json!([
            { "item_type_id": 1, "quantity": "2" },
            { "item_type_id": 2, "quantity": "10" },
        ]),
    );
    let order = |form, stored: &Bucket| {
        ranked(form, stored)
            .into_iter()
            .map(|row| row.label)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        order(Form::Economy(Analytics::TopWealth), &wealth),
        ["1 · a", "2 · b"]
    );
    assert_eq!(
        order(Form::Economy(Analytics::ItemSupply), &supply),
        ["2", "1"]
    );
}
