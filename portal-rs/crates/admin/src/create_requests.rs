//! Transactional receipts for staff create forms shared by admin and content.
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
pub enum Operation {
    Announcement,
    Newsletter,
    Incident,
    PrivilegedGrant,
}

#[derive(Debug)]
pub enum Claim {
    New(Uuid),
    Replay(Uuid),
    Conflict,
}

/// Claim a key after authorizing the actor. Commit a new claim only with the
/// domain row and its audit event. A concurrent retry waits for the winner,
/// then the separate read sees the winner's committed result at READ COMMITTED.
pub async fn claim(
    tx: &mut Transaction<'_, Postgres>,
    operation: Operation,
    actor: Uuid,
    key: Uuid,
    input: &Value,
) -> Result<Claim, sqlx::Error> {
    let operation = match operation {
        Operation::Announcement => "announcement",
        Operation::Newsletter => "newsletter",
        Operation::Incident => "incident",
        Operation::PrivilegedGrant => "privileged_grant",
    };
    let hash = Sha256::digest(input.to_string().as_bytes());
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO staff_create_requests (operation, actor, request_key, input_hash, result_id)
         VALUES ($1,$2,$3,$4,uuidv7()) ON CONFLICT (operation, actor, request_key) DO NOTHING
         RETURNING result_id",
    )
    .bind(operation)
    .bind(actor)
    .bind(key)
    .bind(&hash[..])
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(id) = inserted {
        return Ok(Claim::New(id));
    }

    let (id, matches): (Uuid, bool) = sqlx::query_as(
        "SELECT result_id, input_hash = $4 FROM staff_create_requests
         WHERE operation=$1 AND actor=$2 AND request_key=$3",
    )
    .bind(operation)
    .bind(actor)
    .bind(key)
    .bind(&hash[..])
    .fetch_one(&mut **tx)
    .await?;
    Ok(if matches {
        Claim::Replay(id)
    } else {
        Claim::Conflict
    })
}
