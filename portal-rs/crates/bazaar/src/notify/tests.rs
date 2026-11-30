use super::*;
use sqlx::AssertSqlSafe;
use std::sync::atomic::{AtomicBool, Ordering};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn notice(kind: NoticeKind) -> BazaarNotice {
    BazaarNotice {
        transition: Uuid::now_v7(),
        listing: Uuid::now_v7(),
        recipient: Uuid::now_v7(),
        evidence: Uuid::now_v7(),
        kind,
    }
}

#[test]
fn all_notices_render_in_both_languages_and_bad_ids_refuse() -> TestResult {
    assert!(!NotificationFlags::default().enabled);
    for kind in [
        NoticeKind::Outbid,
        NoticeKind::NewOffer,
        NoticeKind::EndingSoon,
        NoticeKind::Won,
        NoticeKind::MatchingSearch,
    ] {
        let event = notice(kind);
        let pl = event.render(NoticeLocale::Pl)?;
        let en = event.render(NoticeLocale::En)?;
        assert_ne!(pl.subject, en.subject);
        assert!(!pl.body.is_empty() && !en.body.is_empty());
        assert_eq!(pl.listing_path, format!("/bazaar/{}", event.listing));
        assert_eq!(NoticeKind::parse(kind.key())?, kind);
    }
    assert!(NoticeKind::parse("unknown").is_err());
    let mut event = notice(NoticeKind::Won);
    event.evidence = Uuid::nil();
    assert!(matches!(
        event.render(NoticeLocale::En),
        Err(Error::InvalidInput)
    ));
    Ok(())
}

struct Evidence(AtomicBool);
impl NoticeEvidence for Evidence {
    async fn verify(
        &self,
        _: &mut PgConnection,
        _: &BazaarNotice,
        _: OffsetDateTime,
    ) -> Result<bool, Error> {
        Ok(self.0.load(Ordering::SeqCst))
    }
}
struct Sink(AtomicBool);
impl NoticeSink for Sink {
    async fn enqueue(
        &self,
        db: &mut PgConnection,
        id: Uuid,
        _: &BazaarNotice,
    ) -> Result<(), Error> {
        sqlx::query("INSERT INTO test_deliveries VALUES($1)")
            .bind(id)
            .execute(db)
            .await?;
        if self.0.load(Ordering::SeqCst) {
            return Err(Error::Denied);
        }
        Ok(())
    }
}

struct Harness {
    api: BazaarNotifications<Evidence, Sink>,
    schema: String,
    admin: PgPool,
}
impl Harness {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error + Send + Sync>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("skipping PostgreSQL notification test: PORTAL_TEST_DATABASE_URL unset");
            return Ok(None);
        };
        let admin = PgPool::connect(&url).await?;
        // Identifiers below are generated solely from a UUID, never from external input.
        let schema = format!("t62_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |db, _| {
                let query = format!("SET search_path TO {path}, public");
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(query)).execute(db).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261105230105_t62_notification_outbox.sql"
        ))
        .execute(&pool)
        .await?;
        sqlx::raw_sql(
            include_str!("../../../../migrations/20261115110004_fix_04_scheduling.sql")
                .split("-- Authority resync")
                .next()
                .ok_or("missing cursor schema")?,
        )
        .execute(&pool)
        .await?;
        sqlx::query("CREATE TABLE test_deliveries(id uuid PRIMARY KEY)")
            .execute(&pool)
            .await?;
        Ok(Some(Self {
            api: BazaarNotifications {
                pool,
                evidence: Evidence(AtomicBool::new(true)),
                sink: Sink(AtomicBool::new(false)),
                flags: NotificationFlags { enabled: true },
            },
            schema,
            admin,
        }))
    }
    async fn record(&self, event: &BazaarNotice) -> Result<Uuid, Error> {
        let mut tx = self.api.pool.begin().await?;
        let id = self.api.record(&mut tx, event).await?;
        tx.commit().await?;
        Ok(id)
    }
    async fn count(&self, table: &str) -> Result<i64, Error> {
        Ok(sqlx::query_scalar(match table {
            "bazaar_notification_outbox" => "SELECT count(*) FROM bazaar_notification_outbox",
            "test_deliveries" => "SELECT count(*) FROM test_deliveries",
            _ => return Err(Error::InvalidInput),
        })
        .fetch_one(&self.api.pool)
        .await?)
    }
    async fn finish(self) -> TestResult {
        self.api.pool.close().await;
        sqlx::query(AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        self.admin.close().await;
        Ok(())
    }
}

