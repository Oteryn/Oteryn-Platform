//! Retention for negotiated admin-control delivery evidence.

use super::{dispatch, store};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const PAYLOAD_WINDOW: Duration = Duration::days(30);
const GRANT_WINDOW: Duration = Duration::hours(24);

// Historical payloads are canonical JSON. A leading NUL marks a compact row
// within the existing bytea constraints. The remaining bytes can retain a hash.
pub(super) fn compacted(bytes: &[u8]) -> bool {
    bytes.first() == Some(&0)
}

/// Call with a locked dispatch and database time sampled under the acceptance
/// fences. Missing or expired bytes require control reconciliation.
pub(super) fn live_mapping_payload(
    delivery: &dispatch::Delivery,
    now: OffsetDateTime,
) -> Option<&[u8]> {
    if !payload_is_live(delivery.recorded_at, now) {
        return None;
    }
    delivery.signed_request.as_deref()
}

pub(super) fn payload_is_live(recorded: OffsetDateTime, now: OffsetDateTime) -> bool {
    recorded <= now && recorded > now - PAYLOAD_WINDOW
}

pub(super) async fn bare_mapping_expired(
    connection: &mut PgConnection,
    request_id: Uuid,
    now: OffsetDateTime,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM admin_control_deliveries
         WHERE logical_request_id=$1 AND delivery_id=$1 AND admission_generation IS NULL
           AND (signed_request IS NULL OR recorded_at <= $2 OR recorded_at > $3))",
    )
    .bind(request_id)
    .bind(now - PAYLOAD_WINDOW)
    .bind(now)
    .fetch_one(connection)
    .await
}

pub(super) async fn db_now(connection: &mut PgConnection) -> Result<OffsetDateTime, sqlx::Error> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(connection)
        .await
}

/// Run one batch from the existing admin-control expiry worker.
pub(super) async fn purge(pool: &PgPool) -> Result<(), store::Error> {
    purge_if_enabled(pool, dispatch::enabled()).await
}

async fn purge_if_enabled(pool: &PgPool, enabled: bool) -> Result<(), store::Error> {
    if !enabled {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    lock_fences(&mut tx).await?;
    let now = db_now(&mut tx).await?;
    purge_at(&mut tx, now).await?;
    tx.commit().await?;
    Ok(())
}

pub(in crate::control) async fn purge_authorizations(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let deleted = sqlx::query(
        "WITH expired AS (
            SELECT id FROM admin_control_recovery_authorizations
            WHERE expires_at<=statement_timestamp()-interval '23 hours'
            ORDER BY expires_at LIMIT 1000 FOR UPDATE SKIP LOCKED
         )
         DELETE FROM admin_control_recovery_authorizations a USING expired
         WHERE a.id=expired.id",
    )
    .execute(pool)
    .await?;
    Ok(deleted.rows_affected())
}

pub(in crate::control) fn start_authorization_retention(pool: PgPool) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            interval.tick().await;
            loop {
                match purge_authorizations(&pool).await {
                    Ok(count) if count < 1000 => break,
                    Ok(_) => tokio::task::yield_now().await,
                    Err(error) => {
                        tracing::warn!(%error, "recovery authorization retention failed");
                        break;
                    }
                }
            }
        }
    });
}

async fn lock_fences(tx: &mut Transaction<'_, Postgres>) -> Result<(), store::Error> {
    crate::rbac::mutation_budget(tx).await?;
    store::ownership_lock(tx, true).await?;
    // A batch works on several requests. Exclusive ingress prevents interleaving
    // with acceptance, which takes the same prefix before locking a request.
    dispatch::ingress_lock(tx, false).await?;
    Ok(())
}

