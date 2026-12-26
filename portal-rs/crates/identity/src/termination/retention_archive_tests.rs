use super::*;
use crate::termination::{retention::Retention, tests::Database};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const KEY: [u8; 32] = [7; 32];
const MAIL: &str = "account_email_change_mail";
const CHANGE: &str = "account_email_changes";
const REPORT: &str = "player_reports";
const OPEN_90: &str = "90 days -1 minute";
const DUE_90: &str = "90 days 1 minute";
const DUE_12: &str = "12 months 1 minute";

fn archive(db: &Database) -> RetentionArchive {
    RetentionArchive::new(db.pool.clone(), Some(ArchiveKey(KEY)))
}

/// An applied primary change whose rollback window ended `ended` ago, and its mail.
async fn change(db: &Database, account: Uuid, ended: &str) -> TestResult<(Uuid, Uuid)> {
    let change: Uuid = sqlx::query_scalar(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,
             revert_hash,immediate,confirmed_at,apply_after,expires_at,revert_until,applied_at)
         SELECT $1,'primary',id||'-old@example.test',id||'-new@example.test',
             sha256(convert_to(id||'confirm','UTF8')),sha256(convert_to(id||'revert','UTF8')),false,
             ended-interval '29 days',ended-interval '29 days',ended-interval '28 days',ended,
             ended-interval '29 days'
         FROM (SELECT uuidv7()::text AS id,now()-$2::interval AS ended) source RETURNING id",
    )
    .bind(account)
    .bind(ended)
    .fetch_one(&db.pool)
    .await?;
    let mail = sqlx::query_scalar(
        "INSERT INTO account_email_change_mail(change_id,recipient,subject,body,delivered_at)
         SELECT id,old_email,'Subject','Body',applied_at FROM account_email_changes
         WHERE id=$1 RETURNING id",
    )
    .bind(change)
    .fetch_one(&db.pool)
    .await?;
    Ok((change, mail))
}

/// A restriction that has already ended.
async fn sanction(db: &Database, account: Uuid, staff: Uuid) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by)
         VALUES($1,'restriction','active','Public reason',now()-interval '15 months',
             now()-interval '14 months',$2) RETURNING id",
    )
    .bind(account)
    .bind(staff)
    .fetch_one(&db.pool)
    .await?)
}

async fn report(
    db: &Database,
    reporter: Uuid,
    target: Uuid,
    sanction: Option<Uuid>,
    closed: &str,
) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,
             target_reference,evidence_summary,status,public_outcome,moderator_notes,processed_at,
             sanction_id,verified_target_account_id)
         VALUES($1,uuidv7(),'player','conduct','Target','Evidence text','actioned','Handled',
             'Staff notes',now()-$4::interval,$3,$2) RETURNING id",
    )
    .bind(reporter)
    .bind(target)
    .bind(sanction)
    .bind(closed)
    .fetch_one(&db.pool)
    .await?)
}

/// Source rows as text. Two equal snapshots prove that nothing changed.
async fn sources(db: &Database) -> TestResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT to_jsonb(m)::text FROM account_email_change_mail m
         UNION ALL SELECT to_jsonb(c)::text FROM account_email_changes c
         UNION ALL SELECT to_jsonb(r)::text FROM player_reports r ORDER BY 1",
    )
    .fetch_all(&db.pool)
    .await?)
}

async fn copies(db: &Database) -> TestResult<Vec<(String, Uuid)>> {
    Ok(
        sqlx::query_as("SELECT source_table,source_key FROM retention_archive ORDER BY 1,2")
            .fetch_all(&db.pool)
            .await?,
    )
}

async fn copy_of(db: &Database, table: &str, key: Uuid) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM retention_archive WHERE source_table=$1 AND source_key=$2",
    )
    .bind(table)
    .bind(key)
    .fetch_one(&db.pool)
    .await?)
}