#[tokio::test]
async fn postgres_records_all_kinds_and_replays_once() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    for kind in [
        NoticeKind::Outbid,
        NoticeKind::NewOffer,
        NoticeKind::EndingSoon,
        NoticeKind::Won,
        NoticeKind::MatchingSearch,
    ] {
        let mut event = notice(kind);
        let id = h.record(&event).await?;
        assert_eq!(id, h.record(&event).await?);
        event.evidence = Uuid::now_v7();
        assert!(matches!(
            h.record(&event).await,
            Err(Error::IdempotencyConflict)
        ));
    }
    assert_eq!(h.count("bazaar_notification_outbox").await?, 5);
    while h.api.dispatch_one().await? {}
    assert_eq!(h.count("test_deliveries").await?, 5);
    h.finish().await
}

#[tokio::test]
async fn postgres_disabled_keeps_pending_and_rollback_removes_event() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(mut h) = Harness::new().await? else {
        return Ok(());
    };
    let event = notice(NoticeKind::Outbid);
    let mut tx = h.api.pool.begin().await?;
    h.api.record(&mut tx, &event).await?;
    tx.rollback().await?;
    assert_eq!(h.count("bazaar_notification_outbox").await?, 0);
    h.api.flags = NotificationFlags::default();
    h.record(&event).await?;
    assert!(matches!(h.api.dispatch_one().await, Err(Error::Disabled)));
    assert_eq!(h.count("test_deliveries").await?, 0);
    let state: String = sqlx::query_scalar("SELECT state FROM bazaar_notification_outbox")
        .fetch_one(&h.api.pool)
        .await?;
    assert_eq!(state, "pending");
    h.finish().await
}

#[tokio::test]
async fn postgres_unknown_evidence_and_bad_input_deny() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let mut event = notice(NoticeKind::Won);
    h.api.evidence.0.store(false, Ordering::SeqCst);
    assert!(matches!(h.record(&event).await, Err(Error::Denied)));
    event.recipient = Uuid::nil();
    assert!(matches!(h.record(&event).await, Err(Error::InvalidInput)));
    assert_eq!(h.count("bazaar_notification_outbox").await?, 0);
    h.finish().await
}

#[tokio::test]
async fn postgres_revoked_evidence_suppresses_and_failed_sink_retries_atomically() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    h.record(&notice(NoticeKind::MatchingSearch)).await?;
    h.api.sink.0.store(true, Ordering::SeqCst);
    assert!(h.api.dispatch_one().await.is_err());
    assert_eq!(h.count("test_deliveries").await?, 0);
    h.api.sink.0.store(false, Ordering::SeqCst);
    assert!(h.api.dispatch_one().await?);
    assert_eq!(h.count("test_deliveries").await?, 1);
    h.record(&notice(NoticeKind::EndingSoon)).await?;
    h.api.evidence.0.store(false, Ordering::SeqCst);
    assert!(h.api.dispatch_one().await?);
    assert_eq!(h.count("test_deliveries").await?, 1);
    assert!(!h.api.dispatch_one().await?);
    h.finish().await
}

#[tokio::test]
async fn postgres_concurrent_dispatch_has_one_effect() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    h.record(&notice(NoticeKind::NewOffer)).await?;
    let (a, b) = tokio::join!(h.api.dispatch_one(), h.api.dispatch_one());
    assert_eq!(usize::from(a?) + usize::from(b?), 1);
    assert_eq!(h.count("test_deliveries").await?, 1);
    h.finish().await
}

struct FailRecipient(Uuid);
impl NoticeSink for FailRecipient {
    async fn enqueue(
        &self,
        db: &mut PgConnection,
        id: Uuid,
        notice: &BazaarNotice,
    ) -> Result<(), Error> {
        if notice.recipient == self.0 {
            return Err(Error::Denied);
        }
        sqlx::query("INSERT INTO test_deliveries VALUES($1)")
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }
}
#[tokio::test]
async fn postgres_failing_sink_does_not_starve_later_notice() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let blocked = notice(NoticeKind::NewOffer);
    h.record(&blocked).await?;
    h.record(&notice(NoticeKind::Won)).await?;
    let api = BazaarNotifications {
        pool: h.api.pool.clone(),
        evidence: Evidence(AtomicBool::new(true)),
        sink: FailRecipient(blocked.recipient),
        flags: NotificationFlags { enabled: true },
    };
    assert!(api.dispatch_one().await.is_err());
    assert!(api.dispatch_one().await?);
    assert_eq!(h.count("test_deliveries").await?, 1);
    h.finish().await?;
    eprintln!(
        "postgres_failing_sink_does_not_starve_later_notice: {:?}",
        started.elapsed()
    );
    Ok(())
}

