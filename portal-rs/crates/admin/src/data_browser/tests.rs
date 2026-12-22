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
        reviewed: |_, _| catalog::Access::Editable,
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
fn guard_binds_the_version_after_previous_arguments() {
    let mut query =
        sqlx::QueryBuilder::<sqlx::Postgres>::new("UPDATE public.fixture AS t SET field = ");
    query.push_bind("new").push(" WHERE t.id = ").push_bind("1");
    sql::guard(&mut query, "submitted-version");
    assert_eq!(
        query.sql(),
        "UPDATE public.fixture AS t SET field = $1 WHERE t.id = $2 AND t.xmin::text = $3"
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
            reviewed: |_, _| catalog::Access::Editable,
        };
        assert!(table.masked(&table.columns[0]));
        assert!(!table.writable(&table.columns[0], false));
        assert!(!table.writable(&table.columns[0], true));
    }
}

#[test]
fn unlisted_columns_are_masked_and_read_only() {
    let masked = |table: &str, column: &str| {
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
            reviewed: catalog::reviewed,
        };
        let column = &table.columns[0];
        let masked = table.masked(column);
        for insert in [false, true] {
            assert_eq!(
                table.writable(column, insert),
                catalog::reviewed(&table.name, &column.name) == catalog::Access::Editable
            );
        }
        masked
    };
    assert!(!masked("accounts", "status"));
    assert!(masked("accounts", "added_by_a_later_migration"));
    assert!(masked("table_added_by_a_later_migration", "status"));
    // The season pass takes no staff edit at all: a deleted row could be earned
    // or claimed again. Correct answers earn its points.
    let season_pass: [(&str, &[&str]); 8] = [
        ("puzzles_answers", &["account_id", "correct", "created_at"]),
        ("pass_seasons", &["id", "starts_at", "ends_at", "price"]),
        ("pass_challenges", &["id", "season_id", "target", "xp"]),
        (
            "pass_rewards",
            &["id", "season_id", "track", "premium_days"],
        ),
        ("pass_progress", &["account_id", "season_id", "xp", "paid"]),
        ("pass_challenge_progress", &["challenge_id", "amount"]),
        ("pass_events", &["event_id", "amount", "occurred_at"]),
        ("pass_claims", &["id", "reward_id", "delivery_id"]),
    ];
    for (table, columns) in season_pass {
        for column in columns {
            assert!(masked(table, column), "{table}.{column}");
        }
        assert!(
            catalog::listed_columns().all(|(listed, ..)| listed != table),
            "{table} takes edits, inserts and deletes"
        );
    }

    let mut previous = None;
    for listed in catalog::listed_columns() {
        assert!(!masked(listed.0, listed.1), "{listed:?} is never shown");
        assert!(
            previous.is_none_or(|(table, ..)| table <= listed.0),
            "keep columns.txt sorted by table: {listed:?}"
        );
        previous = Some(listed);
    }
}

/// Credentials, sessions, recovery, tickets and usable links are never shown, and
/// the season pass has no staff view. A name ending in `*` covers every table that
/// starts with it, also later ones.
const UNLISTED: &[&str] = &[
    "account_backup_emails",
    "account_email_change_mail",
    "account_email_changes",
    "account_email_tokens",
    "account_mfa_*",
    "account_passkeys",
    "account_password_resets",
    "account_recovery_*",
    "credential_security_events",
    "device_session*",
    "game_login_tickets",
    "game_ticket_budgets",
    "native_admission*",
    "native_evidence*",
    "native_login_*",
    "native_recover*",
    "oauth_*",
    "pass_*",
    "passkey_ceremonies",
    "player_mfa_reset_requests",
    "puzzles_answers",
    "registration_password_ranges",
    "registration_work",
    "stats_watch_access",
    "support_mfa_reset_evidence",
    "web_*",
];

