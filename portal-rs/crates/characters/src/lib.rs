//! Account character projection, character create intents and public profiles (design T18, T22, T23).
pub mod commands;

pub mod lcfa;
pub mod name_policy;
pub mod restore;

pub mod badges;
pub mod bootstrap;
pub mod create_web;
pub mod overview;
pub mod ownership;

pub mod profile;
pub mod services;

/// Shared portal navigation registration.
pub mod navigation;

#[cfg(test)]
mod test_support {
    use sqlx::{AssertSqlSafe, PgPool};

    /// A fully migrated fixture has hundreds of relations and dependent objects.
    /// Drop tables in separate transactions so cleanup releases their locks in batches.
    pub(crate) async fn drop_migrated_schema(
        pool: &PgPool,
        schema: &str,
    ) -> Result<(), sqlx::Error> {
        let batches: Vec<String> = sqlx::query_scalar(
            "SELECT 'DROP TABLE IF EXISTS ' || string_agg(name, ', ') || ' CASCADE'
             FROM (
                 SELECT pg_catalog.format('%I.%I', n.nspname, c.relname) AS name,
                        (row_number() OVER (ORDER BY c.oid) - 1) / 24 AS batch
                 FROM pg_catalog.pg_class c
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = $1 AND c.relkind IN ('r', 'p')
             ) AS tables_to_drop GROUP BY batch ORDER BY batch",
        )
        .bind(schema)
        .fetch_all(pool)
        .await?;
        for batch in batches {
            sqlx::query(AssertSqlSafe(batch)).execute(pool).await?;
        }
        oteryn_db::test_support::drop_fixture_schema(pool, schema).await
    }
}