async fn has_evidence(db: &Database, report: Uuid) -> TestResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT evidence_summary IS NOT NULL AND moderator_notes IS NOT NULL
         FROM player_reports WHERE id=$1",
    )
    .bind(report)
    .fetch_one(&db.pool)
    .await?)
}

async fn admin(db: &Database) -> TestResult<Uuid> {
    let actor = db.account().await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'",
    )
    .bind(actor)
    .execute(&db.pool)
    .await?;
    Ok(actor)
}

/// Close the account far enough in the past, then run the real disposal.
async fn dispose(db: &Database, account: Uuid) -> TestResult {
    sqlx::query(
        "UPDATE accounts SET status='closed',email='terminated+'||id,email_verified_at=NULL WHERE id=$1",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at)
         VALUES($1,now()-interval '50 days',now()-interval '36 days',now()-interval '31 days')",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    Retention(db.pool.clone()).run(10).await?;
    let disposed: bool = sqlx::query_scalar(
        "SELECT disposed_at IS NOT NULL FROM account_terminations WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert!(disposed);
    Ok(())
}

#[test]
fn key_format_and_flag_are_strict_and_debug_is_redacted() -> TestResult {
    let raw = "0a".repeat(32);
    let key = ArchiveKey::parse(&raw).ok_or("valid key refused")?;
    assert_eq!(key.0, [0x0a; 32]);
    assert_eq!(format!("{key:?}"), "ArchiveKey([redacted])");
    for invalid in [
        "",
        "0a",
        &"0g".repeat(32),
        &"+a".repeat(32),
        &"0a".repeat(33),
    ] {
        assert!(ArchiveKey::parse(invalid).is_none(), "{invalid}");
    }
    Ok(())
}

#[test]
fn payloads_open_only_with_the_same_key_and_source() -> TestResult {
    let key = ArchiveKey(KEY);
    let place = context("policy", MAIL, Uuid::nil());
    let (nonce, payload) = key.seal(&place, b"private value")?;
    assert!(!payload.windows(7).any(|bytes| bytes == b"private"));
    assert_eq!(key.open(&place, &nonce, &payload)?, "private value");
    assert_ne!(key.seal(&place, b"private value")?.0, nonce);
    let other = context("policy", CHANGE, Uuid::nil());
    assert!(matches!(
        key.open(&other, &nonce, &payload),
        Err(Error::Cipher)
    ));
    assert!(matches!(
        ArchiveKey([8; 32]).open(&place, &nonce, &payload),
        Err(Error::Cipher)
    ));
    Ok(())
}

#[tokio::test]
async fn postgres_backup_and_removal_commit_together() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (owner, reporter, staff) = (
        db.account().await?,
        db.account().await?,
        db.account().await?,
    );
    let (change, mail) = change(&db, owner, DUE_90).await?;
    let sanction = sanction(&db, owner, staff).await?;
    let report = report(&db, reporter, owner, Some(sanction), DUE_12).await?;
    let before = sources(&db).await?;

    // A copy that cannot be stored leaves every source row in place.
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_fixture_copy() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'refused copy'; END $$;
         CREATE TRIGGER refuse_fixture_copy BEFORE INSERT ON retention_archive
         FOR EACH ROW EXECUTE FUNCTION refuse_fixture_copy();",
    )
    .execute(&db.pool)
    .await?;
    assert!(matches!(archive(&db).run().await, Err(Error::Database(_))));
    assert_eq!(sources(&db).await?, before);
    assert!(copies(&db).await?.is_empty());
    sqlx::raw_sql("DROP TRIGGER refuse_fixture_copy ON retention_archive")
        .execute(&db.pool)
        .await?;

    // A failed removal rolls the stored copy back.
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_fixture_removal() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'refused removal'; END $$;
         CREATE TRIGGER refuse_fixture_removal BEFORE UPDATE OR DELETE ON account_email_change_mail
         FOR EACH ROW EXECUTE FUNCTION refuse_fixture_removal();
         CREATE TRIGGER refuse_fixture_removal BEFORE UPDATE ON account_email_changes
         FOR EACH ROW EXECUTE FUNCTION refuse_fixture_removal();
         CREATE TRIGGER refuse_fixture_removal BEFORE UPDATE ON player_reports
         FOR EACH ROW EXECUTE FUNCTION refuse_fixture_removal();",
    )
    .execute(&db.pool)
    .await?;
    assert!(matches!(archive(&db).run().await, Err(Error::Database(_))));
    assert_eq!(sources(&db).await?, before);
    assert!(copies(&db).await?.is_empty());
    sqlx::raw_sql(
        "DROP TRIGGER refuse_fixture_removal ON account_email_change_mail;
         DROP TRIGGER refuse_fixture_removal ON account_email_changes;
         DROP TRIGGER refuse_fixture_removal ON player_reports;",
    )
    .execute(&db.pool)
    .await?;

    let holds = "SELECT count(*) FROM wallet_credential_holds WHERE account_id=$1";
    let held: i64 = sqlx::query_scalar(holds)
        .bind(owner)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(archive(&db).run().await?, 3);
    assert_eq!(
        copies(&db).await?,
        [
            (MAIL.to_owned(), mail),
            (CHANGE.to_owned(), change),
            (REPORT.to_owned(), report)
        ]
    );
    let removed: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM account_email_change_mail WHERE id=$1)
           AND EXISTS(SELECT FROM account_email_changes WHERE id=$2
               AND old_email='removed-old' AND new_email='removed-new')
           AND EXISTS(SELECT FROM player_reports WHERE id=$3 AND evidence_summary IS NULL
               AND moderator_notes IS NULL AND public_outcome='Handled' AND sanction_id=$4)",
    )
    .bind(mail)
    .bind(change)
    .bind(report)
    .bind(sanction)
    .fetch_one(&db.pool)
    .await?;
    assert!(removed);
    let after: i64 = sqlx::query_scalar(holds)
        .bind(owner)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(after, held, "wallet holds must not change");
    let period: bool = sqlx::query_scalar(
        "SELECT bool_and(purge_after=archived_at+make_interval(days=>$1)) FROM retention_archive",
    )
    .bind(ARCHIVE_DAYS)
    .fetch_one(&db.pool)
    .await?;
    assert!(period);

    // The copy holds the complete original row.
    let (nonce, payload): (Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT nonce,payload FROM retention_archive WHERE source_table=$1")
            .bind(REPORT)
            .fetch_one(&db.pool)
            .await?;
    let place = context("sanction-evidence-12-months", REPORT, report);
    let row = ArchiveKey(KEY).open(&place, &nonce, &payload)?;
    assert!(before.contains(&row));
    assert_eq!(archive(&db).run().await?, 0);
    db.close().await
}

