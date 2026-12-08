//! Short transactions for background account sweeps. Foreground mutations keep
//! their normal budget and take priority over contested background work.
use sqlx::{PgPool, Postgres, Transaction};

pub(crate) async fn begin(pool: &PgPool) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "SELECT set_config('lock_timeout','50ms',true),
                        set_config('oteryn.mutation_lock_cap_ms','50',true),
                        set_config('statement_timeout','3s',true)",
    )
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

pub(crate) fn contested(error: &sqlx::Error) -> bool {
    error.as_database_error().is_some_and(|error| {
        matches!(
            error.code().as_deref(),
            Some("55P03" | "57014" | "40P01" | "40001")
        )
    })
}
