use super::*;

#[test]
fn sensitive_column_patterns_are_case_insensitive_substrings() {
    for (pattern, negative) in catalog::SENSITIVE.iter().zip([
        "passage",
        "passw",
        "has",
        "section",
        "taken",
        "total",
        "optional",
        "layout",
        "none",
        "salon",
        "cooking",
        "credit",
        "recovery_email",
        "mfa_method",
        "section_id",
        "sign_up",
        "primate",
    ]) {
        assert!(catalog::sensitive(
            &format!("user_{}_value", pattern.to_uppercase()),
            false
        ));
        assert!(!catalog::sensitive(negative, false), "{negative}");
    }
    assert!(catalog::sensitive("payload", true));
    assert!(!catalog::sensitive("payload", false));
}

#[test]
fn flag_parsing_fails_closed() {
    for (value, mode) in [
        (None, Mode::Off),
        (Some("off"), Mode::Off),
        (Some("read"), Mode::Read),
        (Some("write"), Mode::Write),
        (Some("junk"), Mode::Off),
        (Some("Write"), Mode::Off),
    ] {
        assert_eq!(Mode::parse(value), mode);
    }
}

#[test]
fn validates_exact_catalog_identifiers() -> Result<(), Error> {
    let table = catalog::Table {
        name: "Rows".into(),
        partitioned: false,
        columns: vec![catalog::Column {
            name: "First\"Name".into(),
            cast: "text".into(),
            nullable: true,
            generated: false,
            identity_always: false,
            pk_position: None,
            binary: false,
        }],
    };
    assert_eq!(catalog::match_table(&table.name, "Rows")?, "Rows");
    let (_, column) = table.column("First\"Name")?;
    assert_eq!(sql::identifier(&column.name), "\"First\"\"Name\"");
    for name in ["rows", "unknown", "\"; drop"] {
        assert!(matches!(
            catalog::match_table(&table.name, name),
            Err(Error::NotFound)
        ));
        assert!(matches!(table.column(name), Err(Error::NotFound)));
    }
    assert!(matches!(table.column("first\"name"), Err(Error::NotFound)));
    Ok(())
}

#[test]
fn md5_guard_binds_the_version_after_previous_arguments() {
    let mut query =
        sqlx::QueryBuilder::<sqlx::Postgres>::new("UPDATE public.fixture AS t SET field = ");
    query.push_bind("new").push(" WHERE t.id = ").push_bind("1");
    sql::guard(&mut query, "submitted-version");
    assert_eq!(
        query.sql(),
        "UPDATE public.fixture AS t SET field = $1 WHERE t.id = $2 AND pg_catalog.md5((t.*)::text) = $3"
    );
}

#[test]
fn masks_known_columns_that_embed_credentials() {
    for (table, column) in [
        ("web_sessions", "data"),
        ("outbox", "payload"),
        ("email_outbox", "text_body"),
        ("email_outbox", "html_body"),
        ("email_outbox", "subject"),
        ("email_outbox", "unsubscribe_url"),
    ] {
        let table = catalog::Table {
            name: table.into(),
            partitioned: false,
            columns: vec![catalog::Column {
                name: column.into(),
                cast: "text".into(),
                nullable: true,
                generated: false,
                identity_always: false,
                pk_position: None,
                binary: false,
            }],
        };
        assert!(table.masked(&table.columns[0]));
        assert!(!table.writable(&table.columns[0], false));
        assert!(!table.writable(&table.columns[0], true));
    }
}