#[tokio::test]
async fn postgres_missing_key_or_flag_removes_nothing() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let owner = db.account().await?;
    change(&db, owner, DUE_90).await?;
    let before = sources(&db).await?;
    let key = "07".repeat(32);

    for flag in [None, Some("false"), Some("1")] {
        let off = RetentionArchive::configured(db.pool.clone(), |name| match name {
            ENABLED_ENV => flag.map(str::to_owned),
            _ => Some(key.clone()),
        });
        assert!(off.is_none(), "{flag:?}");
    }
    assert_eq!(sources(&db).await?, before);

    for value in [None, Some("invalid")] {
        let archive = RetentionArchive::configured(db.pool.clone(), |name| match name {
            ENABLED_ENV => Some("true".to_owned()),
            _ => value.map(str::to_owned),
        })
        .ok_or("enabled cleanup is absent")?;
        assert!(matches!(archive.run().await, Err(Error::Key)));
        assert_eq!(sources(&db).await?, before);
        assert!(copies(&db).await?.is_empty());
    }

    let archive = RetentionArchive::configured(db.pool.clone(), |name| match name {
        ENABLED_ENV => Some("true".to_owned()),
        KEY_ENV => Some(key.clone()),
        _ => None,
    })
    .ok_or("enabled cleanup is absent")?;
    assert_eq!(archive.run().await?, 2);
    db.close().await
}

