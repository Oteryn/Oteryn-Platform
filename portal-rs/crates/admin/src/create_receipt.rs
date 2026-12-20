//! Actor-bound create receipts written in the same transaction as the effect.
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid create request key")]
    Invalid,
    #[error("create request key is already bound to different input")]
    Conflict,
    #[error(transparent)]
    Storage(#[from] sqlx::Error),
}

#[derive(Debug)]
pub enum Receipt {
    Fresh(Uuid),
    Replay(Uuid),
}

/// Call after rechecking authorization and before writing any effects. The
/// caller commits only after the record and all its side effects have succeeded.
/// Forms issued before keys were introduced can still submit without a key.
pub async fn reserve(
    connection: &mut PgConnection,
    operation: &str,
    actor: Uuid,
    key: Option<Uuid>,
    input: serde_json::Value,
) -> Result<Receipt, Error> {
    reserve_with_alternative(connection, operation, actor, key, input, None).await
}

pub(crate) async fn reserve_with_alternative(
    connection: &mut PgConnection,
    operation: &str,
    actor: Uuid,
    key: Option<Uuid>,
    input: serde_json::Value,
    alternative: Option<serde_json::Value>,
) -> Result<Receipt, Error> {
    let id = Uuid::now_v7();
    let Some(key) = key else {
        return Ok(Receipt::Fresh(id));
    };
    if key.is_nil() {
        return Err(Error::Invalid);
    }
    let fingerprint = |input: &serde_json::Value| {
        let mut hash = Sha256::new();
        hash.update(key.as_bytes());
        hash.update(input.to_string());
        hash.finalize().to_vec()
    };
    let hash = fingerprint(&input);
    let created = sqlx::query(
        "INSERT INTO staff_create_receipts(operation,actor,request_key,input_sha256,result_id)
         VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
    )
    .bind(operation)
    .bind(actor)
    .bind(key)
    .bind(&hash)
    .bind(id)
    .execute(&mut *connection)
    .await?;
    if created.rows_affected() == 1 {
        return Ok(Receipt::Fresh(id));
    }
    let (original_hash, original_id): (Vec<u8>, Uuid) = sqlx::query_as(
        "SELECT input_sha256,result_id FROM staff_create_receipts
         WHERE operation=$1 AND actor=$2 AND request_key=$3",
    )
    .bind(operation)
    .bind(actor)
    .bind(key)
    .fetch_one(connection)
    .await?;
    // Disposed invitations retain only the successful submission outcome.
    if original_hash == hash
        || alternative.is_some_and(|input| original_hash == fingerprint(&input))
        || (operation == "staff_invitation" && original_id.is_nil())
    {
        Ok(Receipt::Replay(original_id))
    } else {
        Err(Error::Conflict)
    }
}