struct FencedEvidence(std::sync::Arc<tokio::sync::Notify>);
impl NoticeEvidence for FencedEvidence {
    async fn verify(
        &self,
        db: &mut PgConnection,
        _: &BazaarNotice,
        _: OffsetDateTime,
    ) -> Result<bool, Error> {
        self.0.notify_one();
        sqlx::query("SELECT pg_advisory_xact_lock(64006)")
            .execute(db)
            .await?;
        Ok(true)
    }
}
#[tokio::test]
async fn postgres_notification_record_and_dispatch_share_evidence_lock_order() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let event = notice(NoticeKind::Won);
    let id = h.record(&event).await?;
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let api = std::sync::Arc::new(BazaarNotifications {
        pool: h.api.pool.clone(),
        evidence: FencedEvidence(entered.clone()),
        sink: Sink(AtomicBool::new(false)),
        flags: NotificationFlags { enabled: true },
    });
    let mut record = h.api.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(64006)")
        .execute(&mut *record)
        .await?;
    let dispatch = api.clone();
    let task = tokio::spawn(async move { dispatch.dispatch_one().await });
    entered.notified().await;
    assert_eq!(api.record(&mut record, &event).await?, id);
    record.commit().await?;
    assert!(task.await??);
    assert_eq!(h.count("test_deliveries").await?, 1);
    h.finish().await?;
    eprintln!(
        "postgres_notification_record_and_dispatch_share_evidence_lock_order: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_auction_leader_change_captures_only_committed_outbid() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, admin, schema) = auction_database().await?;
    let listing = Uuid::now_v7();
    let seller = Uuid::now_v7();
    let leader = Uuid::now_v7();
    let challenger = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
         VALUES($1,$2,'item','auction','coins',100,false,'active',clock_timestamp()+interval '1 day')",
    )
    .bind(listing)
    .bind(seller)
    .execute(&pool)
    .await?;
    let bid = |account| {
        sqlx::query(
            "UPDATE bazaar_listings SET leader=$2,leader_max=200,reservation=id WHERE id=$1",
        )
        .bind(listing)
        .bind(account)
    };
    bid(leader).execute(&pool).await?;
    bid(leader).execute(&pool).await?;
    let mut tx = pool.begin().await?;
    bid(challenger).execute(&mut *tx).await?;
    tx.rollback().await?;
    let recorded = || {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT recipient_id FROM bazaar_notification_outbox WHERE listing_id=$1 AND kind='outbid'",
        )
        .bind(listing)
    };
    assert!(recorded().fetch_all(&pool).await?.is_empty());
    bid(challenger).execute(&pool).await?;
    assert_eq!(recorded().fetch_all(&pool).await?, vec![leader]);
    drop_auction_database(pool, admin, schema).await
}

fn fixture_id(n: u128) -> Uuid {
    Uuid::from_u128(0x0192_a000_0000_7000_8000_0000_0000_0000 + n)
}