#[tokio::test]
async fn postgres_periods_end_exactly_after_90_days_and_12_months() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (owner, reporter, staff) = (
        db.account().await?,
        db.account().await?,
        db.account().await?,
    );
    let (due_change, due_mail) = change(&db, owner, DUE_90).await?;
    change(&db, owner, OPEN_90).await?;
    let sanction = sanction(&db, owner, staff).await?;
    let due_report = report(&db, reporter, owner, Some(sanction), DUE_12).await?;
    let open_report = report(&db, reporter, owner, Some(sanction), "12 months -1 minute").await?;
    // The policy covers sanction evidence only.
    let unrelated = report(&db, reporter, owner, None, "24 months").await?;

    // A cancelled change is no longer needed from its cancellation.
    let (cancelled, cancelled_mail) = change(&db, owner, "0 days").await?;
    sqlx::query(
        "UPDATE account_email_changes SET cancelled_at=now()-interval '90 days 1 minute' WHERE id=$1",
    )
    .bind(cancelled)
    .execute(&db.pool)
    .await?;

    archive(&db).run().await?;
    assert_eq!(
        copies(&db).await?,
        [
            (MAIL.to_owned(), due_mail),
            (MAIL.to_owned(), cancelled_mail),
            (CHANGE.to_owned(), due_change),
            (CHANGE.to_owned(), cancelled),
            (REPORT.to_owned(), due_report)
        ]
    );
    assert!(has_evidence(&db, open_report).await?);
    assert!(has_evidence(&db, unrelated).await?);
    db.close().await
}

#[tokio::test]
async fn postgres_active_sanction_or_open_appeal_keeps_evidence() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (owner, reporter, staff) = (
        db.account().await?,
        db.account().await?,
        db.account().await?,
    );
    let sanction = sanction(&db, owner, staff).await?;
    let report = report(&db, reporter, owner, Some(sanction), "24 months").await?;

    for active in [
        "UPDATE sanctions SET expires_at=now()+interval '1 day' WHERE id=$1",
        "UPDATE sanctions SET status='pending',expires_at=now()-interval '1 day' WHERE id=$1",
    ] {
        sqlx::query(active).bind(sanction).execute(&db.pool).await?;
        assert_eq!(archive(&db).run().await?, 0, "{active}");
        assert!(has_evidence(&db, report).await?);
    }
    sqlx::query("UPDATE sanctions SET status='revoked' WHERE id=$1")
        .bind(sanction)
        .execute(&db.pool)
        .await?;

    sqlx::query(
        "INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message)
         VALUES($1,$2,'requested','Please review')",
    )
    .bind(sanction)
    .bind(owner)
    .execute(&db.pool)
    .await?;
    for appeal in [
        "UPDATE support_appeal_workflows SET updated_at=now()-interval '24 months' WHERE sanction_id=$1",
        "UPDATE support_appeal_workflows SET status='reviewing' WHERE sanction_id=$1",
        "UPDATE support_appeal_workflows SET status='rejected',outcome='Kept',
             updated_at=now()-interval '12 months -1 minute' WHERE sanction_id=$1",
    ] {
        sqlx::query(appeal).bind(sanction).execute(&db.pool).await?;
        assert_eq!(archive(&db).run().await?, 0, "{appeal}");
        assert!(has_evidence(&db, report).await?);
    }
    sqlx::query(
        "UPDATE support_appeal_workflows SET updated_at=now()-interval '12 months 1 minute'
         WHERE sanction_id=$1",
    )
    .bind(sanction)
    .execute(&db.pool)
    .await?;
    assert_eq!(archive(&db).run().await?, 1);
    assert!(!has_evidence(&db, report).await?);
    db.close().await
}

