use sqlx::{Acquire, AssertSqlSafe, Connection, PgConnection};

const ENT6: &str =
    include_str!("../../../migrations/20261209120000_ent_6_entitlement_issuance_functions.sql");

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn entitlement_issuance_grants_are_scoped_and_repeatable() -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")
        .map_err(|_| "PORTAL_TEST_DATABASE_URL is required for ENT-6 grant tests")?;
    let mut connection = PgConnection::connect(&url).await?;
    let mut tx = Connection::begin(&mut connection).await?;
    let platform: String = sqlx::query_scalar("SELECT 'ent6_' || replace(uuidv7()::text, '-', '')")
        .fetch_one(&mut *tx)
        .await?;
    let database: String = sqlx::query_scalar("SELECT format('%I', current_database())")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE ROLE {platform} NOLOGIN;
         GRANT CREATE ON DATABASE {database} TO {platform};
         CREATE SCHEMA {platform} AUTHORIZATION {platform};
         SET LOCAL search_path = {platform}"
    )))
    .execute(&mut *tx)
    .await?;

    let issuer_exists =
        "SELECT EXISTS (SELECT FROM pg_roles WHERE rolname = 'oteryn_entitlement_issuer')";
    let before: bool = sqlx::query_scalar(issuer_exists)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::raw_sql(ENT6).execute(&mut *tx).await?;
    assert_eq!(
        sqlx::query_scalar::<_, bool>(issuer_exists)
            .fetch_one(&mut *tx)
            .await?,
        before
    );

    sqlx::raw_sql(
        "DO $$ BEGIN
            IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'oteryn_portal') THEN
                CREATE ROLE oteryn_portal NOLOGIN;
            END IF;
         END $$",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(AssertSqlSafe(format!("SET LOCAL ROLE {platform}")))
        .execute(&mut *tx)
        .await?;
    for ddl in [
        include_str!("../../../migrations/20261105155256_t03_accounts.sql"),
        include_str!("../../../migrations/20261105160200_t28_catalog.sql"),
        include_str!("../../../migrations/20261208161000_ent_1_generic_entitlement.sql"),
        include_str!("../../../migrations/20261209100000_ent_2_entitlement_read_grant.sql"),
        ENT6,
    ] {
        sqlx::raw_sql(ddl).execute(&mut *tx).await?;
    }

    assert_eq!(
        sqlx::query_scalar::<_, bool>(issuer_exists)
            .fetch_one(&mut *tx)
            .await?,
        before,
        "an unprivileged migrator cannot bootstrap a cluster role"
    );
    sqlx::query("RESET ROLE").execute(&mut *tx).await?;
    for _ in 0..2 {
        sqlx::raw_sql(ENT6).execute(&mut *tx).await?;
    }

    let ledger: String = sqlx::query_scalar("SELECT 'entitlement_' || md5($1)")
        .bind(&platform)
        .fetch_one(&mut *tx)
        .await?;
    let issuance: String = sqlx::query_scalar(
        "SELECT proname FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
         WHERE n.nspname = $1 AND has_function_privilege('oteryn_entitlement_issuer', p.oid, 'EXECUTE')
           AND p.prosecdef AND p.proowner = $2::text::regrole
           AND NOT has_function_privilege('oteryn_portal', p.oid, 'EXECUTE')
           AND NOT EXISTS (SELECT FROM aclexplode(p.proacl) acl WHERE acl.grantee = 0)",
    )
    .bind(&ledger)
    .bind(&platform)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(issuance, "issue_admin_account_grant");
    let callable: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
         WHERE n.nspname = $1 AND has_function_privilege('oteryn_entitlement_issuer', p.oid, 'EXECUTE')",
    )
    .bind(&ledger)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(callable, 1);
    let scoped_role: bool = sqlx::query_scalar(
        "SELECT NOT rolcanlogin AND NOT pg_has_role('oteryn_portal', oid, 'MEMBER')
         FROM pg_roles WHERE rolname = 'oteryn_entitlement_issuer'",
    )
    .fetch_one(&mut *tx)
    .await?;
    assert!(scoped_role);

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = $1 AND c.relkind = 'r' ORDER BY c.relname",
    )
    .bind(&ledger)
    .fetch_all(&mut *tx)
    .await?;
    assert_eq!(
        tables,
        [
            "activation",
            "events",
            "policy_artifacts",
            "product_versions",
            "reservations",
            "rights",
            "source_events",
            "store_units"
        ]
    );
    for role in ["oteryn_portal", "oteryn_entitlement_issuer"] {
        let writes: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = $1 AND
               (has_table_privilege($2::text, c.oid, 'INSERT, UPDATE, DELETE, TRUNCATE')
                OR has_any_column_privilege($2::text, c.oid, 'INSERT, UPDATE'))",
        )
        .bind(&ledger)
        .bind(role)
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(writes, 0, "{role}");
    }

    sqlx::query("SET LOCAL ROLE oteryn_portal")
        .execute(&mut *tx)
        .await?;
    for statement in [
        format!("INSERT INTO {ledger}.rights DEFAULT VALUES"),
        format!("UPDATE {ledger}.rights SET head = 1"),
        format!("DELETE FROM {ledger}.rights"),
        format!(
            "SELECT * FROM {ledger}.issue_admin_account_grant(NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL)"
        ),
    ] {
        let mut attempt = tx.begin().await?;
        let error = sqlx::query(AssertSqlSafe(statement))
            .execute(&mut *attempt)
            .await
            .err()
            .ok_or("runtime role unexpectedly had issuance access")?;
        assert_eq!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("42501")
        );
        attempt.rollback().await?;
    }
    tx.rollback().await?;
    Ok(())
}