async fn fixture_auction(db: &mut Transaction<'_, Postgres>) -> TestResult<crate::game::Authority> {
    use crate::game::{
        Authority, AuthorityConfig, BazaarAuthorityDecisionV1, Outbox, PINNED_CONTRACT_SHA256,
        PreparedIntent, ReceiptResult, RecoveryFence, Settings, event_wire,
    };
    use prost::Message;
    use sha2::{Digest, Sha256};

    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/fixtures/plat3/decisions.json"))?;
    let vectors = fixture["vectors"]
        .as_array()
        .ok_or("missing decision vectors")?;
    let vector = |name| {
        vectors
            .iter()
            .find(|row| row["name"] == name)
            .and_then(|row| row["wire"].as_str())
            .ok_or("missing decision vector")
    };
    let key_hex = vectors
        .iter()
        .find_map(|row| row["fixture_public_key_hex"].as_str())
        .ok_or("missing fixture public key")?;
    let mut key = [0; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&key_hex[i * 2..i * 2 + 2], 16)?;
    }
    let world = fixture_id(0x12);
    let listing = fixture_id(0x20);
    let seller = fixture_id(0x11);
    let authority = Authority {
        config: AuthorityConfig {
            enabled: true,
            contract_sha256: Some(PINNED_CONTRACT_SHA256),
            v2_receipts_accepted: true,
            eligibility_and_escrow_accepted: true,
            inbox_and_item_classes_accepted: true,
            gold_fee_and_headroom_accepted: true,
            common_recovery_scope_qualified: true,
            signing_and_retention_accepted: true,
            receipt_authority: "oteryn:character-authority:primary".into(),
            projection_authority: "oteryn:game:primary".into(),
            snapshot_keys: vec![(
                "fixture-example-1".into(),
                ed25519_dalek::VerifyingKey::from_bytes(&key)?,
            )],
            worlds: vec![world],
            escrow_account_id: None,
            character_cooldown_seconds: None,
            character_history_complete_since: None,
        },
        fence: RecoveryFence {
            projection_epoch: 3,
            recovery_generation: 3,
        },
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    sqlx::query("UPDATE bazaar_game_issuer SET projection_epoch=3,recovery_generation=3")
        .execute(&mut **db)
        .await?;
    sqlx::query("INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,ends_at) VALUES($1,$2,'item','auction','coins',10000,false,now()+interval '2 days')")
        .bind(listing).bind(seller).execute(&mut **db).await?;
    sqlx::query("INSERT INTO bazaar_item_details(id,definition_key,definition_revision,world_id,seller_character_id,item_instance_id,quantity) VALUES($1,'fixture-sword','v1',$2,$3,$4,1)")
        .bind(listing).bind(world).bind(fixture_id(0x21)).bind(fixture_id(0x22)).execute(&mut **db).await?;

    let wire = vector("escrow_intent")?;
    let intent = PreparedIntent::parse(wire)?;
    let envelope: serde_json::Value = serde_json::from_str(wire)?;
    let revision = envelope["source_revision"]
        .as_str()
        .ok_or("missing escrow source revision")?;
    let operation = fixture_id(2);
    sqlx::query("INSERT INTO bazaar_game_outbox(operation_id,issuance_key,listing_id,actor_id,command,source_revision,intent,binding_digest,projection_epoch,recovery_generation) VALUES($1,$2,$3,$4,$5,$6::text::numeric,$7,$8,3,3)")
        .bind(operation).bind("notice-test-escrow").bind(listing).bind(seller)
        .bind(intent.command().wire()).bind(revision).bind(wire).bind(intent.binding_digest())
        .execute(&mut **db).await?;
    let receipt = vector("escrow_receipt")?;
    assert_eq!(
        authority
            .receive(
                db,
                &authority.config.receipt_authority,
                receipt.as_bytes(),
                u64::try_from(now)?
            )
            .await?,
        ReceiptResult::Stored
    );
    let payload = BazaarAuthorityDecisionV1 {
        intent_sha256: Sha256::digest(intent.bytes()).to_vec(),
        receipt_sha256: Sha256::digest(receipt.as_bytes()).to_vec(),
        recovery_generation: 3,
    }
    .encode_to_vec();
    let audit = event_wire::EventEnvelope {
        envelope_revision: 1,
        event_id: Uuid::now_v7().as_bytes().to_vec(),
        event_type_id: 6,
        event_schema_revision: 1,
        durability_class: 2,
        privacy_class: 3,
        retention_profile_id: "PLAT3_AUTHORITY_AUDIT_RETENTION_V1".into(),
        occurred_at_unix_ms: now * 1000,
        operation_id: Some(operation.as_bytes().to_vec()),
        world_id: Some(world.as_bytes().to_vec()),
        transaction_event: Some(event_wire::TransactionEventRef {
            transaction_id: Uuid::now_v7().as_bytes().to_vec(),
            ordinal: 1,
            count: 1,
        }),
        server_build_id: "fixture-game-build".into(),
        payload_sha256: Sha256::digest(&payload).to_vec(),
        payload,
        ..Default::default()
    };
    assert_eq!(
        authority
            .ingest_decision(
                db,
                &authority.config.projection_authority,
                &audit.encode_to_vec(),
                u64::try_from(now)?
            )
            .await?,
        ReceiptResult::Stored
    );
    let outbox = Outbox {
        settings: Settings {
            preparation_enabled: true,
            game_enabled: false,
        },
    };
    let status = vector("delivered_status")?
        .replace(
            "\"projection_revision\":\"2\"",
            "\"projection_revision\":\"1\"",
        )
        .replace("\"1790000002\"", &format!("\"{now}\""))
        .replace("DELIVERED", "ESCROWED")
        .replace("\"custody_revision\":\"2\"", "\"custody_revision\":\"1\"")
        .replace("000000000004", "000000000002");
    let policy = format!(
        "{{\"contract_version\":2,\"operation\":\"PublishBazaarTransferabilityV1\",\"source_authority\":\"oteryn:game:primary\",\"world_id\":\"{world}\",\"projection_epoch\":\"3\",\"projection_revision\":\"4\",\"source_observed_at\":\"{now}\",\"eligibility_revision\":\"4\",\"definitions\":[{{\"definition\":{{\"family\":\"item\",\"production_key\":\"fixture-sword\",\"revision_ref\":\"v1\"}},\"tradeable\":true,\"max_quantity\":1,\"allowed_attribute_keys\":[\"tier\"]}}]}}"
    );
    let watermark = format!(
        "{{\"contract_version\":2,\"operation\":\"PublishBazaarWatermarkV1\",\"source_authority\":\"oteryn:game:primary\",\"projection_epoch\":\"3\",\"complete_through\":\"{now}\",\"observed_at\":\"{now}\"}}"
    );
    for projection in [&status, &policy, &watermark] {
        outbox
            .ingest(
                db,
                &authority.config.projection_authority,
                projection.as_bytes(),
                u64::try_from(now)?,
            )
            .await?;
    }
    authority.finish_resync(db, &[world]).await?;
    sqlx::query("INSERT INTO bazaar_authority_assets(listing_id,request_id,world_id,seller_character_id,asset_id,expected_revision,session_hash,quantity,publication_consent,input_binding) VALUES($1,$1,$2,$3,$4,7,$5,1,true,'notification-fixture')")
        .bind(listing).bind(world).bind(fixture_id(0x21)).bind(fixture_id(0x22))
        .bind([1_u8;32].as_slice()).execute(&mut **db).await?;
    Ok(authority)
}

