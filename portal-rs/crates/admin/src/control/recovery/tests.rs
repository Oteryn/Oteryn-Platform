use oteryn_db::test_support::{create_fixture_schema, drop_fixture_schema, global_lock_guard};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(super) async fn database() -> Result<(PgPool, PgPool, String), Box<dyn std::error::Error>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("recovery_{}", Uuid::now_v7().simple());
    create_fixture_schema(&root, &schema).await?;
    let pool = PgPoolOptions::new()
        .connect_with(
            url.parse::<sqlx::postgres::PgConnectOptions>()?
                .options([("search_path", &schema)]),
        )
        .await?;
    oteryn_db::migrate(&pool).await?;
    Ok((pool, root, schema))
}

#[tokio::test]
async fn gpo0_recovery_authorization_schema() -> TestResult {
    let _guard = global_lock_guard().await?;
    let (pool, root, schema) = database().await?;
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns
         WHERE table_schema=$1 AND table_name='admin_control_recovery_authorizations'
         ORDER BY ordinal_position",
    )
    .bind(&schema)
    .fetch_all(&pool)
    .await?;
    pool.close().await;
    drop_fixture_schema(&root, &schema).await?;
    assert_eq!(
        columns,
        [
            "id",
            "admin_id",
            "request_id",
            "dispatch_digest",
            "capability",
            "created_at",
            "expires_at",
            "consumed_at",
            "session_id",
        ]
    );
    Ok(())
}