/// Tables that staff may read but not change here: each has its own checked process.
const READ_ONLY: &[&str] = &[
    // Accounts and what decides who signs in.
    "accounts",
    "identity_*",
    "native_assignment_epoch_locks",
    "native_game_signing_*",
    "native_play_generations",
    "native_scope_assignments",
    "security_events",
    // Staff rights, approvals and staff commands to the game.
    "account_roles",
    "admin_approvals",
    "admin_control_*",
    "admin_sanction_review*",
    "privileged_role_grants",
    "role_permissions",
    "roles",
    "staff_character_cases",
    "staff_create_receipts",
    "staff_invit*",
    "staff_kick_requests",
    "world_operation_plan*",
    // Coins, payments, Premium, trades and codes.
    "bazaar_*",
    "browser_topup_reversals",
    "code_*",
    "coin_*",
    "collection_pvp_purchases",
    "collection_pvp_set_grants",
    "collection_pvp_sets",
    "commerce_*",
    "gift_codes",
    "invoices",
    "loyalty_*",
    "payment_*",
    "premium_*",
    "profile_b_*",
    "referral_*",
    "portal_referral_coverage",
    "store_*",
    "stripe_*",
    "wallet_*",
    // Character ownership and game effects. A recorded game login can earn a referral reward.
    "account_character_feed",
    "account_character_snapshots",
    "account_characters",
    "character_bootstrap_*",
    "character_commands",
    "character_placement_*",
    "character_restore_*",
    "character_service_*",
    "hireling*",
    "pd_g9_commands",
    "pd_game_logins",
    "pd_ownership_baselines",
    "account_terminations",
    "plat3_closure_*",
    // What the game client installs and where it sends a login ticket.
    "client_channels",
    "client_releases",
    "game_channels",
    // Correct answers earn season pass points.
    "puzzles_daily",
    "puzzles_publications",
    "puzzle_browser_publication_receipts",
    // Sanctions go to the game and to sign-in; an accepted appeal lifts one.
    "sanctions",
    "support_*",
    // Queues, deliveries, receipts and audit records: a changed row repeats an effect or hides it.
    "admin_integrity_mutation_receipts",
    "atlas_removed_marker_receipts",
    "audit_evidence_*",
    "audit_log",
    "editorial_media_upload_receipts",
    "email_outbox",
    "forum_mail_batches",
    "league_feed_*",
    "league_receipts",
    "newsletter_campaign*",
    "operational_mail_*",
    "outbox*",
    "pd_journal_goal_requests",
    "pd_journal_push_queue",
    "pd_reminders",
    "pd_report_deliveries",
    "pd_scoped_reminders",
    "stats_watch_deliveries",
    "status_publications",
];

/// Editable tables inside a read-only family: saved searches, reports and statistics.
const EDITABLE: &[&str] = &[
    "admin_control_health",
    "bazaar_character_sale_facts",
    "bazaar_character_valuation_cache",
    "bazaar_history_dismissals",
    "bazaar_history_preferences",
    "bazaar_history_searches",
    "bazaar_history_watches",
    "bazaar_reports",
    "bazaar_saved_searches",
    "bazaar_watches",
    "referral_email_refusals",
];

fn matches(names: &[&str], table: &str) -> bool {
    names.iter().any(|name| match name.strip_suffix('*') {
        Some(family) => table.starts_with(family),
        None => table == *name,
    })
}

#[test]
fn tables_with_a_checked_process_are_not_writable() {
    for (table, column, access) in catalog::listed_columns() {
        assert!(!matches(UNLISTED, table), "{table}.{column} is shown");
        let expected = if matches(READ_ONLY, table) && !EDITABLE.contains(&table) {
            catalog::Access::ReadOnly
        } else {
            catalog::Access::Editable
        };
        assert_eq!(access, expected, "{table}.{column}");
    }
    for name in READ_ONLY.iter().chain(EDITABLE) {
        assert!(
            catalog::listed_columns().any(|(table, ..)| matches(&[*name], table)),
            "{name} covers no listed table"
        );
    }
    // The rest of each row stays readable. The first three open an invitation.
    for (table, column) in [
        ("referral_email_invitations", "id"),
        ("referral_email_attempts", "invitation_id"),
        ("referral_links", "code"),
        // The definition holds the answer of today's puzzle.
        ("puzzles_daily", "definition"),
    ] {
        assert_eq!(catalog::reviewed(table, column), catalog::Access::Masked);
    }
}

#[test]
fn read_only_tables_show_values_and_take_no_change() -> Result<(), Error> {
    let table = catalog::Table {
        name: "accounts".into(),
        partitioned: false,
        columns: vec![catalog::Column {
            name: "status".into(),
            cast: "text".into(),
            nullable: true,
            generated: false,
            identity_always: false,
            pk_position: None,
            binary: false,
        }],
        reviewed: catalog::reviewed,
    };
    let (_, column) = table.column("status")?;
    assert!(!table.masked(column));
    assert!(!table.editable());
    assert!(!table.writable(column, false) && !table.writable(column, true));
    Ok(())
}
