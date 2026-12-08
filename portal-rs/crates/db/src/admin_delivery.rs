//! Lock prefix shared by delivery authorization and credential writers.

use sqlx::{Postgres, Transaction};

pub async fn lock_authority_writer(tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
    crate::mutation_budget(tx).await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('admin-control-ownership',0))",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('admin-control-http',0))")
        .execute(&mut **tx)
        .await?;
    Ok(())
}
