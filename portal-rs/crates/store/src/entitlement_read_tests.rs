use super::*;
use sqlx::{Connection, PgPool, migrate::MigrateDatabase, postgres::PgConnectOptions};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn test_options() -> Result<PgConnectOptions, Box<dyn std::error::Error>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")
        .map_err(|_| "PORTAL_TEST_DATABASE_URL is required for entitlement read tests")?;
    Ok(url.parse()?)
}

#[tokio::test]
async fn entitlement_reads_are_unavailable_when_disabled() -> TestResult {
    // See entitlement_config.rs:28 for exact opt-in parsing coverage.
    let mut connection = PgConnection::connect_with(&test_options()?).await?;
    let mut tx = connection.begin().await?;
    assert!(sqlx::query("SELECT 1 / 0").execute(&mut *tx).await.is_err());

    // PostgreSQL would reject any subsequent query in the aborted transaction.
    let reads = EntitlementRead::new(EntitlementLedgerFlags::default());
    let account = Uuid::now_v7();
    assert!(matches!(
        reads.account_history(&mut tx, account, 0, 1).await,
        Err(ReadError::Unavailable)
    ));
    assert!(matches!(
        reads
            .historical_character_issuance(&mut tx, account, 0, 1)
            .await,
        Err(ReadError::Unavailable)
    ));
    assert!(matches!(
        reads
            .account_reservation_history(&mut tx, account, 0, 1)
            .await,
        Err(ReadError::Unavailable)
    ));
    assert!(matches!(
        reads.current_rights(&mut tx, account, 0, 1).await,
        Err(ReadError::Unavailable)
    ));
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn entitlement_runtime_reads_are_scoped_ordered_and_bounded() -> TestResult {
    check_disposable_database(false).await
}

#[tokio::test]
async fn entitlement_runtime_reads_use_the_non_public_platform_schema() -> TestResult {
    check_disposable_database(true).await
}

async fn check_disposable_database(isolated_schema: bool) -> TestResult {
    let options = test_options()?.database(&format!("ent2_{}", Uuid::now_v7().simple()));
    let url = sqlx::ConnectOptions::to_url_lossy(&options);
    sqlx::Postgres::create_database(url.as_str()).await?;
    let pool = PgPool::connect_with(options).await?;
    let result = check_runtime_reads(&pool, isolated_schema).await;
    pool.close().await;
    sqlx::Postgres::drop_database(url.as_str()).await?;
    result
}

async fn check_runtime_reads(pool: &PgPool, isolated_schema: bool) -> TestResult {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(
        "DO $$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'oteryn_portal')
              THEN CREATE ROLE oteryn_portal NOLOGIN; END IF; END $$",
    )
    .execute(&mut *tx)
    .await?;
    let ledger_schema: String = if isolated_schema {
        sqlx::raw_sql(
            "CREATE SCHEMA ent2_platform;
             GRANT USAGE ON SCHEMA ent2_platform TO oteryn_portal;
             SET LOCAL search_path TO ent2_platform",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query_scalar("SELECT 'entitlement_' || md5('ent2_platform')")
            .fetch_one(&mut *tx)
            .await?
    } else {
        "entitlement".into()
    };
    for ddl in [
        include_str!("../../../migrations/20261105155256_t03_accounts.sql"),
        include_str!("../../../migrations/20261105160200_t28_catalog.sql"),
        include_str!("../../../migrations/20261208161000_ent_1_generic_entitlement.sql"),
        include_str!("../../../migrations/20261209100000_ent_2_entitlement_read_grant.sql"),
    ] {
        sqlx::raw_sql(ddl).execute(&mut *tx).await?;
    }
    let seed = SEED.replace("entitlement.", &format!("{ledger_schema}."));
    sqlx::raw_sql(AssertSqlSafe(seed)).execute(&mut *tx).await?;
    let accounts: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM accounts ORDER BY email")
        .fetch_all(&mut *tx)
        .await?;
    let [a, b, empty]: [Uuid; 3] = accounts.try_into().map_err(|rows: Vec<Uuid>| {
        format!("expected three fixture accounts, got {}", rows.len())
    })?;

    let rights: Vec<(Uuid, Uuid, Option<Uuid>, Uuid)> = sqlx::query_as(
        "SELECT account_id, entitlement_id, character_id, reservation_id
         FROM fixture_rights ORDER BY n",
    )
    .fetch_all(&mut *tx)
    .await?;
    let reads = EntitlementRead::new(EntitlementLedgerFlags::from_lookup(|_| Some("true".into())));
    sqlx::query("SET LOCAL ROLE oteryn_portal")
        .execute(&mut *tx)
        .await?;

    for account in [a, b, empty] {
        let mut account_rights = Vec::new();
        let mut character_rights = Vec::new();
        let mut history = Vec::new();
        let mut reservations = Vec::new();
        for (index, &(owner, id, character, reservation)) in rights.iter().enumerate() {
            if owner != account {
                continue;
            }
            if character.is_some() {
                character_rights.push(id);
                continue;
            }
            let n = index + 1;
            let head = match n {
                1 => 3,
                2 | 102 | 103 => 2,
                _ => 1,
            };
            account_rights.push((id, head));
            history.extend((1..=head).map(|revision| (id, revision)));
            if head > 1 {
                reservations.push((reservation, id, 2, (n == 1).then_some(3)));
            }
        }
        reservations.sort_by_key(|row| row.0);

        let account_history = reads.account_history(&mut tx, account, 0, u32::MAX).await?;
        assert_eq!(
            account_history
                .iter()
                .map(|row| (row.snapshot.entitlement_id, row.revision))
                .collect::<Vec<_>>(),
            history[..history.len().min(MAX_PAGE_SIZE as usize)],
        );
        for row in &account_history {
            assert_eq!(row.snapshot.product_version, u64::MAX.to_string());
        }
        let issuance = reads
            .historical_character_issuance(&mut tx, account, 0, 10)
            .await?;
        assert_eq!(
            issuance
                .iter()
                .map(|row| row.entitlement_id)
                .collect::<Vec<_>>(),
            character_rights
        );
        let actual_reservations = reads
            .account_reservation_history(&mut tx, account, 0, 10)
            .await?;
        assert_eq!(
            actual_reservations
                .iter()
                .map(|row| (
                    row.reservation_id,
                    row.entitlement_id,
                    row.reserve_revision,
                    row.settlement_revision
                ))
                .collect::<Vec<_>>(),
            reservations,
        );
        for row in actual_reservations {
            assert_eq!(
                row.settlement_kind.as_deref(),
                row.settlement_revision.map(|_| "settle_completed")
            );
        }
        let current = reads.current_rights(&mut tx, account, 0, u32::MAX).await?;
        assert_eq!(
            current
                .iter()
                .map(|row| (row.snapshot.entitlement_id, row.head))
                .collect::<Vec<_>>(),
            account_rights[..account_rights.len().min(MAX_PAGE_SIZE as usize)],
        );
        let next = reads
            .current_rights(&mut tx, account, MAX_PAGE_SIZE, 1)
            .await?;
        assert_eq!(
            next.iter()
                .map(|row| (row.snapshot.entitlement_id, row.head))
                .collect::<Vec<_>>(),
            account_rights
                .get(MAX_PAGE_SIZE as usize)
                .copied()
                .into_iter()
                .collect::<Vec<_>>(),
        );
    }

    // ENT-1 checks its ungranted role and trigger functions (entitlement_ledger.rs:1163).
    // Check the actual grantee after ENT-2, including column-level write privileges.
    let writable: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_class c
         WHERE c.relnamespace = $1::regnamespace AND c.relkind = 'r'
           AND (has_table_privilege(c.oid, 'INSERT, UPDATE')
                OR has_any_column_privilege(c.oid, 'INSERT, UPDATE'))",
    )
    .bind(&ledger_schema)
    .fetch_all(&mut *tx)
    .await?;
    assert!(writable.is_empty(), "runtime can write {writable:?}");
    tx.rollback().await?;
    Ok(())
}

const SEED: &str = "
INSERT INTO accounts (email, password_hash, status, locale)
VALUES ('a@example.test', 'fixture', 'active', 'en'),
       ('b@example.test', 'fixture', 'active', 'en'),
       ('empty@example.test', 'fixture', 'active', 'en');

INSERT INTO entitlement.policy_artifacts
VALUES (uuidv7(), 1, sha256('read fixture'::bytea), 'read fixture'::bytea);

INSERT INTO entitlement.product_versions
    (product_id, product_version, entitlement_type, profile, scope, allow_open_end,
     allow_hold, release_rejected, post_delivery, artifact_id, artifact_revision, artifact_digest)
SELECT product_id, 18446744073709551615, 'service', 'D', scope, true,
       false, false, 'deny_future_use', artifact_id, artifact_revision, digest
FROM entitlement.policy_artifacts
CROSS JOIN (VALUES ('oteryn.read_account', 'account'), ('oteryn.read_character', 'character'))
    AS products(product_id, scope);

INSERT INTO entitlement.activation SELECT product_id, product_version FROM entitlement.product_versions;

CREATE TEMP TABLE fixture_rights ON COMMIT DROP AS
SELECT n, accounts.id AS account_id,
       ('00000000-0000-7000-8000-' || lpad(n::text, 12, '0'))::uuid AS entitlement_id,
       CASE WHEN n > 103 THEN uuidv7() END AS character_id,
       ('00000000-0000-7000-8000-' || lpad((108 - n)::text, 12, '0'))::uuid AS reservation_id,
       uuidv7() AS source_id, uuidv7() AS delivery_id, uuidv7() AS authority_id
FROM generate_series(1, 107) n
JOIN accounts ON accounts.email =
    CASE WHEN n BETWEEN 102 AND 103 OR n > 105 THEN 'b@example.test' ELSE 'a@example.test' END;

INSERT INTO entitlement.rights
    (entitlement_id, product_id, product_version, profile, scope, allow_open_end,
     account_id, character_id, issued_for_account_id)
SELECT entitlement_id, product_id, product_version, profile, scope, allow_open_end,
       CASE WHEN character_id IS NULL THEN account_id END, character_id,
       CASE WHEN character_id IS NOT NULL THEN account_id END
FROM fixture_rights
JOIN entitlement.product_versions
     ON scope = CASE WHEN character_id IS NULL THEN 'account' ELSE 'character' END
ORDER BY n DESC;

INSERT INTO entitlement.events
    (entitlement_id, revision, operation_id, request_bytes, request_digest,
     event_kind, state, effective_from, cause_kind, cause_id, decision_at)
SELECT entitlement_id, 1, uuidv7(), 'grant', sha256('grant'), 'grant_active', 'active',
       date_trunc('second', now()), 'admin_grant', source_id, now()
FROM fixture_rights ORDER BY n DESC;

INSERT INTO entitlement.source_events
    (source_kind, source_record_id, source_unit, entitlement_id, revision, product_id, product_version)
SELECT 'admin_grant', f.source_id, 0, r.entitlement_id, 1, r.product_id, r.product_version
FROM fixture_rights f JOIN entitlement.rights r USING (entitlement_id);

INSERT INTO entitlement.events
    (entitlement_id, revision, operation_id, request_bytes, request_digest,
     event_kind, state, effective_from, reservation_id, cause_kind, cause_id, decision_at)
SELECT entitlement_id, 2, uuidv7(), 'reserve', sha256('reserve'), 'reserve', 'reserved',
       date_trunc('second', now()), reservation_id, 'fixture_use', delivery_id, now()
FROM fixture_rights WHERE n IN (1, 2, 102, 103);

INSERT INTO entitlement.reservations
    (reservation_id, entitlement_id, reserve_revision, requesting_account_id, intended_character_id,
     service_key, service_version, delivery_operation_id, character_operation_id)
SELECT reservation_id, entitlement_id, 2, account_id, uuidv7(),
       'fixture.service', 1, delivery_id, authority_id
FROM fixture_rights WHERE n IN (1, 2, 102, 103);

UPDATE entitlement.rights SET head = 2
WHERE entitlement_id IN (SELECT entitlement_id FROM fixture_rights WHERE n IN (1, 2, 102, 103));

INSERT INTO entitlement.events
    (entitlement_id, revision, operation_id, request_bytes, request_digest,
     event_kind, state, effective_from, reservation_id, cause_kind, cause_id, decision_at)
SELECT entitlement_id, 3, uuidv7(), 'settle', sha256('settle'), 'settle_completed', 'consumed',
       date_trunc('second', now()), reservation_id, 'character_authority', authority_id, now()
FROM fixture_rights WHERE n = 1;

UPDATE entitlement.rights SET head = 3
WHERE entitlement_id = (SELECT entitlement_id FROM fixture_rights WHERE n = 1);

SET CONSTRAINTS ALL IMMEDIATE;
";
