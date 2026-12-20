// SOURCE: crates/identity/src/login_test_db.rs; isolated PostgreSQL test harness.
// Isolated PostgreSQL schema for email-change integration tests.
use sqlx::PgPool;
pub struct Database {
    pub pool: PgPool,
    admin: PgPool,
    pub schema: String,
    presence: Option<(sqlx::PgConnection, sqlx::PgConnection)>,
}
impl Database {
    pub async fn open() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED email-change PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("email_change_test_{}", uuid::Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let pool = Self::connect(&schema, &admin.connect_options()).await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
            presence: None,
        }))
    }

    pub async fn open_ready() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Some(mut db) = Self::open().await? else {
            return Ok(None);
        };
        db.presence = Some(db.advertise_email_change().await?);
        Ok(Some(db))
    }

    pub async fn advertise_email_change(
        &self,
    ) -> Result<(sqlx::PgConnection, sqlx::PgConnection), sqlx::Error> {
        use super::readiness::{Role, advertise};

        let origin = "https://portal.example.invalid";
        Ok((
            advertise(&self.pool, Role::Web, origin).await?,
            advertise(&self.pool, Role::Worker, origin).await?,
        ))
    }

    pub async fn connect(
        schema: &str,
        options: &sqlx::postgres::PgConnectOptions,
    ) -> Result<PgPool, sqlx::Error> {
        let path = schema.to_owned();
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect_with(options.clone())
            .await
    }
    pub async fn close(self) -> Result<(), Box<dyn std::error::Error>> {
        drop(self.presence);
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