async fn purge_at(
    tx: &mut Transaction<'_, Postgres>,
    now: OffsetDateTime,
) -> Result<(), store::Error> {
    let payload_cutoff = now - PAYLOAD_WINDOW;
    let grant_cutoff = now - GRANT_WINDOW;
    let candidates: Vec<(String, i64, Uuid)> = sqlx::query_as(
        "SELECT environment, dispatch_ref, logical_request_id
         FROM (
             (SELECT environment, dispatch_ref, logical_request_id,
                     recorded_at + interval '720 hours' AS due_at
              FROM admin_control_deliveries
              WHERE signed_request IS NOT NULL AND recorded_at <= $1
              ORDER BY recorded_at, environment, dispatch_ref LIMIT 100)
             UNION ALL
             (SELECT d.environment, d.dispatch_ref, d.logical_request_id,
                     s.accepted_at + interval '720 hours' AS due_at
              FROM admin_control_dispositions s
              JOIN admin_control_deliveries d USING (environment,dispatch_ref)
              WHERE s.accepted_at <= $1 AND substring(s.frame FOR 1) <> decode('00','hex')
              ORDER BY due_at, d.environment, d.dispatch_ref LIMIT 100)
             UNION ALL
             (SELECT d.environment, d.dispatch_ref, d.logical_request_id,
                     r.recorded_at + interval '720 hours' AS due_at
              FROM admin_control_bare_receipts r
              JOIN admin_control_deliveries d USING (environment,dispatch_ref)
              WHERE r.recorded_at <= $1 AND substring(r.receipt FOR 1) <> decode('00','hex')
              ORDER BY due_at, d.environment, d.dispatch_ref LIMIT 100)
             UNION ALL
             (SELECT d.environment, d.dispatch_ref, d.logical_request_id,
                     least(g.expires_at,g.revoked_at) + interval '24 hours' AS due_at
              FROM admin_control_publisher_grants g
              JOIN admin_control_deliveries d USING (environment,dispatch_ref)
              LEFT JOIN admin_control_route_owners o USING (environment,route)
              WHERE least(g.expires_at,g.revoked_at) <= $2
                 OR (g.agent_id,g.publishing_epoch) IS DISTINCT FROM (o.agent_id,o.owner_epoch)
              ORDER BY due_at, d.environment, d.dispatch_ref LIMIT 100)
             UNION ALL
             (SELECT environment, dispatch_ref, original_request_id,
                     recorded_at + interval '720 hours' AS due_at
              FROM admin_control_legacy_mappings
              WHERE recorded_at <= $1 AND substring(receipt FOR 1) <> decode('00','hex')
              ORDER BY due_at, environment, dispatch_ref LIMIT 100)
             UNION ALL
             (SELECT d.environment, d.dispatch_ref, d.logical_request_id,
                     least(g.expires_at + interval '24 hours', g.revoked_at + interval '24 hours',
                           h.recorded_at + interval '720 hours', d.recorded_at + interval '720 hours') AS due_at
              FROM admin_control_replay_grants g
              JOIN admin_control_deliveries d USING (environment,dispatch_ref)
              JOIN admin_control_replay_evidence h ON (h.environment,h.history_ref)=(g.environment,g.history_ref)
              WHERE (least(g.expires_at,g.revoked_at) <= $2 OR least(h.recorded_at,d.recorded_at) <= $1)
                AND substring(g.item FOR 1) <> decode('00','hex')
              ORDER BY due_at, d.environment, d.dispatch_ref LIMIT 100)
             UNION ALL
             (SELECT d.environment, d.dispatch_ref, d.logical_request_id,
                     least(c.recorded_at + interval '720 hours', d.recorded_at + interval '720 hours',
                           h.recorded_at + interval '720 hours',
                           g.expires_at + interval '24 hours', g.revoked_at + interval '24 hours') AS due_at
              FROM admin_control_ingress_continuations c
              JOIN admin_control_deliveries d USING (environment,dispatch_ref)
              LEFT JOIN admin_control_replay_grants g USING (environment,dispatch_ref)
              LEFT JOIN admin_control_replay_evidence h
                ON h.environment=d.environment AND h.history_ref=d.history_ref
              WHERE (least(c.recorded_at,d.recorded_at,h.recorded_at) <= $1
                     OR least(g.expires_at,g.revoked_at) <= $2)
                AND substring(c.statement FOR 1) <> decode('00','hex')
              ORDER BY due_at, d.environment, d.dispatch_ref LIMIT 100)
         ) AS candidates
         GROUP BY environment, dispatch_ref, logical_request_id
         ORDER BY min(due_at), environment, dispatch_ref LIMIT 100",
    )
    .bind(payload_cutoff)
    .bind(grant_cutoff)
    .fetch_all(&mut **tx)
    .await?;

    for (environment, reference, request_id) in candidates {
        lock_work(tx, request_id).await?;
        let delivery = dispatch::lock_delivery(tx, &environment, reference)
            .await?
            .filter(|row| row.logical_request_id == request_id)
            .ok_or(store::Error::Conflict)?;

        // Retain dispatch identity, event, fingerprint and terminal outcome in place.
        if delivery.recorded_at <= payload_cutoff && delivery.signed_request.is_some() {
            sqlx::query(
                "UPDATE admin_control_deliveries SET signed_request=NULL
                 WHERE environment=$1 AND dispatch_ref=$2",
            )
            .bind(&environment)
            .bind(reference)
            .execute(&mut **tx)
            .await?;
        }

        purge_grant(tx, &delivery, now, grant_cutoff).await?;
        compact_dispatch_history(tx, &delivery, payload_cutoff, grant_cutoff).await?;
    }

    // An attestation can precede all dispatches. Keep its immutable history
    // reference, original request and receipt hash even when it was never used.
    let histories: Vec<(String, String, Uuid)> = sqlx::query_as(
        "SELECT environment,history_ref,original_request_id FROM admin_control_replay_evidence
         WHERE recorded_at <= $1 AND substring(receipt FOR 1) <> decode('00','hex')
         ORDER BY recorded_at,environment,history_ref LIMIT 100",
    )
    .bind(payload_cutoff)
    .fetch_all(&mut **tx)
    .await?;
    for (environment, history, request_id) in histories {
        lock_work(tx, request_id).await?;
        sqlx::query(
            "UPDATE admin_control_replay_evidence AS h
             SET evidence=decode('00','hex'), receipt=decode('00','hex')
             WHERE h.environment=$1 AND h.history_ref=$2 AND h.original_request_id=$3
               AND h.recorded_at <= $4",
        )
        .bind(&environment)
        .bind(&history)
        .bind(request_id)
        .bind(payload_cutoff)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

async fn lock_work(
    tx: &mut Transaction<'_, Postgres>,
    request_id: Uuid,
) -> Result<(), store::Error> {
    dispatch::lock_request(tx, request_id).await?;
    sqlx::query_scalar::<_, Uuid>(
        "SELECT request_id FROM admin_control_requests WHERE request_id=$1 FOR UPDATE",
    )
    .bind(request_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(())
}

async fn compact_dispatch_history(
    tx: &mut Transaction<'_, Postgres>,
    delivery: &dispatch::Delivery,
    payload_cutoff: OffsetDateTime,
    grant_cutoff: OffsetDateTime,
) -> Result<(), store::Error> {
    sqlx::query(
        "UPDATE admin_control_dispositions
         SET frame=decode('00','hex') || sha256(frame),
             publication_proof=decode('00','hex') || sha256(publication_proof),
             acknowledgement=decode('00','hex') || sha256(acknowledgement)
         WHERE environment=$1 AND dispatch_ref=$2 AND accepted_at <= $3
           AND substring(frame FOR 1) <> decode('00','hex')",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .bind(payload_cutoff)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE admin_control_bare_receipts
         SET receipt=decode('00','hex'), node_result=NULL
         WHERE environment=$1 AND dispatch_ref=$2 AND recorded_at <= $3
           AND substring(receipt FOR 1) <> decode('00','hex')",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .bind(payload_cutoff)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE admin_control_legacy_mappings
         SET evidence=decode('00','hex') || sha256(evidence), receipt=decode('00','hex')
         WHERE environment=$1 AND dispatch_ref=$2 AND recorded_at <= $3
           AND substring(receipt FOR 1) <> decode('00','hex')",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .bind(payload_cutoff)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE admin_control_replay_grants AS g
         SET item=decode('00','hex') || sha256(g.item),
             session_hash=decode(repeat('00',32),'hex'), mfa_hash=decode(repeat('00',32),'hex')
         FROM admin_control_replay_evidence h
         WHERE g.environment=$1 AND g.dispatch_ref=$2
           AND (g.environment,g.history_ref)=(h.environment,h.history_ref)
           AND (least(g.expires_at,g.revoked_at) <= $3 OR least(h.recorded_at,$4) <= $5)
           AND substring(g.item FOR 1) <> decode('00','hex')",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .bind(grant_cutoff)
    .bind(delivery.recorded_at)
    .bind(payload_cutoff)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE admin_control_ingress_continuations AS c
         SET statement=decode('00','hex') || sha256(c.statement)
         WHERE c.environment=$1 AND c.dispatch_ref=$2
           AND substring(c.statement FOR 1) <> decode('00','hex')
           AND (least(c.recorded_at,$3) <= $4
                OR EXISTS (SELECT 1 FROM admin_control_replay_grants g
                           JOIN admin_control_replay_evidence h USING (environment,history_ref)
                           WHERE (g.environment,g.dispatch_ref)=(c.environment,c.dispatch_ref)
                             AND (least(g.expires_at,g.revoked_at) <= $5 OR h.recorded_at <= $4)))",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .bind(delivery.recorded_at)
    .bind(payload_cutoff)
    .bind(grant_cutoff)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn purge_grant(
    tx: &mut Transaction<'_, Postgres>,
    delivery: &dispatch::Delivery,
    now: OffsetDateTime,
    cutoff: OffsetDateTime,
) -> Result<(), store::Error> {
    let expired: Option<(Uuid, String, OffsetDateTime)> = sqlx::query_as(
        "SELECT g.disposition_id, g.body_sha256,
                CASE WHEN (g.agent_id,g.publishing_epoch) IS DISTINCT FROM (o.agent_id,o.owner_epoch)
                     THEN least(g.expires_at,g.revoked_at,$3)
                     ELSE least(g.expires_at,g.revoked_at) END
         FROM admin_control_publisher_grants g
         LEFT JOIN admin_control_route_owners o ON o.environment=g.environment AND o.route=$4
         WHERE g.environment=$1 AND g.dispatch_ref=$2
           AND (least(g.expires_at,g.revoked_at) <= $5
                OR (g.agent_id,g.publishing_epoch) IS DISTINCT FROM (o.agent_id,o.owner_epoch))
         FOR UPDATE OF g",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .bind(now)
    .bind(&delivery.route)
    .bind(cutoff)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((disposition_id, body_sha256, authority_ended_at)) = expired else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO admin_control_publisher_grant_tombstones
         (environment,dispatch_ref,disposition_id,body_sha256,authority_ended_at)
         VALUES ($1,$2,$3,$4,$5) ON CONFLICT (environment,dispatch_ref) DO NOTHING",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .bind(disposition_id)
    .bind(&body_sha256)
    .bind(authority_ended_at)
    .execute(&mut **tx)
    .await?;
    if !grant_binding_matches(tx, delivery, disposition_id, &body_sha256).await? {
        return Err(store::Error::Conflict);
    }
    sqlx::query(
        "DELETE FROM admin_control_publisher_grants WHERE environment=$1 AND dispatch_ref=$2",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A fresh grant can bind only the frame retained by an earlier grant.
pub(super) async fn grant_binding_matches(
    connection: &mut PgConnection,
    delivery: &dispatch::Delivery,
    disposition_id: Uuid,
    body_sha256: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM admin_control_publisher_grant_tombstones
         WHERE environment=$1 AND dispatch_ref=$2 AND
               (disposition_id,body_sha256) IS DISTINCT FROM ($3,$4))",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .bind(disposition_id)
    .bind(body_sha256)
    .fetch_one(connection)
    .await
}

#[cfg(test)]
mod tests;
