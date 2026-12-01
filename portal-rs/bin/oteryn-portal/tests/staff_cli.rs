//! Operator grants against an isolated PostgreSQL schema.
use sqlx::AssertSqlSafe;
use std::process::Command;
use uuid::Uuid;

#[tokio::test]
async fn staff_grant_role_refuses_grant_authority_and_audits_ordinary_grant_once()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = oteryn_db::lazy_pool(&url)?;
    let schema = format!("staff_cli_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let pool = oteryn_db::lazy_pool(&scoped)?;
    oteryn_db::migrate(&pool).await?;
    let email = "staff-cli@example.test";
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
         VALUES ($1,'fixture','en','active',now()) RETURNING id",
    )
    .bind(email)
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "WITH custom AS (INSERT INTO roles(key) VALUES ('grant_authority') RETURNING id)
         INSERT INTO role_permissions(role_id, permission)
         SELECT id, permission FROM custom CROSS JOIN (VALUES ('admin.access'), ('admin.roles.grant')) AS p(permission)",
    ).execute(&pool).await?;
    let command = |email, role| {
        Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
            .args([
                "admin-cli",
                "staff",
                "grant-role",
                "--email",
                email,
                "--role",
                role,
            ])
            .env_clear()
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_DATABASE_URL", &scoped)
            .output()
    };
    assert_eq!(command(email, "grant_authority")?.status.code(), Some(2));
    assert_eq!(command("invalid-email", "support")?.status.code(), Some(2));
    for expected in ["Role granted\n", "Role already assigned\n"] {
        let result = command(email, "support")?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(String::from_utf8(result.stdout)?, expected);
    }
    let roles: Vec<String> = sqlx::query_scalar(
        "SELECT r.key FROM account_roles ar JOIN roles r ON r.id=ar.role_id WHERE ar.account_id=$1",
    )
    .bind(account)
    .fetch_all(&pool)
    .await?;
    assert_eq!(roles, ["support"]);
    let source: Vec<String> = sqlx::query_scalar(
        "SELECT actor_source FROM audit_log WHERE action='rbac.role.granted' AND target=$1",
    )
    .bind(account.to_string())
    .fetch_all(&pool)
    .await?;
    assert_eq!(source, ["operator-cli"]);
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}
