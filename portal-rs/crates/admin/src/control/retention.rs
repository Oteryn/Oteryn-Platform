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
mod tests {
    use super::*;
    use crate::control::dispatch;
    use oteryn_db::test_support::{create_fixture_schema, drop_fixture_schema};
    use sqlx::postgres::PgPoolOptions;
    use time::{Duration, OffsetDateTime};
    use uuid::Uuid;

    #[tokio::test]
    async fn delivery_retention_boundaries_and_tombstones() -> Result<(), Box<dyn std::error::Error>>
    {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPool::connect(&url).await?;
        let schema = format!("delivery_retention_{}", Uuid::now_v7().simple());
        create_fixture_schema(&root, &schema).await?;
        let pool = PgPoolOptions::new()
            .after_connect({
                let schema = schema.clone();
                move |connection, _| {
                    let schema = schema.clone();
                    Box::pin(async move {
                        sqlx::query("SELECT set_config('search_path',$1,false)")
                            .bind(schema)
                            .execute(connection)
                            .await?;
                        Ok(())
                    })
                }
            })
            .connect(&url)
            .await?;
        let result = check_retention(&pool).await;
        pool.close().await;
        drop_fixture_schema(&root, &schema).await?;
        result
    }

    #[tokio::test]
    async fn sweep_compacts_historical_evidence_and_disclosure()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::control::control_http::tests::Database;

        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = Database::open()
            .await
            .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
        let result = async {
            let pool = &db.pool;
            sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',1,true,false)")
                .execute(pool).await?;
            sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging','global','original',1)")
                .execute(pool).await?;
            let now = db_now(&mut *pool.acquire().await?).await?;
            let hash = dispatch::fingerprint(b"evidence");
            let receipt_hash = dispatch::fingerprint(b"receipt");
            let mut fixtures = Vec::new();
            for (old_payload, old_expiry, revoked) in [(true, false, false), (false, true, false), (false, false, true), (false, false, false)] {
                let id = Uuid::now_v7();
                let history = dispatch::fingerprint(id.as_bytes());
                let recorded = now - Duration::days(if old_payload { 31 } else { 29 });
                let expiry = now - Duration::hours(24)
                    + Duration::minutes(if old_expiry { -1 } else { 1 });
                let revoked_at = revoked.then_some(expiry - Duration::minutes(2));
                sqlx::query(
                    "INSERT INTO admin_control_requests
                     (request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,
                      dry_run,risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,
                      canonical_envelope,signature)
                     VALUES ($1,$1,'admin.policy.get',1,'query','{}','{}',$2,false,'R0',$1,'{}','[]',
                             $3,$3+interval '30 seconds',$4,'portal',$5,$6)",
                ).bind(id).bind([0_u8; 32].as_slice()).bind(now)
                 .bind(id.as_bytes().as_slice()).bind(b"{}".as_slice()).bind([0_u8; 64].as_slice())
                 .execute(pool).await?;
                let event: Uuid = sqlx::query_scalar(
                    "INSERT INTO audit_log (action,target,before,after,request_id)
                     VALUES ('admin.control.transition',$1::uuid::text,'{}','{}',$1) RETURNING id",
                ).bind(id).fetch_one(pool).await?;
                let bare: i64 = sqlx::query_scalar(
                    "INSERT INTO admin_control_deliveries
                     (environment,delivery_id,logical_request_id,admin_operation_id,signed_request,
                      request_fingerprint,mode,route,agent_id,owner_epoch,delivered_event_id,recorded_at)
                     VALUES ('staging',$1,$1,$1,'signed',$2,'execute','global','original',1,$3,$4)
                     RETURNING dispatch_ref",
                ).bind(id).bind(&hash).bind(event).bind(recorded).fetch_one(pool).await?;
                sqlx::query(
                    "INSERT INTO admin_control_legacy_mappings
                     (environment,dispatch_ref,original_request_id,delivered_event_id,evidence,receipt,
                      receipt_sha256,recorded_at)
                     VALUES ('staging',$1,$2,$3,'evidence','receipt',$4,$5)",
                ).bind(bare).bind(id).bind(event).bind(&receipt_hash).bind(recorded).execute(pool).await?;
                sqlx::query(
                    "INSERT INTO admin_control_replay_evidence
                     VALUES ('staging',$1,$2,$3,'evidence','receipt',$4)",
                ).bind(&history).bind(id).bind(&receipt_hash).bind(recorded).execute(pool).await?;
                let replay: i64 = sqlx::query_scalar(
                    "INSERT INTO admin_control_deliveries
                     (environment,delivery_id,logical_request_id,admin_operation_id,signed_request,
                      request_fingerprint,mode,route,agent_id,owner_epoch,admission_generation,history_ref)
                     VALUES ('staging',$1,$2,$2,'signed',$3,'replay_only','global','original',1,1,$4)
                     RETURNING dispatch_ref",
                ).bind(Uuid::now_v7()).bind(id).bind(&hash).bind(&history).fetch_one(pool).await?;
                sqlx::query(
                    "INSERT INTO admin_control_replay_grants
                     VALUES ('staging',$1,$2,$3,$4,$4,$5::timestamptz-interval '3 minutes',$5,$6,'bundle')",
                ).bind(replay).bind(&history).bind(id).bind([1_u8; 32].as_slice()).bind(expiry).bind(revoked_at)
                 .execute(pool).await?;
                sqlx::query(
                    "INSERT INTO admin_control_ingress_continuations
                     VALUES ('staging',$1,'successor',2,'continuation',$2)",
                ).bind(replay).bind(expiry - Duration::seconds(30)).execute(pool).await?;
                fixtures.push((old_payload, old_payload || old_expiry || revoked, id, event, bare, replay, history, expiry, revoked_at));
            }
            purge_if_enabled(pool, false).await?;
            let full: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM admin_control_replay_grants WHERE substring(item FOR 1) <> decode('00','hex')",
            ).fetch_one(pool).await?;
            assert_eq!(full, 4);
            for _ in 0..2 {
                purge_if_enabled(pool, true).await?;
            }
            for (old_payload, old_grant, id, event, bare, replay, history, expiry, revoked_at) in fixtures {
                let mapped: (Uuid, Uuid, String, bool) = sqlx::query_as(
                    "SELECT original_request_id,delivered_event_id,receipt_sha256,
                            substring(evidence FOR 1)=decode('00','hex') AND receipt=decode('00','hex')
                     FROM admin_control_legacy_mappings WHERE dispatch_ref=$1",
                ).bind(bare).fetch_one(pool).await?;
                assert_eq!(mapped, (id, event, receipt_hash.clone(), old_payload));
                let attested: (Uuid, String, bool) = sqlx::query_as(
                    "SELECT original_request_id,receipt_sha256,substring(evidence FOR 1)=decode('00','hex') AND receipt=decode('00','hex')
                     FROM admin_control_replay_evidence WHERE history_ref=$1",
                ).bind(&history).fetch_one(pool).await?;
                assert_eq!(attested, (id, receipt_hash.clone(), old_payload));
                let grant: (String, OffsetDateTime, Option<OffsetDateTime>, bool) = sqlx::query_as(
                    "SELECT history_ref,expires_at,revoked_at,substring(item FOR 1)=decode('00','hex')
                         AND session_hash=decode(repeat('00',32),'hex')
                         AND mfa_hash=decode(repeat('00',32),'hex')
                     FROM admin_control_replay_grants WHERE dispatch_ref=$1",
                ).bind(replay).fetch_one(pool).await?;
                assert_eq!(grant, (history, expiry, revoked_at, old_grant));
                let continuation: bool = sqlx::query_scalar(
                    "SELECT substring(statement FOR 1)=decode('00','hex') FROM admin_control_ingress_continuations WHERE dispatch_ref=$1",
                ).bind(replay).fetch_one(pool).await?;
                assert_eq!(continuation, old_grant);
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        }.await;
        db.close().await;
        result
    }

    async fn check_retention(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
        oteryn_db::migrate(pool).await?;
        sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',1,true,false)")
            .execute(pool)
            .await?;
        sqlx::query(
            "INSERT INTO admin_control_route_owners VALUES ('staging','global','successor',2)",
        )
        .execute(pool)
        .await?;
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(pool)
            .await?;
        let hash = dispatch::fingerprint(b"signed mapping");
        let mut ids = Vec::new();
        for (reference, delta) in [(1_i64, -1), (2, 0), (3, 1), (4, 1), (5, 1), (6, 1), (7, 1)] {
            let id = Uuid::now_v7();
            let edge = Duration::microseconds(delta);
            sqlx::query(
                "INSERT INTO admin_control_requests
                 (request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,
                  dry_run,risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,
                  canonical_envelope,signature)
                 VALUES ($1,$1,'admin.policy.get',1,'query','{}','{}',$2,false,'R0',$1,'{}','[]',
                         $3,$3+interval '30 seconds',$4,'portal',$5,$6)",
            ).bind(id).bind([0_u8; 32].as_slice()).bind(now)
             .bind(id.as_bytes().as_slice()).bind(b"{}".as_slice()).bind([0_u8; 64].as_slice())
             .execute(pool).await?;
            let event: Uuid = sqlx::query_scalar(
                "INSERT INTO audit_log (action,target,before,after,request_id)
                 VALUES ('admin.control.transition',$1::uuid::text,
                         '{\"status\":\"queued\"}', '{\"status\":\"delivered\",\"owner_epoch\":1}', $1)
                 RETURNING id",
            )
            .bind(id)
            .fetch_one(pool)
            .await?;
            sqlx::query(
                "INSERT INTO admin_control_deliveries
                 (environment,dispatch_ref,delivery_id,logical_request_id,admin_operation_id,
                  signed_request,request_fingerprint,mode,route,agent_id,owner_epoch,
                  admission_generation,delivered_event_id,recorded_at,outcome)
                 VALUES ('staging',$1,$2,$2,$2,$3,$4,'execute','global','original',1,
                         NULL,$5,$6,$7)",
            )
            .bind(reference)
            .bind(id)
            .bind(b"signed mapping".as_slice())
            .bind(&hash)
            .bind(event)
            .bind(now - Duration::days(30) + edge)
            .bind((reference == 2).then_some("ordinary_result"))
            .execute(pool)
            .await?;
            let expiry = now - Duration::hours(24) + edge;
            let revoked = (4..=6)
                .contains(&reference)
                .then_some(now - Duration::hours(24) + Duration::microseconds(reference - 5));
            sqlx::query(
                "INSERT INTO admin_control_publisher_grants
                 (environment,dispatch_ref,disposition_id,body_sha256,statement_hash,agent_id,
                  publishing_epoch,issued_at,expires_at,signer_key_id,attested_at,revoked_at)
                 VALUES ('staging',$1,$2,$3,$3,$6,$7,
                         $4-interval '300 seconds',$4,'evidence-key',$4-interval '300 seconds',$5)",
            )
            .bind(reference)
            .bind(id)
            .bind(&hash)
            .bind(if revoked.is_some() {
                expiry + Duration::minutes(2)
            } else if reference == 7 {
                now + Duration::minutes(2)
            } else {
                expiry
            })
            .bind(revoked)
            .bind(if reference == 7 {
                "previous"
            } else {
                "successor"
            })
            .bind(if reference == 7 { 1_i64 } else { 2 })
            .execute(pool)
            .await?;
            ids.push((reference, id, event));
        }

        let snapshot = || {
            sqlx::query_scalar::<_, String>(
            "SELECT jsonb_build_array(
                (SELECT jsonb_agg(to_jsonb(d) ORDER BY dispatch_ref) FROM admin_control_deliveries d),
                (SELECT jsonb_agg(to_jsonb(g) ORDER BY dispatch_ref) FROM admin_control_publisher_grants g)
             )::text",
        ).fetch_one(pool)
        };
        let before = snapshot().await?;
        purge_if_enabled(pool, false).await?;
        assert_eq!(snapshot().await?.as_bytes(), before.as_bytes());

        // Eligibility ends before the worker runs, including for headerless bridged results.
        for (reference, id, _) in &ids {
            let row = dispatch::delivery(pool, "staging", *reference)
                .await?
                .ok_or("missing mapping")?;
            assert_eq!(live_mapping_payload(&row, now).is_some(), *reference > 2);
            let mut connection = pool.acquire().await?;
            assert_eq!(
                bare_mapping_expired(&mut connection, *id, now).await?,
                *reference <= 2
            );
        }
        assert!(
            sqlx::query("UPDATE admin_control_publisher_grants SET revoked_at=issued_at-interval '1 second' WHERE dispatch_ref=3")
                .execute(pool).await.is_err()
        );
        let mut tx = pool.begin().await?;
        lock_fences(&mut tx).await?;
        purge_at(&mut tx, now).await?;
        purge_at(&mut tx, now).await?;
        tx.commit().await?;

        for (reference, id, event) in ids {
            let row = dispatch::delivery(pool, "staging", reference)
                .await?
                .ok_or("missing tombstone")?;
            assert_eq!((row.delivery_id, row.delivered_event_id), (id, Some(event)));
            assert_eq!(row.request_fingerprint, hash);
            assert_eq!(row.signed_request.is_some(), reference > 2);
            assert_eq!(
                row.outcome.as_deref(),
                (reference == 2).then_some("ordinary_result")
            );
        }
        let remaining: Vec<i64> = sqlx::query_scalar(
            "SELECT dispatch_ref FROM admin_control_publisher_grants ORDER BY dispatch_ref",
        )
        .fetch_all(pool)
        .await?;
        assert_eq!(remaining, [3, 6]);
        let archived: Vec<(i64, String)> = sqlx::query_as(
            "SELECT dispatch_ref,body_sha256 FROM admin_control_publisher_grant_tombstones
             ORDER BY dispatch_ref",
        )
        .fetch_all(pool)
        .await?;
        assert_eq!(
            archived,
            [1, 2, 4, 5, 7].map(|reference| (reference, hash.clone()))
        );
        let row = dispatch::delivery(pool, "staging", 7)
            .await?
            .ok_or("missing mapping")?;
        let mut connection = pool.acquire().await?;
        assert!(grant_binding_matches(&mut connection, &row, row.delivery_id, &hash).await?);
        assert!(!grant_binding_matches(&mut connection, &row, Uuid::now_v7(), &hash).await?);
        assert!(
            !grant_binding_matches(
                &mut connection,
                &row,
                row.delivery_id,
                &dispatch::fingerprint(b"different frame"),
            )
            .await?
        );
        assert!(
            sqlx::query("INSERT INTO admin_control_deliveries SELECT * FROM admin_control_deliveries WHERE dispatch_ref=1")
                .execute(pool).await.is_err()
        );
        assert!(
            sqlx::query("DELETE FROM admin_control_deliveries WHERE dispatch_ref=1")
                .execute(pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("UPDATE admin_control_publisher_grant_tombstones SET body_sha256=$1")
                .bind(dispatch::fingerprint(b"changed"))
                .execute(pool)
                .await
                .is_err()
        );
        Ok(())
    }
}
