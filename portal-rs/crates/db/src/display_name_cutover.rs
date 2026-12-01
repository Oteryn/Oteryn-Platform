use sqlx::{
    Connection, PgConnection,
    migrate::{Migrate, MigrateError, Migrator},
};

pub(super) const CANONICAL_DISPLAY_NAME: i64 = 20261202102900;
const DISPLAY_NAME_REVISION: i64 = 20261207100070;

pub(super) async fn apply(
    connection: &mut PgConnection,
    migrator: &Migrator,
) -> Result<(), MigrateError> {
    migrator
        .run_direct(Some(CANONICAL_DISPLAY_NAME - 1), connection, false)
        .await?;

    let prepared: bool = sqlx::query_scalar(
        "SELECT to_regclass(format('%I.account_display_name_reconciliation', current_schema()))
                IS NOT NULL",
    )
    .fetch_one(&mut *connection)
    .await?;
    if !prepared {
        let mut tx = connection.begin().await?;
        sqlx::raw_sql(include_str!("prepare_display_name_cutover.sql"))
            .execute(&mut *tx)
            .await?;
        // Keep the snapshot and write freeze while an operator reconciles it.
        tx.commit().await?;
    }

    let mut tx = connection.begin().await?;
    sqlx::query(
        "LOCK TABLE accounts, account_display_name_reconciliation IN ACCESS EXCLUSIVE MODE",
    )
    .execute(&mut *tx)
    .await?;
    let unresolved: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_display_name_reconciliation WHERE choice IS NULL)",
    )
    .fetch_one(&mut *tx)
    .await?;
    if unresolved {
        return Err(sqlx::Error::Protocol(
            "display-name reconciliation required; see portal-rs/README.md".into(),
        )
        .into());
    }

    // Keep the table lock through the original migration and revision setup.
    // Equal inputs make either branch of the original CASE choose the agreed value.
    sqlx::raw_sql(
        "DROP TRIGGER freeze_legacy_display_names ON accounts;
         DROP FUNCTION freeze_legacy_display_names();
         WITH resolved AS (
             SELECT account_id, CASE choice WHEN 'account' THEN account_name ELSE profile_name END AS name
             FROM account_display_name_reconciliation
         )
         UPDATE accounts SET display_name=resolved.name, profile_display_name=resolved.name
         FROM resolved WHERE accounts.id=resolved.account_id;
         DROP TABLE account_display_name_reconciliation;",
    )
    .execute(&mut *tx)
    .await?;

    for version in [CANONICAL_DISPLAY_NAME, DISPLAY_NAME_REVISION] {
        let migration = migrator
            .iter()
            .find(|migration| migration.version == version)
            .ok_or(MigrateError::VersionMissing(version))?;
        tx.apply(&migrator.table_name, migration).await?;
    }
    tx.commit().await?;
    Ok(())
}