#[tokio::test]
async fn postgres_live_enforcement_decision_keeps_evidence() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (owner, reporter) = (db.account().await?, db.account().await?);
    let report = report(&db, reporter, owner, None, "24 months").await?;
    let decision: Uuid = sqlx::query_scalar(
        "INSERT INTO support_enforcement_decisions(id,account_id,character_id,profile,revision,
             local_only,revoked,effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
         VALUES(uuidv7(),$1,uuidv7(),'MUTE',1,true,false,1,
             floor(extract(epoch FROM now()+interval '1 day')*1000)::bigint,1,1,'Reason')
         RETURNING id",
    )
    .bind(owner)
    .fetch_one(&db.pool)
    .await?;
    sqlx::query("UPDATE player_reports SET enforcement_decision_id=$2 WHERE id=$1")
        .bind(report)
        .bind(decision)
        .execute(&db.pool)
        .await?;
    assert_eq!(archive(&db).run().await?, 0);
    assert!(has_evidence(&db, report).await?);
    sqlx::query("UPDATE support_enforcement_decisions SET expires_at_ms=2 WHERE id=$1")
        .bind(decision)
        .execute(&db.pool)
        .await?;
    assert_eq!(archive(&db).run().await?, 1);
    assert!(!has_evidence(&db, report).await?);
    db.close().await
}

#[tokio::test]
async fn postgres_referral_invitation_keeps_replaced_addresses() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (owner, inviter) = (db.account().await?, db.account().await?);
    let (change, _) = change(&db, owner, DUE_90).await?;
    sqlx::query(
        "INSERT INTO referral_email_invitations(inviter_id,recipient,kind)
         SELECT $1,upper(old_email),'new' FROM account_email_changes WHERE id=$2",
    )
    .bind(inviter)
    .bind(change)
    .execute(&db.pool)
    .await?;
    assert_eq!(archive(&db).run().await?, 1, "only the mail is due");
    sqlx::query("DELETE FROM referral_email_invitations WHERE inviter_id=$1")
        .bind(inviter)
        .execute(&db.pool)
        .await?;
    assert_eq!(archive(&db).run().await?, 1);
    copy_of(&db, CHANGE, change).await?;
    db.close().await
}

#[tokio::test]
async fn postgres_two_workers_archive_each_row_once() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let owner = db.account().await?;
    for _ in 0..12 {
        change(&db, owner, DUE_90).await?;
    }
    let (first, second) = (archive(&db), archive(&db));
    let (first, second) = tokio::join!(first.run(), second.run());
    let mut removed = first? + second?;
    // Rows skipped because the other worker held a lock wait for the next run.
    removed += archive(&db).run().await?;
    assert_eq!(removed, 24);
    assert_eq!(copies(&db).await?.len(), 24);
    db.close().await
}

#[tokio::test]
async fn postgres_restore_returns_the_row_and_refuses_a_duplicate() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (owner, reporter, staff) = (
        db.account().await?,
        db.account().await?,
        db.account().await?,
    );
    let actor = admin(&db).await?;
    let (change, mail) = change(&db, owner, DUE_90).await?;
    let sanction = sanction(&db, owner, staff).await?;
    let report = report(&db, reporter, owner, Some(sanction), DUE_12).await?;
    let before = sources(&db).await?;
    let archive = archive(&db);
    assert_eq!(archive.run().await?, 3);

    let listed = archive.list(actor, owner).await?;
    assert_eq!(listed.len(), 3);
    assert!(listed.iter().all(|copy| copy.restored_at.is_none()));
    let report_copy = copy_of(&db, REPORT, report).await?;
    assert!(matches!(
        archive.restore(staff, report_copy).await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        archive.list(staff, owner).await,
        Err(Error::Unauthorized)
    ));
    let wrong = RetentionArchive::new(db.pool.clone(), Some(ArchiveKey([8; 32])));
    assert!(matches!(
        wrong.restore(actor, report_copy).await,
        Err(Error::Cipher)
    ));
    assert!(matches!(
        archive.restore(actor, Uuid::now_v7()).await,
        Err(Error::NotFound)
    ));

    for (table, key) in [(CHANGE, change), (MAIL, mail), (REPORT, report)] {
        let copy = copy_of(&db, table, key).await?;
        archive.restore(actor, copy).await?;
        assert!(matches!(
            archive.restore(actor, copy).await,
            Err(Error::SourceExists)
        ));
        let audited: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE actor=$1 AND target=$2
               AND action='identity.retention_restored' AND after->>'source_table'=$3",
        )
        .bind(actor)
        .bind(copy.to_string())
        .bind(table)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(audited, 1);
    }
    assert_eq!(sources(&db).await?, before);
    // The next run leaves a restored row in place until its copy is purged.
    assert_eq!(archive.run().await?, 0);
    assert_eq!(sources(&db).await?, before);
    db.close().await
}

