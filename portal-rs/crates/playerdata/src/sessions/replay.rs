//! Issue durable G-9 gap intents and reconcile them against applied records.
use super::{Value, codec, hex, id, text, unavailable};
use axum::http::StatusCode;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

/// Ingest and receipts serialize on the same producer lock, so either arrival
/// order sees the other half of reconciliation. It also orders outbox cursors.
pub(super) async fn lock_source(tx: &mut PgConnection, source: &str) -> Result<(), StatusCode> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,729))")
        .bind(source)
        .execute(tx)
        .await
        .map_err(unavailable)?;
    Ok(())
}

pub(super) async fn advance(
    tx: &mut PgConnection,
    source: &str,
    account: Uuid,
    generation: Uuid,
    issue: bool,
) -> Result<(), StatusCode> {
    sqlx::query(
        "UPDATE pd_g9_commands c SET reconciled_at=clock_timestamp()
         FROM pd_g9_replay_streams s
         WHERE (c.source_authority,c.account_id,c.stream_generation)=
               (s.source_authority,s.account_id,s.stream_generation)
           AND c.source_authority=$1 AND c.account_id=$2 AND c.stream_generation=$3
           AND c.reconciled_at IS NULL AND c.replay_queued
           AND c.gap_from_revision>s.retention_floor
           AND c.gap_through_revision<=s.applied_through",
    )
    .bind(source)
    .bind(account)
    .bind(generation)
    .execute(&mut *tx)
    .await
    .map_err(unavailable)?;
    if !issue {
        return Ok(());
    }

    // The first staged revision proves the missing interval immediately after
    // the stored prefix. A queued range can stop blocking a later, disjoint
    // gap once it is durable. It still needs applied records to reconcile.
    // A rejected or ambiguous attempt keeps blocking automatic replacement.
    let gap: Option<(String, String, String, i64)> = sqlx::query_as(
        "SELECT (s.stored_through+1)::text,
                least(r.source_revision-1,s.stored_through+10000)::text,
                (coalesce((SELECT max(source_revision) FROM pd_g9_commands
                           WHERE source_authority=$1),0)+1)::text,
                floor(extract(epoch FROM statement_timestamp()))::bigint
         FROM pd_g9_replay_streams s
         CROSS JOIN LATERAL (
             SELECT source_revision, canonical_bytes IS NOT NULL AS retained, purged_at, expires_at
             FROM pd_g9_records
             WHERE source_authority=$1 AND account_id=$2 AND stream_generation=$3
               AND source_revision>s.stored_through AND source_revision<=s.highest_seen
             ORDER BY source_revision LIMIT 1
         ) r
         WHERE s.source_authority=$1 AND s.account_id=$2 AND s.stream_generation=$3
           AND r.source_revision>s.stored_through+1 AND r.retained AND r.purged_at IS NULL
           AND r.expires_at>extract(epoch FROM statement_timestamp())
           AND NOT EXISTS (SELECT 1 FROM pd_g9_commands c
                           WHERE c.source_authority=$1 AND c.account_id=$2 AND c.stream_generation=$3
                             AND ((c.gap_from_revision IS NOT NULL AND c.reconciled_at IS NULL
                                   AND (NOT c.replay_queued
                                        OR c.gap_through_revision>s.stored_through))
                                  OR (c.gap_from_revision IS NULL
                                      AND c.replay_through>s.stored_through)))",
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
    let operation = Uuid::now_v7();
    let issuer = codec::ISSUER;
    let audience = codec::AUDIENCE;
    let expires_at = issued_at + 300;
    let intent = format!(
        r#"{{"contract_version":1,"command":"ReplayGameJournalRecords","issuer_authority":"{issuer}","audience":"{audience}","source_revision":"{revision}","operation_id":"{operation}","account_id":"{account}","stream_generation":"{generation}","from_revision":"{from}","through_revision":"{through}","issued_at":"{issued_at}","expires_at":"{expires_at}"}}"#
    );
    codec::intent(intent.as_bytes()).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let digest = hex(&Sha256::digest(intent.as_bytes()));
    // A lifecycle writer can commit between statements on receipt delivery.
    // Check the stream and prefix again in the statement that creates the intent.
    sqlx::query(
        "INSERT INTO pd_g9_commands
            (operation_id, source_authority, source_revision, account_id, stream_generation,
             intent, binding_digest, gap_from_revision, gap_through_revision, replay_through)
         SELECT $4,$1,$5::numeric,$2,$3,$6,$7,$8::numeric,$9::numeric,$9::numeric
         FROM pd_g9_replay_streams
         WHERE source_authority=$1 AND account_id=$2 AND stream_generation=$3
           AND stored_through+1=$8::numeric
           AND recovery_generation=coalesce(
               nullif((SELECT max(new_recovery_generation)::numeric
                       FROM character_restore_notices),0), recovery_generation)",
    )
    .bind(source)
    .bind(account)
    .bind(generation)
    .bind(operation)
    .bind(revision)
    .bind(intent.as_bytes())
    .bind(digest)
    .bind(from)
    .bind(through)
    .execute(tx)
    .await
    .map_err(unavailable)?;
    Ok(())
}

pub(super) async fn insert_intent(
    tx: &mut PgConnection,
    source: &str,
    raw: &[u8],
    intent: &Value,
) -> Result<(), StatusCode> {
    sqlx::query(
        "INSERT INTO pd_g9_commands(operation_id,source_authority,source_revision,account_id,
                                    stream_generation,intent,binding_digest)
         VALUES($1,$2,$3::numeric,$4,$5,$6,$7)",
    )
    .bind(id(text(intent, "operation_id")?)?)
    .bind(source)
    .bind(text(intent, "source_revision")?)
    .bind(id(text(intent, "account_id")?)?)
    .bind(id(text(intent, "stream_generation")?)?)
    .bind(raw)
    .bind(hex(&Sha256::digest(raw)))
    .execute(tx)
    .await
    .map_err(unavailable)?;
    Ok(())
}
