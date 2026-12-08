use super::*;
use crate::control::dispatch;
use oteryn_db::outbox::Cleanup;
use oteryn_db::test_support::{create_fixture_schema, drop_fixture_schema};
use sqlx::postgres::PgPoolOptions;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

#[tokio::test]
async fn delivery_retention_boundaries_and_tombstones() -> Result<(), Box<dyn std::error::Error>> {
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
async fn expiry_job_compacts_historical_evidence_with_dispositions_disabled()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::control::control_http::tests::Database;

    assert!(!dispatch::enabled());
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
                "INSERT INTO admin_control_publisher_grants
                 (environment,dispatch_ref,disposition_id,body_sha256,statement_hash,agent_id,
                  publishing_epoch,issued_at,expires_at,signer_key_id,attested_at,revoked_at)
                 VALUES ('staging',$1,$2,$3,$3,'original',1,$4-interval '3 minutes',$4,
                         'evidence-key',$4-interval '3 minutes',$5)",
            ).bind(bare).bind(id).bind(&hash).bind(expiry).bind(revoked_at).execute(pool).await?;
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
            fixtures.push((old_payload, old_expiry || revoked, id, event, bare, replay, history, expiry, revoked_at));
        }
        let full: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM admin_control_replay_grants WHERE substring(item FOR 1) <> decode('00','hex')",
        ).fetch_one(pool).await?;
        assert_eq!(full, 4);
        let job = store::ExpiryJob(store::Store::new(pool.clone(), store::Config { enabled: true }));
        for _ in 0..2 {
            job.clean().await?;
        }
        for (old_payload, old_publisher_grant, id, event, bare, replay, history, expiry, revoked_at) in fixtures {
            let old_grant = old_payload || old_publisher_grant;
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
            let publisher_exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM admin_control_publisher_grants WHERE dispatch_ref=$1)",
            ).bind(bare).fetch_one(pool).await?;
            assert_eq!(publisher_exists, !old_publisher_grant);
            let tombstone: Option<(Uuid, String, OffsetDateTime)> = sqlx::query_as(
                "SELECT disposition_id,body_sha256,authority_ended_at
                 FROM admin_control_publisher_grant_tombstones WHERE dispatch_ref=$1",
            ).bind(bare).fetch_optional(pool).await?;
            assert_eq!(
                tombstone,
                old_publisher_grant.then(|| (id, hash.clone(), revoked_at.unwrap_or(expiry)))
            );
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
    sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging','global','successor',2)")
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
    tx.commit().await?;
    let after = snapshot().await?;
    assert_ne!(after, before);
    let mut tx = pool.begin().await?;
    lock_fences(&mut tx).await?;
    purge_at(&mut tx, now).await?;
    tx.commit().await?;
    assert_eq!(snapshot().await?, after);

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