#[tokio::test]
async fn postgres_copies_are_purged_after_90_days() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let owner = db.account().await?;
    let (change, mail) = change(&db, owner, DUE_90).await?;
    let archive = archive(&db);
    assert_eq!(archive.run().await?, 2);
    let age = "UPDATE retention_archive SET archived_at=archived_at-$2::interval,
                   purge_after=purge_after-$2::interval WHERE source_key=$1";
    for (key, interval) in [(change, OPEN_90), (mail, DUE_90)] {
        sqlx::query(age)
            .bind(key)
            .bind(interval)
            .execute(&db.pool)
            .await?;
    }
    // Expired copies go even when the key is no longer available.
    let keyless = RetentionArchive::new(db.pool.clone(), None);
    assert!(matches!(keyless.run().await, Err(Error::Key)));
    assert_eq!(copies(&db).await?, [(CHANGE.to_owned(), change)]);
    db.close().await
}

#[tokio::test]
async fn postgres_disposal_removes_copies_and_keeps_other_accounts() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (subject, other, reporter, staff) = (
        db.account().await?,
        db.account().await?,
        db.account().await?,
        db.account().await?,
    );
    change(&db, subject, DUE_90).await?;
    let (other_change, other_mail) = change(&db, other, DUE_90).await?;
    let subject_sanction = sanction(&db, subject, staff).await?;
    let other_sanction = sanction(&db, other, staff).await?;
    // A copy concerns the reporter and the reported account.
    report(&db, reporter, subject, Some(subject_sanction), DUE_12).await?;
    let other_report = report(&db, reporter, other, Some(other_sanction), DUE_12).await?;
    let archive = archive(&db);
    assert_eq!(archive.run().await?, 6);

    dispose(&db, subject).await?;
    let kept = [
        (MAIL.to_owned(), other_mail),
        (CHANGE.to_owned(), other_change),
        (REPORT.to_owned(), other_report),
    ];
    assert_eq!(copies(&db).await?, kept);

    // Evidence about a disposed account is not copied again.
    let late = report(&db, reporter, subject, Some(subject_sanction), DUE_12).await?;
    assert_eq!(archive.run().await?, 0);
    assert!(has_evidence(&db, late).await?);
    assert_eq!(copies(&db).await?, kept);

    // The hourly run also removes a copy that the disposal trigger missed.
    sqlx::query(
        "UPDATE retention_archive SET account_ids=account_ids||$1::uuid WHERE source_table=$2",
    )
    .bind(subject)
    .bind(REPORT)
    .execute(&db.pool)
    .await?;
    archive.run().await?;
    assert_eq!(copies(&db).await?, kept[..2]);
    db.close().await
}

#[tokio::test]
async fn postgres_undue_rows_of_another_account_stay_untouched() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let other = db.account().await?;
    change(&db, other, OPEN_90).await?;
    let before = sources(&db).await?;
    let owner = db.account().await?;
    change(&db, owner, DUE_90).await?;
    assert_eq!(archive(&db).run().await?, 2);
    let after = sources(&db).await?;
    assert!(before.iter().all(|row| after.contains(row)));
    db.close().await
}