#[tokio::test]
async fn postgres_auction_dispatch_retries_once_and_rechecks_current_evidence() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, admin, schema) = auction_database().await?;

    let listing = fixture_id(0x20);
    let leader = fixture_id(0x13);
    let challenger = fixture_id(0x14);
    let revoked = fixture_id(0x15);
    let subscribed = fixture_id(0x16);
    let mut tx = pool.begin().await?;
    let authority = fixture_auction(&mut tx).await?;
    for actor in [fixture_id(0x11), leader, challenger, revoked, subscribed] {
        sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,$2,now(),'synthetic','active','en')")
            .bind(actor).bind(format!("{actor}@invalid.test")).execute(&mut *tx).await?;
    }
    let saved = serde_json::to_string(&SearchQuery {
        text: "fixture-sword".into(),
        ..SearchQuery::default()
    })?;
    for actor in [revoked, subscribed] {
        sqlx::query(
            "INSERT INTO bazaar_saved_searches(account,name,query) VALUES($1,'fixture sword',$2)",
        )
        .bind(actor)
        .bind(&saved)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE bazaar_listings SET state='active',ends_at=clock_timestamp()+interval '40 minutes' WHERE id=$1")
        .bind(listing).execute(&mut *tx).await?;
    tx.commit().await?;
    for actor in [revoked, subscribed] {
        sqlx::query("INSERT INTO bazaar_watches(account,listing_id) VALUES($1,$2)")
            .bind(actor)
            .bind(listing)
            .execute(&pool)
            .await?;
    }
    let lead = |actor| {
        sqlx::query(
            "UPDATE bazaar_listings SET leader=$2,leader_max=15000,reservation=id WHERE id=$1",
        )
        .bind(listing)
        .bind(actor)
    };
    lead(leader).execute(&pool).await?;
    lead(challenger).execute(&pool).await?;

    let api = BazaarNotifications {
        pool: pool.clone(),
        evidence: AuctionEvidence(authority),
        sink: PortalInbox,
        flags: NotificationFlags { enabled: true },
    };
    let watermark: String = sqlx::query_scalar(
        "DELETE FROM bazaar_game_projections WHERE kind='WATERMARK' RETURNING canonical_body",
    )
    .fetch_one(&pool)
    .await?;
    api.fan_out_subscriptions().await?;
    api.fan_out_subscriptions().await?;
    while api.dispatch_one().await? {}
    let ready_for_retry: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bazaar_notice_subscriptions WHERE NOT done")
            .fetch_one(&pool)
            .await?;
    let pending: String =
        sqlx::query_scalar("SELECT state FROM bazaar_notification_outbox WHERE kind='outbid'")
            .fetch_one(&pool)
            .await?;
    assert_eq!((ready_for_retry, pending.as_str()), (2, "pending"));

    let mut tx = pool.begin().await?;
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(&mut *tx)
            .await?;
    crate::game::Outbox {
        settings: crate::game::Settings {
            preparation_enabled: true,
            game_enabled: false,
        },
    }
    .ingest(
        &mut tx,
        &api.evidence.0.config.projection_authority,
        watermark.as_bytes(),
        u64::try_from(now)?,
    )
    .await?;
    sqlx::query("UPDATE bazaar_notice_subscriptions SET run_after=clock_timestamp()")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE bazaar_notification_outbox SET updated_at=clock_timestamp()")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    api.fan_out_subscriptions().await?;
    api.fan_out_subscriptions().await?;
    let before_revocation: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM bazaar_notification_outbox WHERE recipient_id=$1 AND state='pending' ORDER BY kind",
    )
    .bind(revoked)
    .fetch_all(&pool)
    .await?;
    assert_eq!(before_revocation, ["ending-soon", "matching-search"]);
    sqlx::query("DELETE FROM bazaar_watches WHERE account=$1")
        .bind(revoked)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM bazaar_saved_searches WHERE account=$1")
        .bind(revoked)
        .execute(&pool)
        .await?;
    while api.dispatch_one().await? {}

    let delivered: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT n.account_id,o.kind FROM notifications n
         JOIN bazaar_notification_outbox o ON o.id=n.id WHERE n.category='bazaar' ORDER BY o.kind",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        delivered,
        vec![
            (subscribed, "ending-soon".into()),
            (subscribed, "matching-search".into()),
            (leader, "outbid".into()),
        ]
    );

    // Simulate replay with a previously materialized delivery identity.
    sqlx::query("UPDATE bazaar_notification_outbox SET state='pending' WHERE kind='outbid'")
        .execute(&pool)
        .await?;
    assert!(api.dispatch_one().await?);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM notifications WHERE account_id=$1")
        .bind(leader)
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);

    lead(leader).execute(&pool).await?;
    sqlx::query("INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason) VALUES($1,1,$2,'fixture moderation hold')")
        .bind(listing).bind(fixture_id(0x11)).execute(&pool).await?;
    assert!(api.dispatch_one().await?);
    let state: String = sqlx::query_scalar(
        "SELECT state FROM bazaar_notification_outbox WHERE recipient_id=$1 AND kind='outbid'",
    )
    .bind(challenger)
    .fetch_one(&pool)
    .await?;
    assert_eq!(state, "suppressed");

    sqlx::query("DELETE FROM bazaar_moderation_holds WHERE listing_id=$1")
        .bind(listing)
        .execute(&pool)
        .await?;
    let sale = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO bazaar_settlements(id,listing_id,buyer,seller,currency,amount,commission,seller_net,reservation,idempotency_key)
         VALUES($1,$2,$3,$4,'coins',10000,1000,9000,$2,'notice-test')",
    )
    .bind(sale)
    .bind(listing)
    .bind(leader)
    .bind(fixture_id(0x11))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE bazaar_listings SET state='awaiting_delivery',kind='character' WHERE id=$1",
    )
    .bind(listing)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    assert!(!api.dispatch_one().await?);

    // A completion marker without current delivery evidence cannot produce a win.
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE bazaar_settlements SET completed_at=clock_timestamp() WHERE id=$1")
        .bind(sale)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE bazaar_listings SET state='completed' WHERE id=$1")
        .bind(listing)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert!(api.dispatch_one().await?);
    let state: String = sqlx::query_scalar(
        "SELECT state FROM bazaar_notification_outbox WHERE transition_id=$1 AND kind='won'",
    )
    .bind(sale)
    .fetch_one(&pool)
    .await?;
    assert_eq!(state, "suppressed");

    drop_auction_database(pool, admin, schema).await
}

async fn auction_database() -> TestResult<(PgPool, PgPool, String)> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let admin = PgPool::connect(&url).await?;
    let schema = format!("bazaar_notices_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |db, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(db)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;

    Ok((pool, admin, schema))
}

async fn drop_auction_database(pool: PgPool, admin: PgPool, schema: String) -> TestResult {
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}
