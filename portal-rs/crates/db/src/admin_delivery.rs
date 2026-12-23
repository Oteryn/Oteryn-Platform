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

/// Shared form of [`lock_authority_writer`] for a sign-in on an anonymous session.
/// It adds authority and revokes none, so it only has to exclude the writers.
/// Never take the exclusive form in the same transaction: roll back first.
pub async fn lock_anonymous_sign_in(tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
    crate::mutation_budget(tx).await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('admin-control-ownership',0))",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended('admin-control-http',0))")
        .execute(&mut **tx)
        .await?;
    Ok(())
}
