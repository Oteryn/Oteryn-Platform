//! Replay intents derived from a durable gap in an admitted G-9 stream.
use super::{StatusCode, Uuid, Value, codec, hex, id, text, unavailable};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

/// The caller holds the account, authority, stream and restore fences used
/// by ingest. Allocation shares the authority lock with explicit enqueue.
pub(super) async fn enqueue_gap(
    tx: &mut PgConnection,
    source: &str,
    account: Uuid,
    generation: Uuid,
) -> Result<(), StatusCode> {
    // The prefix can be retained as records or compacted to a proven floor.
    // Revision zero is the default cursor before the first durable prefix.
    let gap: Option<(String, String, String, i64)> = sqlx::query_as(
        "SELECT (s.stored_through + 1)::text,
                least(n.source_revision - 1, s.stored_through + 10000)::text,
                (COALESCE((SELECT source_revision FROM pd_g9_commands
                    WHERE source_authority=$1 ORDER BY source_revision DESC LIMIT 1), 0) + 1)::text,
                floor(extract(epoch FROM clock_timestamp()))::bigint
         FROM pd_g9_streams s
         CROSS JOIN LATERAL (
             SELECT source_revision, canonical_bytes IS NOT NULL AS retained
             FROM pd_g9_records
             WHERE source_authority=$1 AND account_id=$2 AND stream_generation=$3
               AND source_revision > s.stored_through
               AND source_revision <= s.highest_seen
             ORDER BY source_revision LIMIT 1
         ) n
         WHERE s.source_authority=$1 AND s.account_id=$2 AND s.stream_generation=$3
           AND s.stored_through > 0
           AND n.retained AND n.source_revision > s.stored_through + 1
           AND NOT EXISTS (
               SELECT 1 FROM pd_g9_commands
               WHERE source_authority=$1 AND account_id=$2 AND stream_generation=$3
                 AND replay_through > s.stored_through
           )",
    )
    .bind(source)
    .bind(account)
    .bind(generation)
    .fetch_optional(&mut *tx)
    .await
    .map_err(unavailable)?;
    let Some((from, through, revision, issued_at)) = gap else {
        return Ok(());
    };

    // Even a terminal receipt leaves a range outstanding until the stored
    // prefix reaches its end. Retain the original bytes on retries or partial delivery.
    let operation = Uuid::now_v7();
    let issuer = codec::ISSUER;
    let audience = codec::AUDIENCE;
    let expires_at = issued_at + 300;
    let raw = format!(
        r#"{{"contract_version":1,"command":"ReplayGameJournalRecords","issuer_authority":"{issuer}","audience":"{audience}","source_revision":"{revision}","operation_id":"{operation}","account_id":"{account}","stream_generation":"{generation}","from_revision":"{from}","through_revision":"{through}","issued_at":"{issued_at}","expires_at":"{expires_at}"}}"#
    );
    let intent = codec::intent(raw.as_bytes()).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    insert_intent(tx, source, raw.as_bytes(), &intent, Some(&through)).await
}

pub(super) async fn insert_intent(
    tx: &mut PgConnection,
    source: &str,
    raw: &[u8],
    intent: &Value,
    replay_through: Option<&str>,
) -> Result<(), StatusCode> {
    sqlx::query(
        "INSERT INTO pd_g9_commands(
             operation_id,source_authority,source_revision,account_id,stream_generation,
             intent,binding_digest,replay_through)
         VALUES($1,$2,$3::numeric,$4,$5,$6,$7,$8::numeric)",
    )
    .bind(id(text(intent, "operation_id")?)?)
    .bind(source)
    .bind(text(intent, "source_revision")?)
    .bind(id(text(intent, "account_id")?)?)
    .bind(id(text(intent, "stream_generation")?)?)
    .bind(raw)
    .bind(hex(&Sha256::digest(raw)))
    .bind(replay_through)
    .execute(tx)
    .await
    .map_err(unavailable)?;
    Ok(())
}
