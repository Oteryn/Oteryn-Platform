use crate::{AccountId, passkeys::Passkeys};
use sqlx::PgPool;

pub async fn seed(pool: &PgPool, account: AccountId, confirmed: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO account_passkeys(account_id,credential_id,credential,created_at)
         VALUES ($1,uuid_send($1),'{}',now()-interval '1 year')",
    )
    .bind(account)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO passkey_ceremonies(token_hash,session_hash,account_id,purpose,state)
         VALUES ($1,$1,$2,'register','{}')",
    )
    .bind(account.as_bytes().repeat(2))
    .bind(account)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at,created_at)
         VALUES ($1,'$argon2id$fixture',CASE WHEN $2 THEN now()-interval '1 year' END,
                 now()-interval '1 year')",
    )
    .bind(account)
    .bind(confirmed)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn assert_revoked(
    pool: &PgPool,
    account: AccountId,
    revoked: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    assert_passkeys_and_key(pool, account, revoked, revoked).await
}

/// An e-mailed reset removes passkeys but keeps a confirmed recovery key.
pub async fn assert_passkeys_and_key(
    pool: &PgPool,
    account: AccountId,
    revoked: bool,
    key_revoked_expected: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let passkeys = Passkeys::new(pool.clone(), "example.test", "https://example.test")
        .map_err(|error| format!("passkey service: {error:?}"))?;
    let listed = passkeys
        .list(account)
        .await
        .map_err(|error| format!("passkey list: {error:?}"))?;
    assert_eq!(listed.len(), usize::from(!revoked));
    let (ceremony, key_revoked, used, events): (bool, bool, bool, i64) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM passkey_ceremonies WHERE account_id=$1),
                revoked_at IS NOT NULL, used_at IS NOT NULL,
                (SELECT count(*) FROM account_recovery_key_events WHERE account_id=$1 AND kind='revoked')
         FROM account_recovery_keys WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        (ceremony, key_revoked, used, events),
        (
            !revoked,
            key_revoked_expected,
            false,
            i64::from(key_revoked_expected)
        )
    );
    Ok(())
}
