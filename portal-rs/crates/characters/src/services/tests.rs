#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[cfg(test)]
mod unit {
    use super::super::*;
    #[test]
    fn namelock_flag_requires_qualified_dependencies() {
        let qualified = super::settings();
        assert!(!Settings::default().namelock);
        assert!(qualified.namelock_ready(&qualified));
        for disable in [
            |s: &mut Settings| s.enabled = false,
            |s: &mut Settings| s.rename = false,
            |s: &mut Settings| s.wallet_enabled = false,
            |s: &mut Settings| s.projection_enabled = false,
            |s: &mut Settings| s.exchange_enabled = false,
            |s: &mut Settings| s.clock_uncertainty_seconds = None,
            |s: &mut Settings| s.projection_authority.clear(),
        ] {
            let mut settings = qualified.clone();
            disable(&mut settings);
            assert!(!settings.namelock_ready(&qualified));
        }
        assert!(!qualified.namelock_ready(&Settings::default()));
    }

    #[test]
    fn flags_default_off_and_schedule_requires_cancellation() {
        let mut s = Settings::default();
        assert!(!s.placement.world_transfer);
        assert!(!s.placement.sex_change);
        assert!(!s.permits(&Action::Schedule));
        assert!(!s.permits(&Action::Rename {
            requested_name: "Aldric".into()
        }));
        s.enabled = true;
        s.schedule_deletion = true;
        s.projection_enabled = true;
        s.exchange_enabled = true;
        s.command_authority = "commands".into();
        s.projection_authority = "services".into();
        s.clock_uncertainty_seconds = Some(0);
        s.freshness_seconds = Some(30);
        assert!(!s.permits(&Action::Schedule));
        s.cancel_deletion = true;
        assert!(s.permits(&Action::Schedule));
        s.schedule_deletion = false;
        assert!(s.permits(&Action::Cancel {
            deletion_operation_id: Uuid::now_v7()
        }));
    }
}
use super::*;
use crate::restore::Restore;
use axum::{
    body::{Body, to_bytes},
    http::{Request as HttpRequest, StatusCode},
};
use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;
use tower::ServiceExt;
const COMMAND_AUTHORITY: &str = "oteryn:character-authority:primary";
const PROJECTION_AUTHORITY: &str = "oteryn:character-services:primary";
struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> Option<Self> {
        Self::open_at(None).await
    }

    async fn open_at(migration: Option<i64>) -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED PostgreSQL T46 test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let admin = PgPool::connect(&url).await.unwrap();
        let schema = format!("t46_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        // Migrations run without the statement timeout: they wait on the
        // migrator's database-wide lock while other schemas migrate.
        let migrator_search = schema.clone();
        let migrator = PgPoolOptions::new()
            .max_connections(1)
            .after_connect(move |c, _| {
                let search = migrator_search.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(search)
                        .execute(c)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        if let Some(version) = migration {
            oteryn_db::MIGRATOR
                .run_to(version, &migrator)
                .await
                .unwrap();
        } else {
            oteryn_db::migrate(&migrator).await.unwrap();
        }
        migrator.close().await;
        let search = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .after_connect(move |c, _| {
                let search = search.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(search)
                        .execute(&mut *c)
                        .await?;
                    sqlx::query("SET statement_timeout='10s'")
                        .execute(c)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        Some(Self {
            pool,
            admin,
            schema,
        })
    }
    async fn close(self) {
        self.pool.close().await;
        crate::test_support::drop_migrated_schema(&self.admin, &self.schema)
            .await
            .unwrap();
        self.admin.close().await;
    }
}
fn settings() -> Settings {
    Settings {
        enabled: true,
        schedule_deletion: true,
        cancel_deletion: true,
        rename: true,
        namelock: false,
        placement: world_transfer::Flags::default(),
        projection_enabled: true,
        exchange_enabled: true,
        wallet_enabled: true,
        command_authority: COMMAND_AUTHORITY.into(),
        projection_authority: PROJECTION_AUTHORITY.into(),
        clock_uncertainty_seconds: Some(0),
        freshness_seconds: Some(30),
        rename_price: Some(Price {
            product_id: "character.rename".into(),
            version: 1,
            coins: 70,
        }),
    }
}
async fn current(pool: &PgPool) -> u64 {
    let n: i64 = sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
        .fetch_one(pool)
        .await
        .unwrap();
    n as u64
}
fn snapshot(
    account: Uuid,
    character: Uuid,
    revision: u64,
    cr: u64,
    lifecycle: &str,
    deletion: Option<(Uuid, u64, u64)>,
    at: u64,
) -> String {
    let (id, start, end) = deletion
        .map(|(id, s, e)| (format!("\"{id}\""), format!("\"{s}\""), format!("\"{e}\"")))
        .unwrap_or(("null".into(), "null".into(), "null".into()));
    format!(
        "{{\"contract_version\":2,\"operation\":\"PublishCharacterServiceStateV2\",\"source_authority\":\"{PROJECTION_AUTHORITY}\",\"account_id\":\"{account}\",\"character_id\":\"{character}\",\"projection_epoch\":\"1\",\"projection_revision\":\"{revision}\",\"source_observed_at\":\"{at}\",\"character_revision\":\"{cr}\",\"world_id\":\"01934f10-7c02-7001-805b-3b1122334401\",\"name\":\"Aldric\",\"sex\":null,\"lifecycle\":\"{lifecycle}\",\"deletion_operation_id\":{id},\"deletion_scheduled_at\":{start},\"deletion_effective_at\":{end}}}"
    )
}
async fn seed(s: &Services, account: Uuid, character: Uuid, coins: i64) {
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES ($1,$1::text||'@example.invalid','test','active',now(),'en') ON CONFLICT DO NOTHING")
        .bind(account)
        .execute(&s.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='lcfa',complete_through=floor(extract(epoch FROM statement_timestamp())),observed_at=floor(extract(epoch FROM statement_timestamp()))").execute(&s.pool).await.unwrap();
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES ($1,'lcfa','1','1',1,$2) ON CONFLICT DO NOTHING").bind(account).bind(vec![0u8;32]).execute(&s.pool).await.unwrap();
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES ($1,$2,$3,'Aldric','AVAILABLE')").bind(account).bind(character).bind(Uuid::now_v7()).execute(&s.pool).await.unwrap();
    let at = current(&s.pool).await;
    s.ingest(
        snapshot(account, character, 1, 8, "ACTIVE", None, at).as_bytes(),
        false,
    )
    .await
    .unwrap();
    s.ingest(format!("{{\"contract_version\":2,\"operation\":\"PublishCharacterServiceWatermarkV2\",\"source_authority\":\"{PROJECTION_AUTHORITY}\",\"projection_epoch\":\"1\",\"complete_through\":\"{at}\",\"observed_at\":\"{at}\"}}").as_bytes(),true).await.unwrap();
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(account)
        .execute(&s.pool)
        .await
        .unwrap();
    if coins > 0 {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES ($1,'adjustment',$2,$3)").bind(id).bind(account).bind(coins).execute(&s.pool).await.unwrap();
        sqlx::query("INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta) VALUES ($1,$2,$3,$4,0)").bind(Uuid::now_v7()).bind(id).bind(account).bind(coins).execute(&s.pool).await.unwrap();
    }
}
fn rename(character: Uuid) -> super::Request {
    super::Request {
        accepted_price: Some(70),
        request_id: Uuid::now_v7(),
        character_id: character,
        action: Action::Rename {
            requested_name: "Aldric Vale".into(),
        },
    }
}
impl Services {
    // Quote the seeded snapshot before the request and use the original quote
    // for exact retries, including tests that advance the snapshot after issue.
    async fn request_rename_fixture(
        &self,
        actor: Uuid,
        request: Request,
    ) -> Result<commands::CommandStatus, Error> {
        let quoted = sqlx::query_as::<_, (String, String)>(
            "SELECT o.rename_confirmed_name, c.intent_json::jsonb->>'expected_character_revision'
             FROM character_service_orders o JOIN character_commands c ON c.id=o.operation_id
             WHERE o.request_id=$1
             UNION ALL
             SELECT snapshot_json::jsonb->>'name', snapshot_json::jsonb->>'character_revision'
             FROM character_service_states WHERE character_id=$2
             LIMIT 1",
        )
        .bind(request.request_id)
        .bind(request.character_id)
        .fetch_optional(&self.pool)
        .await?;
        // Tests removing a projection still submit the quote from the seeded state.
        let (name, revision) = quoted.unwrap_or_else(|| ("Aldric".into(), "8".into()));
        let quote = RenameConfirmation {
            lock_quote: None,
            name,
            revision: wire::number(&revision, false)?,
        };
        self.request_in_session(actor, request, None, Some(&quote))
            .await
    }
}

fn receipt(c: &commands::CommandStatus, committed: bool, generation: u64) -> String {
    let v = wire::decode_value(c.intent_json.as_bytes(), 4096).unwrap();
    let cmd = wire::string(&v, "command").unwrap();
    let code = if committed {
        "CHAR_CMD_OK"
    } else {
        "CHAR_CMD_INTENT_EXPIRED"
    };
    let outcome = if committed { "COMMITTED" } else { "REJECTED" };
    let mut raw = format!(
        "{{\"contract_version\":2,\"operation\":\"PublishCharacterCommandReceiptV2\",\"source_authority\":\"{COMMAND_AUTHORITY}\",\"command\":\"{cmd}\",\"operation_id\":\"{}\",\"outcome\":\"{outcome}\",\"result_code\":\"{code}\"",
        c.operation_id
    );
    if committed {
        let account = wire::string(&v, "account_id").unwrap();
        let character = wire::string(&v, "character_id").unwrap();
        let cr = wire::number(
            wire::string(&v, "expected_character_revision").unwrap(),
            false,
        )
        .unwrap()
            + 1;
        raw += &format!(
            ",\"character_id\":\"{character}\",\"account_id\":\"{account}\",\"character_revision\":\"{cr}\",\"projection_epoch\":\"1\",\"projection_revision\":\"2\""
        );
        if cmd == wire::RENAME {
            raw += ",\"previous_name\":\"Aldric\",\"name\":\"Aldric Vale\"";
        }
        if cmd == wire::SCHEDULE {
            raw += &format!(
                ",\"lifecycle\":\"DELETION_PENDING\",\"deletion_operation_id\":\"{}\",\"deletion_scheduled_at\":\"1790000000\",\"deletion_effective_at\":\"1790000100\"",
                c.operation_id
            );
        }
        if cmd == wire::CANCEL {
            raw += &format!(
                ",\"lifecycle\":\"ACTIVE\",\"deletion_operation_id\":\"{}\"",
                wire::string(&v, "deletion_operation_id").unwrap()
            );
        }
    }
    raw += &format!(",\"recovery_generation\":\"{generation}\",\"decided_at\":\"1790000002\"}}");
    raw
}
async fn balance(s: &Services, account: Uuid) -> (i64, i64) {
    let b = s.wallet().balance(account).await.unwrap();
    (b.available, b.reserved)
}
async fn bazaar_character_listing(
    tx: &mut PgConnection,
    account: Uuid,
    character: Uuid,
    world: Uuid,
) -> Uuid {
    let listing = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,ends_at)
                 VALUES($1,$2,'character','auction','coins',100,false,now()+interval '1 day')",
    )
    .bind(listing)
    .bind(account)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO bazaar_authority_assets(listing_id,request_id,world_id,seller_character_id,asset_id,expected_revision,session_hash,quantity,publication_consent,input_binding)
                 VALUES($1,$2,$3,$4,$4,8,$5,1,true,jsonb_build_object('asset_id',$4::uuid)::text)")
        .bind(listing)
        .bind(Uuid::now_v7())
        .bind(world)
        .bind(character)
        .bind(Sha256::digest(listing.as_bytes()).to_vec())
        .execute(tx)
        .await
        .unwrap();
    listing
}

async fn bazaar_intent(tx: &mut PgConnection, account: Uuid, listing: Uuid, intent: &str) {
    sqlx::query("INSERT INTO bazaar_game_outbox(operation_id,issuance_key,listing_id,actor_id,command,source_revision,intent,binding_digest,projection_epoch,recovery_generation)
                 SELECT (j->>'operation_id')::uuid,j->>'operation_id',$2,$3,j->>'command',(j->>'source_revision')::numeric,$1,$4,1,1 FROM (SELECT $1::jsonb AS j) i")
        .bind(intent)
        .bind(listing)
        .bind(account)
        .bind(hex::encode(Sha256::digest(intent.as_bytes())))
        .execute(tx)
        .await
        .unwrap();
}

async fn assert_no_service_issuance(service: &Services, account: Uuid) {
    assert_eq!(balance(service, account).await, (100, 0));
    let wrote: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wallet_operations WHERE account_id=$1 AND kind='reserve')
          OR EXISTS(SELECT 1 FROM character_service_orders WHERE account_id=$1)
          OR EXISTS(SELECT 1 FROM character_placement_requests WHERE account_id=$1)
          OR EXISTS(SELECT 1 FROM character_commands WHERE account_id=$1)",
    )
    .bind(account)
    .fetch_one(&service.pool)
    .await
    .unwrap();
    assert!(!wrote);
}

#[tokio::test]
async fn postgres_bazaar_lock_committed_while_service_waits_blocks_rename() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let service = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&service, account, character, 100).await;

    let mut bazaar = db.pool.begin().await.unwrap();
    sqlx::query("UPDATE bazaar_game_issuer SET source_revision=1, projection_epoch=1, recovery_generation=1 WHERE singleton")
        .execute(&mut *bazaar).await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *bazaar)
        .await
        .unwrap();
    let world = Uuid::now_v7();
    let listing = bazaar_character_listing(&mut bazaar, account, character, world).await;
    let operation = Uuid::now_v7();
    let decision = Uuid::now_v7();
    let issued = current(&db.pool).await;
    let expires = issued + 300;
    let intent = format!(
        r#"{{"contract_version":2,"command":"LockBazaarCharacter","variant":"PLATFORM_BAZAAR","issuer_authority":"OTERYN_PLATFORM_BAZAAR_AUTHORITY","issuer_decision_id":"{decision}","source_revision":"1","operation_id":"{operation}","listing_id":"{listing}","seller_account_id":"{account}","world_id":"{world}","character_id":"{character}","expected_character_revision":"8","eligibility_revision":"1","snapshot_schema_version":1,"issued_at_source":"{issued}","expires_at_source":"{expires}","audience":"OTERYN_GAME_BAZAAR_AUTHORITY"}}"#
    );
    bazaar_intent(&mut bazaar, account, listing, &intent).await;

    let writer = service.clone();
    let request = rename(character);
    let retry = request.clone();
    let mut issuance =
        tokio::spawn(async move { writer.request_rename_fixture(account, request).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            tokio::select! {
                result = &mut issuance => panic!("service finished before Bazaar committed: {result:?}"),
                waiting = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                       WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock')"
                ).bind(blocker).fetch_one(&db.pool) => {
                    if waiting.unwrap() {
                        break;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("service did not wait for the Bazaar issuer");
    bazaar.commit().await.unwrap();
    assert!(matches!(issuance.await.unwrap(), Err(Error::Conflict)));
    assert_no_service_issuance(&service, account).await;
    for lang in ["pl", "en"] {
        let page = browser::show_with(
            &service,
            Some(account),
            &character.to_string(),
            lang,
            "a".repeat(64),
            true,
        )
        .await;
        assert_eq!(page.status(), StatusCode::OK);
        let html = to_bytes(page.into_body(), 65536).await.unwrap();
        assert!(!String::from_utf8_lossy(&html).contains("name=\"accepted_price\""));
    }

    let mut bazaar = db.pool.begin().await.unwrap();
    let receipt = format!(
        r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV1","source_authority":"{COMMAND_AUTHORITY}","command":"LockBazaarCharacter","operation_id":"{operation}","outcome":"REJECTED","result_code":"CHAR_CMD_INTENT_EXPIRED","result_data":null,"recovery_generation":"1","decided_at":"{}"}}"#,
        current(&db.pool).await
    );
    let intent_hash = Sha256::digest(intent.as_bytes());
    let receipt_hash = Sha256::digest(receipt.as_bytes());
    sqlx::query("INSERT INTO bazaar_authority_receipts(operation_id,recovery_generation,source_authority,intent_digest,receipt_digest,receipt,outcome)
                 VALUES($1,1,$2,$3,$4,$5,'REJECTED')")
        .bind(operation)
        .bind(COMMAND_AUTHORITY)
        .bind(hex::encode(intent_hash))
        .bind(hex::encode(receipt_hash))
        .bind(&receipt)
        .execute(&mut *bazaar)
        .await
        .unwrap();
    bazaar.commit().await.unwrap();
    assert!(matches!(
        service.request_rename_fixture(account, retry.clone()).await,
        Err(Error::Conflict)
    ));
    assert_no_service_issuance(&service, account).await;

    // BazaarAuthorityDecisionV1 uses two 32-byte digest fields and generation 1.
    let mut decision = vec![0x0a, 32];
    decision.extend_from_slice(&intent_hash);
    decision.extend_from_slice(&[0x12, 32]);
    decision.extend_from_slice(&receipt_hash);
    decision.extend_from_slice(&[0x18, 1]);
    sqlx::query("INSERT INTO bazaar_authority_decisions(event_id,envelope_semantics,transaction_id,ordinal,event_count,operation_id,recovery_generation,source_authority,payload,payload_digest)
                 VALUES($1,$2,$3,1,1,$4,1,$5,$2,$6)")
        .bind(Uuid::now_v7())
        .bind(&decision)
        .bind(Uuid::now_v7())
        .bind(operation)
        .bind(PROJECTION_AUTHORITY)
        .bind(Sha256::digest(&decision).to_vec())
        .execute(&db.pool)
        .await
        .unwrap();

    let result = service
        .request_rename_fixture(account, retry.clone())
        .await
        .unwrap();
    assert_eq!(balance(&service, account).await, (30, 70));
    let replay = service
        .request_rename_fixture(account, retry)
        .await
        .unwrap();
    assert_eq!(replay.operation_id, result.operation_id);
    assert_eq!(balance(&service, account).await, (30, 70));
    db.close().await;
}

#[tokio::test]
async fn postgres_expired_unpublished_bazaar_bind_blocks_rename() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let service = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&service, account, character, 100).await;

    let mut bazaar = db.pool.begin().await.unwrap();
    sqlx::query("UPDATE bazaar_game_issuer SET source_revision=1, projection_epoch=1, recovery_generation=1 WHERE singleton")
        .execute(&mut *bazaar).await.unwrap();
    let world = Uuid::now_v7();
    let listing = bazaar_character_listing(&mut bazaar, account, character, world).await;
    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
        .execute(&mut *bazaar)
        .await
        .unwrap();
    let revision: i64 = sqlx::query_scalar(
        "SELECT nextval(pg_get_serial_sequence('character_commands','source_revision'))",
    )
    .fetch_one(&mut *bazaar)
    .await
    .unwrap();
    let operation = Uuid::now_v7();
    let decision = Uuid::now_v7();
    let escrow = Uuid::now_v7();
    let expires = current(&db.pool).await - 1;
    let issued = expires - 300;
    let binding = format!(
        r#"{{"character_id":"{character}","expected_from_account_id":"{account}","to_account_id":"{escrow}","purpose":"BAZAAR_LISTING_ESCROW"}}"#
    );
    let intent = format!(
        r#"{{"contract_version":1,"command":"TransferCharacterOwnership","variant":"PLATFORM_BAZAAR_TRANSFER","issuer_authority":"OTERYN_PLATFORM_CHARACTER_AUTHORITY","issuer_decision_id":"{decision}","source_revision":"{revision}","operation_id":"{operation}",{},"issued_at_source":"{issued}","expires_at_source":"{expires}","audience":"OTERYN_GAME_CHARACTER_AUTHORITY"}}"#,
        &binding[1..binding.len() - 1]
    );
    let digest = hex::encode(Sha256::digest(intent.as_bytes()));
    sqlx::query("INSERT INTO bazaar_authority_transfers(operation_id,listing_id,purpose,decision_id,source_revision,intent,intent_digest,binding,projection_epoch,recovery_generation)
                 VALUES($1,$2,'BAZAAR_LISTING_ESCROW',$3,$4,$5,$6,$7,1,1)")
        .bind(operation)
        .bind(listing)
        .bind(decision)
        .bind(revision)
        .bind(&intent)
        .bind(&digest)
        .bind(&binding)
        .execute(&mut *bazaar)
        .await
        .unwrap();
    let bind = Uuid::now_v7();
    let lock = Uuid::now_v7();
    let bind_decision = Uuid::now_v7();
    let bind_intent = format!(
        r#"{{"contract_version":2,"command":"BindBazaarCharacterTransfer","variant":"PLATFORM_BAZAAR","issuer_authority":"OTERYN_PLATFORM_BAZAAR_AUTHORITY","issuer_decision_id":"{bind_decision}","source_revision":"1","operation_id":"{bind}","listing_id":"{listing}","seller_account_id":"{account}","world_id":"{world}","character_id":"{character}","lock_id":"{lock}","expected_lock_revision":"1","transfer_operation_id":"{operation}","transfer_binding_digest":"{digest}","purpose":"BAZAAR_LISTING_ESCROW","sale_id":null,"funding":null,"issued_at_source":"{issued}","expires_at_source":"{expires}","audience":"OTERYN_GAME_BAZAAR_AUTHORITY"}}"#
    );
    bazaar_intent(&mut bazaar, account, listing, &bind_intent).await;
    bazaar.commit().await.unwrap();

    assert!(matches!(
        service
            .request_rename_fixture(account, rename(character))
            .await,
        Err(Error::Conflict)
    ));
    assert_no_service_issuance(&service, account).await;
    db.close().await;
}

#[tokio::test]
async fn postgres_reservation_insufficient_funds_and_transaction_rollback() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 60).await;
    assert!(matches!(
        s.request_rename_fixture(a, rename(c)).await,
        Err(Error::Denied)
    ));
    assert_eq!(balance(&s, a).await, (60, 0));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_commands")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    let mut tx = db.pool.begin().await.unwrap();
    s.wallet()
        .reserve_in(&mut tx, Uuid::now_v7(), a, 20)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(balance(&s, a).await, (60, 0));
    db.close().await;
}
#[tokio::test]
async fn postgres_concurrent_reservations_cannot_overspend() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    seed(&s, a, Uuid::now_v7(), 100).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = vec![];
    for _ in 0..2 {
        let w = s.wallet();
        let pool = db.pool.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            let mut tx = pool.begin().await.unwrap();
            let result = w.reserve_in(&mut tx, Uuid::now_v7(), a, 70).await;
            match result {
                Ok(_) => {
                    tx.commit().await.unwrap();
                    true
                }
                Err(oteryn_wallet::Error::Refused(oteryn_wallet::Refusal::InsufficientFunds)) => {
                    tx.rollback().await.unwrap();
                    false
                }
                e => panic!("unexpected reservation result: {e:?}"),
            }
        }));
    }
    let mut count = 0;
    for task in tasks {
        count += usize::from(task.await.unwrap());
    }
    assert_eq!(count, 1);
    assert_eq!(balance(&s, a).await, (30, 70));
    db.close().await;
}
#[tokio::test]
async fn postgres_settlement_replay_conflict_and_concurrency() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    seed(&s, a, Uuid::now_v7(), 100).await;
    let reservation = Uuid::now_v7();
    let key = Uuid::now_v7();
    let mut tx = db.pool.begin().await.unwrap();
    s.wallet()
        .reserve_in(&mut tx, reservation, a, 70)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tasks = vec![];
    for _ in 0..2 {
        let w = s.wallet();
        let pool = db.pool.clone();
        tasks.push(tokio::spawn(async move {
            let mut tx = pool.begin().await.unwrap();
            let receipt = w
                .settle_in(&mut tx, key, a, reservation, true)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            receipt.replayed
        }));
    }
    let r1 = tasks.remove(0).await.unwrap();
    let r2 = tasks.remove(0).await.unwrap();
    assert_ne!(r1, r2);
    assert_eq!(balance(&s, a).await, (30, 0));
    let mut tx = db.pool.begin().await.unwrap();
    assert!(
        s.wallet()
            .settle_in(&mut tx, key, a, reservation, false)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    assert!(
        s.wallet()
            .settle_in(&mut tx, Uuid::now_v7(), a, reservation, true)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    assert_eq!(balance(&s, a).await, (30, 0));
    db.close().await;
}
#[tokio::test]
async fn postgres_rename_receipt_capture_refusal_release_and_exact_replay() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 200).await;
    let r = rename(c);
    let cmd = s.request_rename_fixture(a, r.clone()).await.unwrap();
    assert_eq!(s.request_rename_fixture(a, r).await.unwrap(), cmd);
    assert_eq!(balance(&s, a).await, (130, 70));
    let raw = receipt(&cmd, true, 3);
    s.receive(raw.as_bytes()).await.unwrap();
    s.receive(raw.as_bytes()).await.unwrap();
    assert_eq!(balance(&s, a).await, (130, 0));
    assert!(matches!(
        s.receive(receipt(&cmd, false, 3).as_bytes()).await,
        Err(Error::Conflict)
    ));
    let other = Uuid::now_v7();
    seed(&s, a, other, 0).await;
    let cmd = s.request_rename_fixture(a, rename(other)).await.unwrap();
    s.receive(receipt(&cmd, false, 3).as_bytes()).await.unwrap();
    s.receive(receipt(&cmd, false, 3).as_bytes()).await.unwrap();
    assert_eq!(balance(&s, a).await, (130, 0));
    db.close().await;
}
// Seed Wallet's credited principal and its corresponding available lot.
async fn service_purchase_lot(
    s: &Services,
    account: Uuid,
    coins: i64,
    age: i32,
    hold: i32,
) -> Uuid {
    let purchase = Uuid::now_v7();
    let credit = Uuid::now_v7();
    sqlx::query(
        "WITH operation AS (
            INSERT INTO wallet_operations(id,kind,account_id,amount)
            VALUES ($2,'top_up',$3,$4) RETURNING id
         ), entry AS (
            INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
            SELECT $5,id,$3,$4,0 FROM operation
         )
         INSERT INTO wallet_purchase_lots(purchase_id,credit_operation_id,account_id,
             credited,remaining,provider,capture_id,method_code,sandbox,purchased_at,
             matures_at,hold_days,policy_revision)
         SELECT $1,id,$3,$4,$4,'test',$1::uuid::text,'card',false,
                statement_timestamp()-$6::int*interval '24 hours',
                statement_timestamp()+($7::int-$6::int)*interval '24 hours',$7,'test'
         FROM operation",
    )
    .bind(purchase)
    .bind(credit)
    .bind(account)
    .bind(coins)
    .bind(Uuid::now_v7())
    .bind(age)
    .bind(hold)
    .execute(&s.pool)
    .await
    .unwrap();
    purchase
}

async fn service_lots(s: &Services, account: Uuid) -> Vec<(Uuid, i64, String)> {
    sqlx::query_as(
        "SELECT purchase_id,remaining,matures_at::text FROM wallet_purchase_lots
         WHERE account_id=$1 ORDER BY purchased_at,purchase_id",
    )
    .bind(account)
    .fetch_all(&s.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn postgres_own_use_release_after_flag_off_restores_original_lots() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("own-use test requires PostgreSQL");
    let mut s = Services::new(db.pool.clone(), settings());
    s.coin_maturity = true;
    let (a, c) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&s, a, c, 100).await;
    let older = service_purchase_lot(&s, a, 50, 2, 180).await;
    let newer = service_purchase_lot(&s, a, 40, 1, 30).await;
    let original = service_lots(&s, a).await;
    let cmd = s.request_rename_fixture(a, rename(c)).await.unwrap();
    let held = service_lots(&s, a).await;
    assert_eq!(
        held,
        vec![
            (older, 0, original[0].2.clone()),
            (newer, 20, original[1].2.clone())
        ]
    );
    assert_eq!(balance(&s, a).await, (120, 70));

    s.coin_maturity = false;
    let raw = receipt(&cmd, false, 3);
    s.receive(raw.as_bytes()).await.unwrap();
    s.receive(raw.as_bytes()).await.unwrap();
    assert_eq!(balance(&s, a).await, (190, 0));
    let restored = service_lots(&s, a).await;
    db.close().await;
    assert_eq!(restored, original);
}

#[tokio::test]
async fn postgres_own_use_keeps_debt_and_owner_checks() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("own-use test requires PostgreSQL");
    let mut s = Services::new(db.pool.clone(), settings());
    s.coin_maturity = true;
    let (a, b, c, other) = (
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    seed(&s, a, c, 100).await;
    seed(&s, b, other, 100).await;
    assert!(matches!(
        s.request_rename_fixture(b, rename(c)).await,
        Err(Error::Denied)
    ));
    oteryn_db::test_support::coin_chargeback_hold(&db.pool, a)
        .await
        .unwrap();
    sqlx::query("DELETE FROM coin_purchase_holds WHERE account_id=$1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut conn = db.pool.acquire().await.unwrap();
    assert_eq!(
        oteryn_wallet::outstanding_debt(&mut conn, a).await.unwrap(),
        10
    );
    drop(conn);
    assert!(matches!(
        s.request_rename_fixture(a, rename(c)).await,
        Err(Error::Denied)
    ));
    assert_eq!(balance(&s, a).await, (100, 0));
    assert_eq!(balance(&s, b).await, (100, 0));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_service_orders")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_own_use_flag_off_keeps_legacy_reserve_and_release() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("own-use test requires PostgreSQL");
    let mut s = Services::new(db.pool.clone(), settings());
    s.coin_maturity = false;
    let (a, c) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&s, a, c, 100).await;
    let cmd = s.request_rename_fixture(a, rename(c)).await.unwrap();
    assert_eq!(balance(&s, a).await, (30, 70));

    s.receive(receipt(&cmd, false, 3).as_bytes()).await.unwrap();
    assert_eq!(balance(&s, a).await, (100, 0));
    let reserve_reason: Option<String> =
        sqlx::query_scalar("SELECT reason FROM wallet_operations WHERE kind='reserve'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(reserve_reason, None);

    let cmd = s.request_rename_fixture(a, rename(c)).await.unwrap();
    s.coin_maturity = true;
    s.receive(receipt(&cmd, false, 3).as_bytes()).await.unwrap();
    assert_eq!(balance(&s, a).await, (100, 0));
    assert_eq!(
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM wallet_lot_allocations),
                    (SELECT count(*) FROM wallet_maturity_receipts)",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        (0, 0)
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_own_use_captures_once_and_refunds_original_payer_under_outgoing_freeze() {
    use oteryn_wallet::{Error as WalletError, Refusal};

    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("own-use test requires PostgreSQL");
    let mut s = Services::new(db.pool.clone(), settings());
    let (a, b, c, other) = (
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    seed(&s, a, c, 100).await;
    seed(&s, b, other, 0).await;
    service_purchase_lot(&s, a, 30, 2, 0).await;
    service_purchase_lot(&s, a, 20, 1, 30).await;
    let original = service_lots(&s, a).await;
    let mut tx = db.pool.begin().await.unwrap();
    oteryn_wallet::freeze_outgoing_in(&mut tx, Uuid::now_v7(), a, b, "review", "test freeze")
        .await
        .unwrap();
    tx.commit().await.unwrap();

    s.coin_maturity = false;
    let request = rename(c);
    assert!(matches!(
        s.request_rename_fixture(a, request.clone()).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(balance(&s, a).await, (150, 0));

    s.coin_maturity = true;
    let cmd = s.request_rename_fixture(a, request.clone()).await.unwrap();
    assert_eq!(s.request_rename_fixture(a, request).await.unwrap(), cmd);
    let (reservation, capture): (Uuid, Uuid) = sqlx::query_as(
        "SELECT reservation_id, settlement_id FROM character_service_orders WHERE operation_id=$1",
    )
    .bind(cmd.operation_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let allocations: Vec<(Option<Uuid>, i64, bool)> = sqlx::query_as(
        "SELECT purchase_id,coins,was_pending FROM wallet_lot_allocations
         WHERE operation_id=$1 ORDER BY position",
    )
    .bind(reservation)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        allocations,
        vec![
            (Some(original[1].0), 20, true),
            (Some(original[0].0), 30, false),
            (None, 20, false)
        ]
    );

    let altered = receipt(&cmd, true, 3).replace("Aldric Vale", "Different Name");
    assert!(s.receive(altered.as_bytes()).await.is_err());
    assert_eq!(balance(&s, a).await, (80, 70));
    let raw = receipt(&cmd, true, 3);
    s.receive(raw.as_bytes()).await.unwrap();
    s.receive(raw.as_bytes()).await.unwrap();
    assert_eq!(balance(&s, a).await, (80, 0));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM wallet_operations WHERE kind='capture' AND reference_id=$1",
        )
        .bind(reservation)
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        1
    );

    let refund = Uuid::now_v7();
    let mut tx = db.pool.begin().await.unwrap();
    assert!(matches!(
        s.wallet()
            .refund_own_use_in(&mut tx, refund, b, capture, 70)
            .await,
        Err(WalletError::Refused(Refusal::ReservationMissing))
    ));
    assert!(matches!(
        s.wallet()
            .refund_own_use_in(&mut tx, refund, a, reservation, 70)
            .await,
        Err(WalletError::Refused(Refusal::ReservationMissing))
    ));
    tx.rollback().await.unwrap();
    assert_eq!(balance(&s, b).await, (0, 0));

    // Disabling new maturity issuance must leave captured service fees refundable.
    let mut tx = db.pool.begin().await.unwrap();
    let rolled_back = s
        .wallet()
        .with_coin_maturity(false)
        .refund_own_use_in(&mut tx, refund, a, capture, 70)
        .await
        .unwrap();
    assert_eq!(
        (
            rolled_back.pending,
            rolled_back.transferable,
            rolled_back.reserved
        ),
        (20, 130, 0)
    );
    tx.rollback().await.unwrap();
    assert_eq!(balance(&s, a).await, (80, 0));

    let mut tx = db.pool.begin().await.unwrap();
    let refunded = s
        .wallet()
        .with_coin_maturity(false)
        .refund_own_use_in(&mut tx, refund, a, capture, 70)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    assert_eq!(
        s.wallet()
            .refund_own_use_in(&mut tx, refund, a, capture, 70)
            .await
            .unwrap(),
        refunded
    );
    tx.commit().await.unwrap();
    assert_eq!(
        (refunded.pending, refunded.transferable, refunded.reserved),
        (20, 130, 0)
    );
    assert_eq!(balance(&s, a).await, (150, 0));
    assert_eq!(service_lots(&s, a).await, original);
    db.close().await;
}

#[tokio::test]
async fn postgres_owner_stale_unknown_flags_and_bad_input_deny() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let b = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 100).await;
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES ($1,$1::text||'@example.invalid','test','active',now(),'en')")
        .bind(b)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(matches!(
        s.request_rename_fixture(b, rename(c)).await,
        Err(Error::Denied)
    ));
    for action in [
        Action::Schedule,
        Action::Cancel {
            deletion_operation_id: Uuid::now_v7(),
        },
    ] {
        let request = super::Request {
            request_id: Uuid::now_v7(),
            character_id: c,
            action,
            accepted_price: None,
        };
        assert!(matches!(s.request(b, request).await, Err(Error::Denied)));
    }
    let mut quote = rename(c);
    quote.accepted_price = Some(69);
    assert!(matches!(
        s.request_rename_fixture(a, quote).await,
        Err(Error::Conflict)
    ));
    let mut req = rename(c);
    req.action = Action::Rename {
        requested_name: "Bad  Name".into(),
    };
    assert!(matches!(
        s.request_rename_fixture(a, req).await,
        Err(Error::BadInput)
    ));
    let before = balance(&s, a).await;
    let orders = "SELECT count(*) FROM character_service_orders";
    let placed: i64 = sqlx::query_scalar(orders)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    for name in ["Stara Kurwa", "Fu Ck", "Admin", "Game Master"] {
        let mut request = rename(c);
        request.action = Action::Rename {
            requested_name: name.into(),
        };
        assert!(
            matches!(
                s.request_rename_fixture(a, request).await,
                Err(Error::NameNotAllowed)
            ),
            "{name}"
        );
    }
    assert_eq!(balance(&s, a).await, before, "a refused name costs nothing");
    let after: i64 = sqlx::query_scalar(orders)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(after, placed);
    let mut off = s.clone();
    off.settings.rename = false;
    assert!(matches!(
        off.request_rename_fixture(a, rename(c)).await,
        Err(Error::Unavailable)
    ));
    sqlx::query("UPDATE character_service_feed SET complete_through=complete_through-31")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(matches!(
        s.request_rename_fixture(a, rename(c)).await,
        Err(Error::Unavailable)
    ));
    sqlx::query("UPDATE character_service_feed SET complete_through=observed_at")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(matches!(
        s.request_rename_fixture(a, rename(c)).await,
        Err(Error::Denied)
    ));
    // The real identity schema also refuses the old fixture's unknown status.
    assert!(
        sqlx::query("UPDATE accounts SET status='locked' WHERE id=$1")
            .bind(a)
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_commands")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    db.close().await;
}
#[tokio::test]
async fn postgres_owner_confirmation_api_issues_rename() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let (a, c) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&s, a, c, 100).await;
    let confirmed = |name: &str, revision| super::OwnerConfirmation {
        name: name.into(),
        revision,
    };
    // Without a confirmation the public request refuses every action.
    assert!(matches!(
        s.request(a, rename(c)).await,
        Err(Error::BadInput)
    ));
    // A stale name or revision is refused like the browser path.
    assert!(
        s.request_with_owner_confirmation(a, rename(c), confirmed("Aldric", 7))
            .await
            .is_err()
    );
    let renamed = s
        .request_with_owner_confirmation(a, rename(c), confirmed("Aldric", 8))
        .await
        .unwrap();
    assert_eq!(renamed.command, "RenameCharacter");
    db.close().await;
}

#[tokio::test]
async fn postgres_owner_confirmation_api_issues_schedule() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let (b, d) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&s, b, d, 100).await;
    let confirmed = |name: &str, revision| super::OwnerConfirmation {
        name: name.into(),
        revision,
    };
    let schedule = |character| super::Request {
        accepted_price: None,
        request_id: Uuid::now_v7(),
        character_id: character,
        action: Action::Schedule,
    };
    assert!(
        s.request_with_owner_confirmation(b, schedule(d), confirmed("Other", 8))
            .await
            .is_err()
    );
    let scheduled = s
        .request_with_owner_confirmation(b, schedule(d), confirmed("Aldric", 8))
        .await
        .unwrap();
    assert_eq!(scheduled.command, "ScheduleCharacterDeletion");
    db.close().await;
}

#[tokio::test]
async fn postgres_schedule_game_deadline_cancel_boundary_and_no_charge() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 100).await;
    let command = s
        .request_confirmed(
            a,
            super::Request {
                accepted_price: Some(70),
                request_id: Uuid::now_v7(),
                character_id: c,
                action: Action::Schedule,
            },
            None,
            Some(DeletionConfirmation {
                name: "Aldric".into(),
                revision: 8,
            }),
        )
        .await
        .unwrap();
    let raw = receipt(&command, true, 3);
    s.receive(raw.as_bytes()).await.unwrap();
    assert_eq!(balance(&s, a).await, (100, 0));
    let at = current(&db.pool).await;
    s.ingest(
        snapshot(
            a,
            c,
            2,
            9,
            "DELETION_PENDING",
            Some((command.operation_id, at - 1, at + 60)),
            at,
        )
        .as_bytes(),
        false,
    )
    .await
    .unwrap();
    let mut draining = s.clone();
    draining.settings.schedule_deletion = false;
    let cancel = draining
        .request_confirmed(
            a,
            super::Request {
                accepted_price: Some(70),
                request_id: Uuid::now_v7(),
                character_id: c,
                action: Action::Cancel {
                    deletion_operation_id: command.operation_id,
                },
            },
            None,
            Some(DeletionConfirmation {
                name: "Aldric".into(),
                revision: 9,
            }),
        )
        .await
        .unwrap();
    let canceled = receipt(&cancel, true, 3);
    let wrong_target = canceled.replace(
        &command.operation_id.to_string(),
        &Uuid::now_v7().to_string(),
    );
    let app = router(draining, identities());
    let path = "/internal/v2/game-auth/character-commands/receipt";
    assert_eq!(
        http(app.clone(), path, &wrong_target, 1).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(http(app, path, &canceled, 1).await.0, StatusCode::OK);
    s.ingest(
        snapshot(
            a,
            c,
            3,
            10,
            "DELETION_PENDING",
            Some((command.operation_id, at - 1, at)),
            at,
        )
        .as_bytes(),
        false,
    )
    .await
    .unwrap();
    assert!(matches!(
        s.request_confirmed(
            a,
            super::Request {
                accepted_price: Some(70),
                request_id: Uuid::now_v7(),
                character_id: c,
                action: Action::Cancel {
                    deletion_operation_id: command.operation_id
                },
            },
            None,
            Some(DeletionConfirmation {
                name: "Aldric".into(),
                revision: 10
            })
        )
        .await,
        Err(Error::Denied)
    ));
    assert!(wire::receipt(raw.replace("1790000100", "1790000000").as_bytes()).is_err());
    db.close().await;
}
fn identities() -> Arc<IdentityMap> {
    Arc::new(
        IdentityMap::new(vec![
            Binding {
                identity: Identity::spki_sha256([1; 32]),
                group: commands::GROUP.into(),
            },
            Binding {
                identity: Identity::spki_sha256([2; 32]),
                group: super::transport::PROJECTION_GROUP.into(),
            },
            Binding {
                identity: Identity::spki_sha256([3; 32]),
                group: crate::restore::GROUP.into(),
            },
        ])
        .unwrap(),
    )
}
async fn http(app: axum::Router, path: &str, body: &str, peer: u8) -> (StatusCode, String) {
    let mut request = HttpRequest::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(
            Identity::spki_sha256([peer; 32]),
        ));
    let r = app.oneshot(request).await.unwrap();
    let status = r.status();
    assert!(r.headers().get("cache-control").is_some());
    let body = String::from_utf8(to_bytes(r.into_body(), 8192).await.unwrap().to_vec()).unwrap();
    (status, body)
}
#[tokio::test]
async fn v2_polling_cannot_exhaust_publication_budget() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
    let peers = Arc::new(
        IdentityMap::new(vec![
            Binding {
                identity: Identity::spki_sha256([1; 32]),
                group: commands::GROUP.into(),
            },
            Binding {
                identity: Identity::spki_sha256([2; 32]),
                group: super::transport::PROJECTION_GROUP.into(),
            },
            Binding {
                identity: Identity::spki_sha256([3; 32]),
                group: commands::GROUP.into(),
            },
        ])
        .unwrap(),
    );
    let app = super::transport::router(Services::new(pool, settings()), peers);
    let pending = "/internal/v2/game-auth/character-commands/pending";
    let receipt = "/internal/v2/game-auth/character-commands/receipt";
    let state = "/internal/v2/game-auth/character-services/state";
    // Invalid JSON objects exercise admission without touching PostgreSQL.
    for _ in 0..120 {
        assert_eq!(
            http(app.clone(), pending, "{}", 1).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        http(app.clone(), pending, "{}", 1).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        http(app.clone(), pending, "{}", 3).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        http(app.clone(), receipt, "{}", 1).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        http(app.clone(), state, "{}", 1).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(http(app, state, "{}", 2).await.0, StatusCode::BAD_REQUEST);
}

fn list(version: u8) -> String {
    format!(
        "{{\"contract_version\":{version},\"operation\":\"ListPendingCharacterCommandsV{version}\",\"source_authority\":\"{COMMAND_AUTHORITY}\",\"after_source_revision\":\"0\",\"after_operation_id\":\"00000000-0000-0000-0000-000000000000\",\"max_entries\":32}}"
    )
}
#[tokio::test]
async fn postgres_v1_v2_isolation_identity_and_receipt_binding() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 100).await;
    let cmd = s.request_rename_fixture(a, rename(c)).await.unwrap();
    let v1 = commands::Commands::new(
        db.pool.clone(),
        commands::Settings {
            enabled: true,
            source_authority: COMMAND_AUTHORITY.into(),
            ..commands::Settings::default()
        },
    );
    let v1_router = commands::router(v1, identities());
    let (_, body) = http(
        v1_router.clone(),
        "/internal/v1/game-auth/character-commands/pending",
        &list(1),
        1,
    )
    .await;
    assert_eq!(body, "{\"contract_version\":1,\"pending\":[]}");
    let read = format!(
        "{{\"contract_version\":1,\"operation\":\"ReadCharacterCommandIntentV1\",\"source_authority\":\"{COMMAND_AUTHORITY}\",\"issuer_authority\":\"{}\",\"command\":\"RenameCharacter\",\"operation_id\":\"{}\"}}",
        commands::ISSUER,
        cmd.operation_id
    );
    assert_eq!(
        http(
            v1_router.clone(),
            "/internal/v1/game-auth/character-commands/read",
            &read,
            1
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        http(
            v1_router,
            "/internal/v1/game-auth/character-commands/receipt",
            &receipt(&cmd, true, 3),
            1
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let app = router(s.clone(), identities());
    let path = "/internal/v2/game-auth/character-commands/pending";
    assert_eq!(
        http(app.clone(), path, &list(2), 2).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http(app.clone(), path, &list(1), 1).await.0,
        StatusCode::BAD_REQUEST
    );
    let (_, body) = http(app.clone(), path, &list(2), 1).await;
    assert!(body.contains(&cmd.operation_id.to_string()));
    let raw = receipt(&cmd, true, 3).replace("\"name\":\"Aldric Vale\"", "\"name\":\"Other Name\"");
    let publish = "/internal/v2/game-auth/character-commands/receipt";
    let valid = receipt(&cmd, true, 3);
    for invalid in [
        raw.clone(),
        valid.replace(&a.to_string(), &Uuid::now_v7().to_string()),
        valid.replace(&c.to_string(), &Uuid::now_v7().to_string()),
        valid.replace(
            "\"character_revision\":\"9\"",
            "\"character_revision\":\"8\"",
        ),
        receipt(&cmd, false, 3).replace(wire::RENAME, wire::SCHEDULE),
    ] {
        assert_eq!(
            http(app.clone(), publish, &invalid, 1).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(balance(&s, a).await, (30, 70));
    let snapshot = snapshot(a, c, 2, 9, "ACTIVE", None, current(&db.pool).await);
    assert_eq!(
        http(
            app.clone(),
            "/internal/v2/game-auth/character-services/state",
            &snapshot,
            1
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http(
            app.clone(),
            "/internal/v2/game-auth/character-services/state",
            &snapshot,
            2
        )
        .await
        .0,
        StatusCode::OK
    );
    // Drain existing work even after new submissions have stopped.
    let mut drain = s.clone();
    drain.settings.enabled = false;
    drain
        .receive(receipt(&cmd, true, 3).as_bytes())
        .await
        .unwrap();
    assert_eq!(balance(&s, a).await, (30, 0));
    assert_eq!(
        http(app.clone(), publish, &valid, 1).await.0,
        StatusCode::OK
    );
    assert_eq!(http(app, publish, &raw, 1).await.0, StatusCode::CONFLICT);
    db.close().await;
}
#[tokio::test]
async fn postgres_projection_conflict_epoch_invalidation_and_removal_deny() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 100).await;
    let raw: String = sqlx::query_scalar("SELECT snapshot_json FROM character_service_states")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(s.ingest(raw.as_bytes(), false).await.unwrap(), "accepted");
    assert!(matches!(
        s.ingest(raw.replace("Aldric", "Other").as_bytes(), false)
            .await,
        Err(Error::Conflict)
    ));
    assert!(s.request_rename_fixture(a, rename(c)).await.is_err());
    let at = current(&db.pool).await;
    s.ingest(
        snapshot(a, c, 2, 9, "REMOVED_FROM_ACCOUNT", None, at).as_bytes(),
        false,
    )
    .await
    .unwrap();
    assert!(matches!(
        s.request_rename_fixture(a, rename(c)).await,
        Err(Error::Denied)
    ));
    let newer = snapshot(a, c, 3, 10, "ACTIVE", None, at)
        .replace("\"projection_epoch\":\"1\"", "\"projection_epoch\":\"2\"");
    s.ingest(newer.as_bytes(), false).await.unwrap();
    assert!(s.request_rename_fixture(a, rename(c)).await.is_err());
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT highest_epoch FROM account_character_feed")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        "2"
    );
    assert!(
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT watermark_epoch FROM account_character_feed"
        )
        .fetch_one(&db.pool)
        .await
        .unwrap()
        .is_none()
    );
    db.close().await;
}
// Model an already-issued replacement from the issuer that preceded the
// restore fence. Receipts for these orders still enter through the real router.
async fn historical_rename_replacement(
    db: &Database,
    account: Uuid,
    request: Request,
    credit: Uuid,
) -> commands::CommandStatus {
    let binding = format!("{}:0", action_json(&request.action).unwrap());
    let mut tx = db.pool.begin().await.unwrap();
    let command = wire::enqueue_in(
        &mut tx,
        Uuid::now_v7(),
        &format!("character-service:{}", request.request_id),
        &Intent {
            character_id: request.character_id,
            account_id: account,
            expected_character_revision: 8,
            action: request.action,
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO character_service_orders
         (operation_id,account_id,character_id,request_id,action_json,settlement_id,
          financial_state,credit_from,intent_digest)
         VALUES($1,$2,$3,$4,$5,$6,'FREE',$7,$8)",
    )
    .bind(command.operation_id)
    .bind(account)
    .bind(request.character_id)
    .bind(request.request_id)
    .bind(binding)
    .bind(Uuid::now_v7())
    .bind(credit)
    .bind(Sha256::digest(command.intent_json.as_bytes()).to_vec())
    .execute(&mut *tx)
    .await
    .unwrap();
    let claimed = sqlx::query(
        "UPDATE character_service_orders SET credit_used_by=$2
         WHERE operation_id=$1 AND financial_state='RECOVERY_REQUIRED' AND credit_used_by IS NULL",
    )
    .bind(credit)
    .bind(command.operation_id)
    .execute(&mut *tx)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(claimed, 1);
    tx.commit().await.unwrap();
    command
}

#[tokio::test]
async fn postgres_restore_reopens_and_grants_lost_rename_for_free() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 100).await;
    let cmd = s.request_rename_fixture(a, rename(c)).await.unwrap();
    s.receive(receipt(&cmd, true, 3).as_bytes()).await.unwrap();
    assert_eq!(balance(&s, a).await, (30, 0));
    let restore = crate::restore::Restore::new(
        db.pool.clone(),
        crate::restore::Settings {
            enabled: true,
            source_authority: COMMAND_AUTHORITY.into(),
            exchange_available: true,
            ..crate::restore::Settings::default()
        },
    );
    let event = Uuid::now_v7();
    // Exact existing restore wire; this reopens the same immutable service operation.
    let raw = include_str!("../restore/fixtures/notice.json");
    let v = wire::decode_value(raw.as_bytes(), 512).unwrap();
    let original = wire::string(&v, "restore_event_id").unwrap();
    let notice = raw
        .replace(original, &event.to_string())
        .replace("oteryn-game-eu1", COMMAND_AUTHORITY);
    restore.notice(notice.as_bytes()).await.unwrap();
    let new_generation =
        wire::number(wire::string(&v, "new_recovery_generation").unwrap(), false).unwrap();
    s.receive(receipt(&cmd, false, new_generation).as_bytes())
        .await
        .unwrap();
    assert_eq!(balance(&s, a).await, (30, 0));
    let state: String = sqlx::query_scalar(
        "SELECT financial_state FROM character_service_orders WHERE operation_id=$1",
    )
    .bind(cmd.operation_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(state, "RECOVERY_REQUIRED");
    assert!(s.request_rename_fixture(a, rename(c)).await.is_err());
    restore.notice(notice.as_bytes()).await.unwrap();
    // Simulate the independently acknowledged post-restore LCFA/service resync.
    sqlx::query("UPDATE character_service_feed SET updated_at=clock_timestamp()")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE account_character_feed SET updated_at=clock_timestamp()")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut request = rename(c);
    request.accepted_price = Some(0);
    // GAME-CHAR-RENAME-V1 lines 47 and 70 keep fresh issuance fenced
    // until both peers qualify freshness, even with acknowledged feeds and credit.
    assert!(matches!(
        s.request_rename_fixture(a, request.clone()).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        sqlx::query_as::<_, (String, Option<Uuid>, i64)>(
            "SELECT financial_state,credit_used_by,(SELECT count(*) FROM character_service_orders)
             FROM character_service_orders WHERE operation_id=$1",
        )
        .bind(cmd.operation_id)
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        ("RECOVERY_REQUIRED".into(), None, 1)
    );
    assert_eq!(balance(&s, a).await, (30, 0));

    let free = historical_rename_replacement(&db, a, request, cmd.operation_id).await;
    // Rejection returns A's credit, but a later restore can reopen B.
    s.receive(receipt(&free, false, new_generation).as_bytes())
        .await
        .unwrap();
    let mut competing_request = rename(c);
    competing_request.accepted_price = Some(0);
    let competing =
        historical_rename_replacement(&db, a, competing_request, cmd.operation_id).await;
    let second_notice = notice
        .replace(&event.to_string(), &Uuid::now_v7().to_string())
        .replace(
            "\"restored_generation\":\"3\"",
            "\"restored_generation\":\"4\"",
        )
        .replace(
            "\"new_recovery_generation\":\"4\"",
            "\"new_recovery_generation\":\"5\"",
        );
    restore.notice(second_notice.as_bytes()).await.unwrap();
    s.receive(receipt(&cmd, false, 5).as_bytes()).await.unwrap();
    // B cannot steal the credit now claimed by a different replacement.
    let app = router(s.clone(), identities());
    let path = "/internal/v2/game-auth/character-commands/receipt";
    let replacement = receipt(&free, true, 5);
    assert_eq!(
        http(app.clone(), path, &replacement, 1).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let saved: Option<String> =
        sqlx::query_scalar("SELECT receipt_json FROM character_commands WHERE id=$1")
            .bind(free.operation_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(saved.is_none());
    s.receive(receipt(&competing, false, 5).as_bytes())
        .await
        .unwrap();
    // An unused credit is still invalid if its originating rename recovered.
    sqlx::query(
        "UPDATE character_service_orders SET financial_state='SETTLED' WHERE operation_id=$1",
    )
    .bind(cmd.operation_id)
    .execute(&db.pool)
    .await
    .unwrap();
    assert!(matches!(
        s.receive(receipt(&free, true, 5).as_bytes()).await,
        Err(Error::Conflict)
    ));
    sqlx::query("UPDATE character_service_orders SET financial_state='RECOVERY_REQUIRED' WHERE operation_id=$1")
        .bind(cmd.operation_id).execute(&db.pool).await.unwrap();
    for _ in 0..2 {
        assert_eq!(
            http(app.clone(), path, &replacement, 1).await.0,
            StatusCode::OK
        );
    }
    assert!(
        restore
            .notice(second_notice.as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );
    let used: Option<Uuid> = sqlx::query_scalar(
        "SELECT credit_used_by FROM character_service_orders WHERE operation_id=$1",
    )
    .bind(cmd.operation_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(used, Some(free.operation_id));
    // Acknowledge and resync to isolate the rename freshness fence.
    sqlx::query("UPDATE character_service_feed SET updated_at=clock_timestamp()")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE account_character_feed SET updated_at=clock_timestamp()")
        .execute(&db.pool)
        .await
        .unwrap();
    s.ingest(
        snapshot(a, c, 2, 9, "ACTIVE", None, current(&db.pool).await).as_bytes(),
        false,
    )
    .await
    .unwrap();
    let mut another = rename(c);
    another.accepted_price = Some(0);
    for request in [another, rename(c)] {
        assert!(matches!(
            s.request_rename_fixture(a, request).await,
            Err(Error::Unavailable)
        ));
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_service_orders")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        3
    );
    assert_eq!(balance(&s, a).await, (30, 0));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_reservations")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        1
    );
    db.close().await;
    eprintln!(
        "postgres_restore_reopens_and_grants_lost_rename_for_free duration={:?}",
        started.elapsed()
    );
}
#[tokio::test]
async fn postgres_browser_owner_forms_csrf_recent_auth_and_actor_to_receipt() {
    const TEST: &str =
        "services::tests::postgres_browser_owner_forms_csrf_recent_auth_and_actor_to_receipt";
    if std::env::var_os("PORTAL_TEST_PAID_RENAME_CHILD").is_none() {
        if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env("PORTAL_TEST_PAID_RENAME_CHILD", "1")
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_MFA_KEY", "c".repeat(64))
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
            .env("OTERYN_CHARACTER_SERVICES_ENABLED", "true")
            .env("OTERYN_CHARACTER_SERVICES_RENAME_ENABLED", "true")
            .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
            .env("OTERYN_ACCOUNT_OVERVIEW_ENABLED", "true")
            .env("OTERYN_LCFA_ENABLED", "true")
            .env("OTERYN_LCFA_SOURCE_AUTHORITY", "lcfa")
            .env("OTERYN_CHARACTER_SERVICES_PROJECTION_ENABLED", "true")
            .env("OTERYN_CHARACTER_SERVICES_EXCHANGE_ENABLED", "true")
            .env("OTERYN_WALLET_ENABLED", "true")
            .env(
                "OTERYN_CHARACTER_SERVICES_COMMAND_AUTHORITY",
                COMMAND_AUTHORITY,
            )
            .env(
                "OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY",
                PROJECTION_AUTHORITY,
            )
            .env("OTERYN_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS", "0")
            .env("OTERYN_CHARACTER_RENAME_PRODUCT_ID", "character.rename")
            .env("OTERYN_CHARACTER_RENAME_PRODUCT_VERSION", "1")
            .env("OTERYN_CHARACTER_RENAME_PRICE", "70")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    use axum::{
        Extension, Form, Router, extract::State, http::HeaderMap, middleware, routing::get,
    };
    use oteryn_web::session::{BrowserSession, SessionLayer};
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let other = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 100).await;
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES ($1,$1::text||'@example.invalid','test','active',now(),'en')")
        .bind(other)
        .execute(&db.pool)
        .await
        .unwrap();
    let token = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until,authorization_generation) VALUES ($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day',now()+interval '5 minutes',1)").bind(Sha256::digest(token.as_bytes()).to_vec()).bind(a).bind(&csrf).execute(&db.pool).await.unwrap();
    let character = c.to_string();
    let get_character = character.clone();
    let post_character = character.clone();
    let app = Router::new()
        .route(
            "/services",
            get(
                move |State(s): State<Services>, Extension(session): Extension<BrowserSession>| {
                    let c = get_character.clone();
                    async move {
                        super::browser::show_with(
                            &s,
                            session.account_id().await,
                            &c,
                            "en",
                            session.csrf_token().await.unwrap_or_default(),
                            true,
                        )
                        .await
                    }
                },
            )
            .post(
                move |State(s): State<Services>,
                      Extension(session): Extension<BrowserSession>,
                      headers: HeaderMap,
                      Form(fields): Form<Vec<(String, String)>>| {
                    let c = post_character.clone();
                    async move {
                        let actor = session.account_id().await;
                        let recent = super::browser::recent(&s.pool, actor, &headers).await;
                        super::browser::submit_with(&s, actor, &c, "en", recent, fields).await
                    }
                },
            ),
        )
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(db.pool.clone()),
            oteryn_web::session::middleware,
        ))
        .with_state(s.clone());
    let request = HttpRequest::get("/services")
        .header("cookie", format!("__Host-oteryn_session={token}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let html = String::from_utf8(
        to_bytes(response.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains(&csrf));
    assert!(html.contains("Change sex"));
    assert!(html.contains("Transfer world"));
    let fields = |csrf: &str| {
        format!(
            "_csrf={csrf}&request_id={}&action=rename&requested_name=Aldric+Vale&confirmed_name=Aldric&confirmed_revision=8&confirm=yes&accepted_price=70",
            Uuid::now_v7()
        )
    };
    let post = |body: String| {
        HttpRequest::post("/services")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", format!("__Host-oteryn_session={token}"))
            .body(Body::from(body))
            .unwrap()
    };
    assert_eq!(
        app.clone()
            .oneshot(post(fields(&"0".repeat(64))))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE web_sessions SET sudo_until=NULL")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        app.clone()
            .oneshot(post(fields(&csrf)))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '5 minutes',account_id=$1")
        .bind(other)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        app.clone()
            .oneshot(post(fields(&csrf)))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE web_sessions SET account_id=$1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        app.clone()
            .oneshot(post(fields(&csrf).replace("Aldric+Vale", "Bad++Name")))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let public_app = oteryn_web::router(
        oteryn_web::AppState {
            db: db.pool.clone(),
        },
        "static",
    );
    let public_get = |uri: &str| {
        HttpRequest::get(uri)
            .header("accept-language", "en")
            .header("cookie", format!("__Host-oteryn_session={token}"))
            .body(Body::empty())
            .unwrap()
    };
    let service_path = format!("/en/account/characters/{c}/services");
    let operator_path = "/en/admin/character-services";
    let overview = public_app
        .clone()
        .oneshot(public_get("/account"))
        .await
        .unwrap();
    assert_eq!(overview.status(), StatusCode::OK);
    let html = to_bytes(overview.into_body(), 65536).await.unwrap();
    assert!(String::from_utf8_lossy(&html).contains(&format!("href=\"{service_path}\"")));
    assert_eq!(
        public_app
            .clone()
            .oneshot(public_get(operator_path))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let refused = public_app
        .clone()
        .oneshot(public_get("/en/account/characters/bad-id/services"))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(refused.into_body(), 1 << 20).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains(&browser::text("en", "bad-input")));
    let public_post = |csrf: &str| {
        HttpRequest::post(format!("/en/account/characters/{c}/services"))
            .header("origin", "https://portal.example.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", format!("__Host-oteryn_session={token}"))
            .body(Body::from(fields(csrf)))
            .unwrap()
    };
    let disabled = Services::new(db.pool.clone(), Settings::default());
    assert_eq!(
        browser::show_with(
            &disabled,
            Some(a),
            &c.to_string(),
            "en",
            csrf.to_owned(),
            false
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        public_app
            .clone()
            .oneshot(public_post(&"0".repeat(64)))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        public_app
            .clone()
            .oneshot(public_post(&csrf))
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_no_service_issuance(&s, a).await;
    let history_only = public_app
        .clone()
        .oneshot(public_get(&service_path))
        .await
        .unwrap();
    assert_eq!(history_only.status(), StatusCode::OK);
    let html = to_bytes(history_only.into_body(), 65536).await.unwrap();
    assert!(!String::from_utf8_lossy(&html).contains("name=\"accepted_price\""));
    oteryn_web::configure_character_services_exchange(Some(COMMAND_AUTHORITY.into()));
    let qualified = public_app
        .clone()
        .oneshot(public_get(&service_path))
        .await
        .unwrap();
    assert_eq!(qualified.status(), StatusCode::OK);
    let html = to_bytes(qualified.into_body(), 65536).await.unwrap();
    assert!(String::from_utf8_lossy(&html).contains("name=\"accepted_price\""));
    let qualified_overview = public_app
        .clone()
        .oneshot(public_get("/account"))
        .await
        .unwrap();
    let html = to_bytes(qualified_overview.into_body(), 65536)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&html).contains(&format!("href=\"{service_path}#rename\"")));
    let no_sudo = browser::show_with(&s, Some(a), &c.to_string(), "en", csrf.clone(), false).await;
    assert_eq!(no_sudo.status(), StatusCode::OK);
    let html = to_bytes(no_sudo.into_body(), 65536).await.unwrap();
    assert!(!String::from_utf8_lossy(&html).contains("name=\"accepted_price\""));
    oteryn_db::test_support::coin_chargeback_hold(&db.pool, a)
        .await
        .unwrap();
    assert_eq!(
        public_app
            .clone()
            .oneshot(public_post(&csrf))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(post(fields(&csrf)))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("DELETE FROM coin_purchase_holds WHERE account_id=$1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        public_app
            .clone()
            .oneshot(public_post(&csrf))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(post(fields(&csrf)))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    // The credit pays the debt before making the account whole for the original purchase.
    let mut tx = db.pool.begin().await.unwrap();
    let credit = Uuid::now_v7();
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(a)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'top_up',$2,10)",
    )
    .bind(credit)
    .bind(a)
    .execute(&mut *tx)
    .await
    .unwrap();
    oteryn_wallet::credit_in(&mut tx, credit, a, 10)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        public_app
            .clone()
            .oneshot(public_post(&csrf))
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(balance(&s, a).await, (30, 70));
    let cmd = commands::Commands::new(db.pool.clone(), commands::Settings::default())
        .status(
            sqlx::query_scalar("SELECT id FROM character_commands")
                .fetch_one(&db.pool)
                .await
                .unwrap(),
        )
        .await
        .unwrap();
    for (committed, labels) in [
        (
            false,
            [
                ("en", "Pending game confirmation"),
                ("pl", "Oczekuje na potwierdzenie gry"),
            ],
        ),
        (
            true,
            [
                ("en", "Confirmed by the game"),
                ("pl", "Potwierdzone przez grę"),
            ],
        ),
    ] {
        if committed {
            s.receive(receipt(&cmd, true, 3).as_bytes()).await.unwrap();
        }
        for (lang, label) in labels {
            let response =
                super::browser::show_with(&s, Some(a), &character, lang, csrf.clone(), false).await;
            assert_eq!(response.status(), StatusCode::OK, "{lang}");
            let html = to_bytes(response.into_body(), 65_536).await.unwrap();
            let html = std::str::from_utf8(&html).unwrap();
            assert!(
                html.contains(&format!("{}: {label}", cmd.operation_id)),
                "{lang}"
            );
        }
    }
    assert_eq!(balance(&s, a).await, (30, 0));
    let page = public_app
        .clone()
        .oneshot(public_get(&service_path))
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let html = to_bytes(page.into_body(), 65536).await.unwrap();
    let html = String::from_utf8_lossy(&html);
    assert!(html.contains("Awaiting updated game state"));
    assert!(html.contains("<span>Confirmed by the game</span> · Aldric Vale"));
    assert!(html.contains("Reserved coins charged · 70 coins"));
    assert!(!html.contains("name=\"requested_name\""));

    s.ingest(
        snapshot(a, c, 2, 9, "ACTIVE", None, current(&db.pool).await).as_bytes(),
        false,
    )
    .await
    .unwrap();
    let eligible = public_app
        .clone()
        .oneshot(public_get(&service_path))
        .await
        .unwrap();
    let eligible = to_bytes(eligible.into_body(), 65536).await.unwrap();
    assert!(String::from_utf8_lossy(&eligible).contains("name=\"requested_name\""));

    // An email-change hold stops new submissions while the verified owner can
    // still open the link from the roster and read the existing order.
    sqlx::query(
        "UPDATE accounts SET email_change_blocked_until=now()+interval '1 hour' WHERE id=$1",
    )
    .bind(a)
    .execute(&db.pool)
    .await
    .unwrap();
    let overview = public_app
        .clone()
        .oneshot(public_get("/account"))
        .await
        .unwrap();
    let overview = to_bytes(overview.into_body(), 65536).await.unwrap();
    assert!(String::from_utf8_lossy(&overview).contains(&service_path));
    let held = public_app
        .clone()
        .oneshot(public_get(&service_path))
        .await
        .unwrap();
    assert_eq!(held.status(), StatusCode::OK);
    let held = to_bytes(held.into_body(), 65536).await.unwrap();
    let held = String::from_utf8_lossy(&held);
    assert!(held.contains("Reserved coins charged · 70 coins"));
    assert!(!held.contains("<form"));
    assert_eq!(
        public_app
            .clone()
            .oneshot(public_post(&csrf))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE accounts SET email_change_blocked_until=DEFAULT WHERE id=$1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(balance(&s, a).await, (30, 0));

    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        public_app
            .clone()
            .oneshot(public_get(operator_path))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let grant = "d".repeat(64);
    let generation: Uuid = sqlx::query_scalar(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true) RETURNING generation",
    )
    .bind(a)
    .bind(vec![0u8; 32])
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) VALUES($1,$2,$3,$4,'grant',now()+interval '1 hour')")
        .bind(oteryn_identity::mfa::digest(&grant))
        .bind(a)
        .bind(generation)
        .bind(oteryn_identity::mfa::digest("test"))
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE web_sessions SET data=jsonb_build_object('mfa_grant',$1::text) WHERE id_hash=$2",
    )
    .bind(grant)
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        public_app
            .oneshot(public_get(operator_path))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    db.close().await;
}
#[tokio::test]
async fn postgres_service_and_ownership_transfer_cannot_queue_together() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    struct Accounts;
    impl commands::AccountStateReader for Accounts {
        async fn state(&self, _: Uuid) -> commands::AccountState {
            commands::AccountState::Eligible
        }
    }
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 100).await;
    let v1 = commands::Commands::new(
        db.pool.clone(),
        commands::Settings {
            enabled: true,
            transfer_enabled: true,
            source_authority: COMMAND_AUTHORITY.into(),
            ..commands::Settings::default()
        },
    );
    let service = s.request_rename_fixture(a, rename(c));
    let transfer = v1.enqueue(
        &Accounts,
        Uuid::now_v7(),
        "listing-step",
        commands::Intent::Transfer {
            character_id: c,
            from_account_id: a,
            to_account_id: Uuid::now_v7(),
            purpose: commands::TransferPurpose::ListingEscrow,
        },
    );
    let (service, transfer) = tokio::join!(service, transfer);
    assert_eq!(
        usize::from(service.is_ok()) + usize::from(transfer.is_ok()),
        1
    );
    assert!(matches!(
        (&service, &transfer),
        (Ok(_), Err(Error::Conflict)) | (Err(Error::Conflict), Ok(_))
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_commands")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        balance(&s, a).await,
        if service.is_ok() { (30, 70) } else { (100, 0) }
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_v2_oversize_all_routes_empty_bad_request() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    for (path, peer, limit) in [
        ("/internal/v2/game-auth/character-commands/pending", 1, 512),
        ("/internal/v2/game-auth/character-commands/read", 1, 512),
        ("/internal/v2/game-auth/character-commands/receipt", 1, 1024),
        ("/internal/v2/game-auth/character-services/state", 2, 2048),
        (
            "/internal/v2/game-auth/character-services/watermark",
            2,
            512,
        ),
    ] {
        for declared in [false, true] {
            let app = router(Services::new(db.pool.clone(), settings()), identities());
            let mut builder = HttpRequest::post(path).header("content-type", "application/json");
            if declared {
                builder = builder.header("content-length", limit + 1);
            }
            let mut request = builder
                .body(Body::from(if declared {
                    "{}".to_owned()
                } else {
                    " ".repeat(limit + 1)
                }))
                .unwrap();
            request
                .extensions_mut()
                .insert(VerifiedClient::from_verified_tls13_http11(
                    Identity::spki_sha256([peer; 32]),
                ));
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{path} declared={declared}"
            );
            assert_eq!(response.headers()["cache-control"], "no-store, private");
            assert!(
                to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }
    db.close().await;
    eprintln!(
        "postgres_v2_oversize_all_routes_empty_bad_request duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_replay_after_terminal_deleted_projection() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 200).await;
    let request = rename(c);
    let command = s.request_rename_fixture(a, request.clone()).await.unwrap();
    s.receive(receipt(&command, true, 3).as_bytes())
        .await
        .unwrap();
    let expected = s.request_rename_fixture(a, request.clone()).await.unwrap();
    s.ingest(
        snapshot(
            a,
            c,
            2,
            10,
            "DELETED",
            Some((Uuid::now_v7(), 1790000000, 1790000100)),
            current(&s.pool).await,
        )
        .as_bytes(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        s.request_rename_fixture(a, request).await.unwrap(),
        expected
    );
    db.close().await;
    eprintln!(
        "postgres_replay_after_terminal_deleted_projection duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn bzb_rate_refusal_precedes_malformed_and_oversized_bodies() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    let app = router(Services::new(pool, settings()), identities());
    let path = "/internal/v2/game-auth/character-commands/pending";
    for _ in 0..120 {
        assert_eq!(
            http(app.clone(), path, "{", 1).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    for body in ["{".to_owned(), "x".repeat(4096)] {
        assert_eq!(
            http(app.clone(), path, &body, 1).await.0,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}

#[tokio::test]
async fn audit_a210_postgres_suspended_rename_receipts_settle_once() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    for committed in [true, false] {
        let account = Uuid::now_v7();
        let character = Uuid::now_v7();
        seed(&s, account, character, 200).await;
        let cmd = s
            .request_rename_fixture(account, rename(character))
            .await
            .unwrap();
        sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
            .bind(account)
            .execute(&db.pool)
            .await
            .unwrap();
        let raw = receipt(&cmd, committed, 3);
        let app = router(s.clone(), identities());
        for _ in 0..2 {
            assert_eq!(
                http(
                    app.clone(),
                    "/internal/v2/game-auth/character-commands/receipt",
                    &raw,
                    1
                )
                .await
                .0,
                StatusCode::OK
            );
        }
        let saved: String = sqlx::query_scalar(
            "SELECT receipt_json FROM character_commands WHERE id=$1 AND state='TERMINAL'",
        )
        .bind(cmd.operation_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(saved, raw);
        let totals: (i64,i64) = sqlx::query_as("SELECT COALESCE(sum(available_delta),0)::bigint,COALESCE(sum(reserved_delta),0)::bigint FROM wallet_entries WHERE account_id=$1").bind(account).fetch_one(&db.pool).await.unwrap();
        assert_eq!(totals, (if committed { 130 } else { 200 }, 0));
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM wallet_operations WHERE account_id=$1 AND kind IN ('capture','release')").bind(account).fetch_one(&db.pool).await.unwrap();
        assert_eq!(count, 1);
    }
    db.close().await;
    eprintln!(
        "audit_a210_postgres_suspended_rename_receipts_settle_once duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn l6_04_rejected_paid_rename_releases_suspended_holder_once() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    let service = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&service, account, character, 200).await;
    let command = service
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    assert_eq!(balance(&service, account).await, (130, 70));
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    let rejected = receipt(&command, false, 3);
    service.receive(rejected.as_bytes()).await.unwrap();
    service.receive(rejected.as_bytes()).await.unwrap();
    let total: (i64,i64) = sqlx::query_as("SELECT sum(available_delta)::bigint,sum(reserved_delta)::bigint FROM wallet_entries WHERE account_id=$1").bind(account).fetch_one(&db.pool).await.unwrap();
    assert_eq!(total, (200, 0));
    let releases: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wallet_operations WHERE account_id=$1 AND kind='release'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(releases, 1);
    db.close().await;
    eprintln!(
        "PG l6_04_rejected_paid_rename_releases_suspended_holder_once {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn lock_order_service_receipt_prepares_account_and_publication_before_command() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let mut inversions = Vec::new();
    for account_wait in [true, false] {
        let db = Database::open()
            .await
            .expect("PostgreSQL required for receipt lock-order regression");
        let service = Services::new(db.pool.clone(), settings());
        let account = Uuid::now_v7();
        let character = Uuid::now_v7();
        seed(&service, account, character, 100).await;
        let command = service
            .request_rename_fixture(account, rename(character))
            .await
            .unwrap();
        let raw = receipt(&command, true, 3);
        let mut writer = db.pool.begin().await.unwrap();
        let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *writer)
            .await
            .unwrap();
        if account_wait {
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(account)
                .execute(&mut *writer)
                .await
                .unwrap();
        } else {
            sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
                .execute(&mut *writer)
                .await
                .unwrap();
        }
        let incoming = tokio::spawn(async move { service.receive(raw.as_bytes()).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock')")
                    .bind(blocker).fetch_one(&db.pool).await.unwrap();
                if waiting { break; }
                tokio::task::yield_now().await;
            }
        }).await.expect("receipt did not reach the observable account/publication wait within 2 seconds");
        sqlx::query("SET LOCAL lock_timeout='250ms'")
            .execute(&mut *writer)
            .await
            .unwrap();
        let command_lock = sqlx::query("SELECT id FROM character_commands WHERE id=$1 FOR UPDATE")
            .bind(command.operation_id)
            .execute(&mut *writer)
            .await;
        writer.rollback().await.unwrap();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(4), incoming)
            .await
            .expect("receipt did not finish after releasing blocker")
            .unwrap();
        if command_lock.is_err() {
            inversions.push((account_wait, format!("{command_lock:?}")));
        }
        db.close().await;
        outcome.unwrap();
    }
    assert!(
        inversions.is_empty(),
        "receipt retained command before earlier locks: {inversions:?}"
    );
}

#[tokio::test]
async fn lock_order_service_issuance_waits_for_publication_before_recovery_credit() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PostgreSQL required for recovery-credit regression");
    let service = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&service, account, character, 100).await;
    let original = service
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    service
        .receive(receipt(&original, true, 3).as_bytes())
        .await
        .unwrap();
    let restore = crate::restore::Restore::new(
        db.pool.clone(),
        crate::restore::Settings {
            enabled: true,
            source_authority: COMMAND_AUTHORITY.into(),
            exchange_available: true,
            ..crate::restore::Settings::default()
        },
    );
    let raw = include_str!("../restore/fixtures/notice.json");
    let value = wire::decode_value(raw.as_bytes(), 512).unwrap();
    let event = Uuid::now_v7();
    let notice = raw
        .replace(
            wire::string(&value, "restore_event_id").unwrap(),
            &event.to_string(),
        )
        .replace("oteryn-game-eu1", COMMAND_AUTHORITY);
    restore.notice(notice.as_bytes()).await.unwrap();
    let generation = wire::number(
        wire::string(&value, "new_recovery_generation").unwrap(),
        false,
    )
    .unwrap();
    service
        .receive(receipt(&original, false, generation).as_bytes())
        .await
        .unwrap();
    restore.notice(notice.as_bytes()).await.unwrap();
    sqlx::query("UPDATE character_service_feed SET updated_at=clock_timestamp()")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE account_character_feed SET updated_at=clock_timestamp()")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut writer = db.pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
        .execute(&mut *writer)
        .await
        .unwrap();
    let mut request = rename(character);
    request.accepted_price = Some(0);
    let issuance =
        tokio::spawn(async move { service.request_rename_fixture(account, request).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock')")
                .bind(blocker).fetch_one(&db.pool).await.unwrap();
            if waiting { break; }
            tokio::task::yield_now().await;
        }
    }).await.expect("issuance did not reach observable publication wait within 2 seconds");
    sqlx::query("SET LOCAL lock_timeout='250ms'")
        .execute(&mut *writer)
        .await
        .unwrap();
    let credit_lock = sqlx::query(
        "SELECT operation_id FROM character_service_orders WHERE operation_id=$1 FOR UPDATE",
    )
    .bind(original.operation_id)
    .execute(&mut *writer)
    .await;
    writer.rollback().await.unwrap();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(4), issuance)
        .await
        .expect("issuance did not finish after publication blocker released")
        .unwrap();
    assert!(
        credit_lock.is_ok(),
        "issuance retained recovery credit while waiting for publication: {credit_lock:?}"
    );
    // GAME-CHAR-RENAME-V1 lines 47 and 70 keep issuance fenced after
    // publication resumes. The original recovery credit remains unclaimed.
    assert!(matches!(outcome, Err(Error::Unavailable)));
    assert_eq!(
        sqlx::query_as::<_, (String, Option<Uuid>, i64)>(
            "SELECT financial_state,credit_used_by,(SELECT count(*) FROM character_service_orders)
             FROM character_service_orders WHERE operation_id=$1",
        )
        .bind(original.operation_id)
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        ("RECOVERY_REQUIRED".into(), None, 1)
    );
    db.close().await;
}

#[tokio::test]
async fn r7_committed_transfer_denies_seller() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let raw = include_str!("../commands/fixtures/transfer-receipt.json");
    let receipt: serde_json::Value = serde_json::from_str(raw).unwrap();
    let id = |field: &str| Uuid::parse_str(receipt[field].as_str().unwrap()).unwrap();
    let a = id("from_account_id");
    let c = id("character_id");
    seed(&s, a, c, 100).await;
    assert!(s.has_owner_view(a, c).await);
    assert!(!s.has_owner_view(Uuid::now_v7(), c).await);
    sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json,receipt_json,state) VALUES($1,$2,'transfer','TransferCharacterOwnership',$3,$4,'{}',$5,$6,'TERMINAL')").bind(id("operation_id")).bind(Uuid::now_v7()).bind(a).bind(id("to_account_id")).bind(include_str!("../commands/fixtures/transfer-intent.json")).bind(raw).execute(&db.pool).await.unwrap();
    assert!(!s.has_owner_view(a, c).await);
    assert!(
        matches!(
            s.request_rename_fixture(a, rename(c)).await,
            Err(Error::Unavailable | Error::Denied)
        ),
        "seller service accepted after transfer"
    );
    sqlx::query(
        "UPDATE account_character_snapshots SET projection_revision=$2 WHERE account_id=$1",
    )
    .bind(a)
    .bind(receipt["from_projection_revision"].as_str().unwrap())
    .execute(&db.pool)
    .await
    .unwrap();
    // Isolate the revision fence: at equality the association in LCFA decides.
    let mut tx = db.pool.begin().await.unwrap();
    assert!(
        s.owner_state(&mut tx, a, c).await.is_ok(),
        "receipt overrode the association at the same projection revision"
    );
    sqlx::query("DELETE FROM account_characters WHERE account_id=$1 AND character_id=$2")
        .bind(a)
        .bind(c)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(matches!(
        s.owner_state(&mut tx, a, c).await,
        Err(Error::Unavailable)
    ));
    tx.rollback().await.unwrap();
    db.close().await;
}

#[tokio::test]
async fn refusal_pages_keep_the_specific_text() {
    type Case = (fn() -> Error, StatusCode, &'static str);
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable").unwrap();
    let shell = oteryn_web::chrome::Shell {
        registry: Default::default(),
        sessions: oteryn_web::session::SessionLayer::new(pool),
    };
    let cases: [Case; 5] = [
        (|| Error::BadInput, StatusCode::BAD_REQUEST, "bad-input"),
        (
            || Error::NameNotAllowed,
            StatusCode::UNPROCESSABLE_ENTITY,
            "name-not-allowed",
        ),
        (|| Error::Denied, StatusCode::FORBIDDEN, "denied"),
        (|| Error::Unauthorized, StatusCode::UNAUTHORIZED, "denied"),
        (|| Error::Conflict, StatusCode::CONFLICT, "conflict"),
    ];
    for lang in ["pl", "en"] {
        for (refusal, status, key) in cases {
            let app = axum::Router::new()
                .route(
                    "/{lang}/refusal",
                    axum::routing::get(move || async move { browser::error(lang, refusal()) }),
                )
                .layer(axum::middleware::from_fn_with_state(
                    shell.clone(),
                    oteryn_web::chrome::middleware,
                ));
            let request = HttpRequest::get(format!("/{lang}/refusal"))
                .header("accept", "text/html")
                .body(Body::empty())
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), status);
            assert!(
                response.headers()["content-type"]
                    .to_str()
                    .unwrap()
                    .starts_with("text/html")
            );
            let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let html = String::from_utf8_lossy(&body);
            let message = browser::text(lang, key);
            assert!(
                !message.is_empty() && html.contains(&message),
                "{key} {lang}"
            );
            assert!(!html.contains(&refusal().to_string()), "{key} {lang}");
        }
    }
}

#[tokio::test]
async fn revoked_sudo_session_denies_paid_rename() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let services = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&services, account, character, 100).await;
    let token = "a".repeat(64);
    let csrf = "b".repeat(64);
    let hash = Sha256::digest(token.as_bytes()).to_vec();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until,authorization_generation) VALUES ($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day',now()+interval '5 minutes',1)")
        .bind(&hash).bind(account).bind(&csrf).execute(&db.pool).await.unwrap();
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "cookie",
        format!("__Host-oteryn_session={token}").parse().unwrap(),
    );
    let proof = recent(&db.pool, Some(account), &headers).await;
    assert!(proof.is_some());
    sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
        .bind(hash)
        .execute(&db.pool)
        .await
        .unwrap();
    let fields = vec![
        ("_csrf".into(), csrf),
        ("request_id".into(), Uuid::now_v7().to_string()),
        ("action".into(), "rename".into()),
        ("requested_name".into(), "Aldric Vale".into()),
        ("confirmed_name".into(), "Aldric".into()),
        ("confirmed_revision".into(), "8".into()),
        ("confirm".into(), "yes".into()),
        ("accepted_price".into(), "70".into()),
    ];
    let response = browser::submit_with(
        &services,
        Some(account),
        &character.to_string(),
        "en",
        proof,
        fields,
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM wallet_reservations), (SELECT count(*) FROM character_commands)",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0));
    db.close().await;
}

#[tokio::test]
async fn stale_session_generation_during_service_wait_rolls_back_rename() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL is required");
    let services = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&services, account, character, 100).await;
    let hash = Sha256::digest("a".repeat(64)).to_vec();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until,authorization_generation) VALUES ($1,$2,repeat('b',64),'test',now()+interval '30 minutes',now()+interval '1 day',now()+interval '5 minutes',1)")
        .bind(&hash).bind(account).execute(&db.pool).await.unwrap();
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "cookie",
        format!("__Host-oteryn_session={}", "a".repeat(64))
            .parse()
            .unwrap(),
    );
    let proof = recent(&db.pool, Some(account), &headers).await.unwrap();
    let mut blocker = db.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,47))")
        .bind(account.to_string())
        .execute(&mut *blocker)
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let request = rename(character);
    let pending = tokio::spawn({
        let services = services.clone();
        let request = request.clone();
        async move {
            services
                .request_in_session(
                    account,
                    request,
                    Some(&proof),
                    Some(&RenameConfirmation {
                        lock_quote: None,
                        name: "Aldric".into(),
                        revision: 8,
                    }),
                )
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid).fetch_one(&db.pool).await.unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    sqlx::query("UPDATE web_sessions SET authorization_generation=2 WHERE id_hash=$1")
        .bind(&hash)
        .execute(&db.pool)
        .await
        .unwrap();
    blocker.rollback().await.unwrap();
    assert!(matches!(pending.await.unwrap(), Err(Error::Denied)));
    let counts = || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM wallet_reservations),
                    (SELECT count(*) FROM character_commands),
                    (SELECT count(*) FROM character_service_orders)",
        )
        .fetch_one(&db.pool)
    };
    assert_eq!(counts().await.unwrap(), (0, 0, 0));

    sqlx::query("UPDATE web_sessions SET authorization_generation=1 WHERE id_hash=$1")
        .bind(&hash)
        .execute(&db.pool)
        .await
        .unwrap();
    let proof = recent(&db.pool, Some(account), &headers).await.unwrap();
    services
        .request_in_session(
            account,
            request,
            Some(&proof),
            Some(&RenameConfirmation {
                lock_quote: None,
                name: "Aldric".into(),
                revision: 8,
            }),
        )
        .await
        .unwrap();
    assert_eq!(counts().await.unwrap(), (1, 1, 1));
    db.close().await;
}

#[tokio::test]
async fn fx_restored_commit_after_release() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();

    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 100).await;
    let cmd = s.request_rename_fixture(a, rename(c)).await.unwrap();
    s.receive(receipt(&cmd, false, 3).as_bytes()).await.unwrap();
    assert_eq!(balance(&s, a).await, (100, 0));
    let restore = crate::restore::Restore::new(
        db.pool.clone(),
        crate::restore::Settings {
            enabled: true,
            source_authority: COMMAND_AUTHORITY.into(),
            exchange_available: true,
            ..crate::restore::Settings::default()
        },
    );
    let event = Uuid::now_v7();
    // Exact existing restore wire; this reopens the same immutable service operation.
    let raw = include_str!("../restore/fixtures/notice.json");
    let v = wire::decode_value(raw.as_bytes(), 512).unwrap();
    let original = wire::string(&v, "restore_event_id").unwrap();
    let notice = raw
        .replace(original, &event.to_string())
        .replace("oteryn-game-eu1", COMMAND_AUTHORITY);
    restore.notice(notice.as_bytes()).await.unwrap();
    let new_generation =
        wire::number(wire::string(&v, "new_recovery_generation").unwrap(), false).unwrap();
    s.receive(receipt(&cmd, true, new_generation).as_bytes())
        .await
        .unwrap();
    assert_eq!(balance(&s, a).await, (100, 0));
    let state: String = sqlx::query_scalar(
        "SELECT financial_state FROM character_service_orders WHERE operation_id=$1",
    )
    .bind(cmd.operation_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(state, "RELEASED");
    assert!(
        restore
            .notice(notice.as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );
    assert!(
        restore
            .queue()
            .await
            .unwrap()
            .iter()
            .any(|q| q.operation_id == Some(cmd.operation_id)
                && q.reason == "character_authority.restore_outcome_reversed")
    );
    let (_, next) = restore_notice(new_generation);
    restore.notice(next.as_bytes()).await.unwrap();
    s.receive(receipt(&cmd, true, new_generation + 1).as_bytes())
        .await
        .unwrap();
    assert!(
        restore
            .notice(next.as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );
    assert_eq!(
        restore
            .queue()
            .await
            .unwrap()
            .iter()
            .filter(|q| q.operation_id == Some(cmd.operation_id)
                && q.reason == "character_authority.restore_outcome_reversed")
            .count(),
        1
    );
    assert_eq!(balance(&s, a).await, (100, 0));
    db.close().await;
}

#[tokio::test]
async fn fx_identity_conflict_holds_reservation() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();

    let Some(db) = Database::open().await else {
        return;
    };
    let s = Services::new(db.pool.clone(), settings());
    let a = Uuid::now_v7();
    let c = Uuid::now_v7();
    seed(&s, a, c, 100).await;
    let cmd = s.request_rename_fixture(a, rename(c)).await.unwrap();
    let raw =
        receipt(&cmd, false, 3).replace("CHAR_CMD_INTENT_EXPIRED", "CHAR_CMD_OPERATION_CONFLICT");
    s.receive(raw.as_bytes()).await.unwrap();
    assert_eq!(balance(&s, a).await, (30, 70));
    s.receive(raw.as_bytes()).await.unwrap();
    assert!(matches!(
        s.request_rename_fixture(a, rename(c)).await,
        Err(Error::Conflict)
    ));
    assert_eq!(balance(&s, a).await, (30, 70));
    db.close().await;
}

#[tokio::test]
async fn postgres_v2_receipt_refusals_record_restore_alarms_once() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let services = Services::new(db.pool.clone(), settings());
    let payer = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&services, payer, character, 100).await;
    let command = services
        .request_rename_fixture(payer, rename(character))
        .await
        .unwrap();
    let stale = receipt(&command, false, 3);
    let missing_id = Uuid::now_v7();
    let missing = stale.replace(&command.operation_id.to_string(), &missing_id.to_string());
    let app = router(services.clone(), identities());
    let path = "/internal/v2/game-auth/character-commands/receipt";
    assert_eq!(
        http(app.clone(), path, &missing, 2).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http(app.clone(), path, "{}", 1).await.0,
        StatusCode::BAD_REQUEST
    );
    let restore = restore_services(&services);
    assert!(restore.queue().await.unwrap().is_empty());
    for _ in 0..2 {
        assert_eq!(
            http(app.clone(), path, &missing, 1).await.0,
            StatusCode::NOT_FOUND
        );
    }
    let other = Uuid::now_v7();
    let other_character = Uuid::now_v7();
    seed(&services, other, other_character, 100).await;
    let exact = services
        .request_confirmed(
            other,
            Request {
                accepted_price: None,
                request_id: Uuid::now_v7(),
                character_id: other_character,
                action: Action::Schedule,
            },
            None,
            Some(DeletionConfirmation {
                name: "Aldric".into(),
                revision: 8,
            }),
        )
        .await
        .unwrap();
    let remembered = receipt(&exact, false, 2);
    services.receive(remembered.as_bytes()).await.unwrap();
    restore
        .notice(service_restore_notice().as_bytes())
        .await
        .unwrap();
    assert_eq!(
        http(app.clone(), path, &remembered, 1).await.0,
        StatusCode::OK
    );
    for _ in 0..2 {
        assert_eq!(
            http(app.clone(), path, &stale, 1).await.0,
            StatusCode::CONFLICT
        );
    }
    assert_eq!(balance(&services, payer).await, (30, 70));
    let current = receipt(&command, false, 4);
    assert_eq!(http(app.clone(), path, &current, 1).await.0, StatusCode::OK);
    assert_eq!(http(app, path, &current, 1).await.0, StatusCode::OK);
    assert_eq!(balance(&services, payer).await, (100, 0));
    let alarms = restore.queue().await.unwrap();
    assert_eq!(alarms.len(), 2);
    assert!(alarms.iter().any(|q| q.operation_id == Some(missing_id)
        && q.reason == "character_authority.command_receipt_without_intent"));
    assert!(
        alarms
            .iter()
            .any(|q| q.operation_id == Some(command.operation_id)
                && q.reason == "character_authority.command_receipt_lost_to_restore")
    );
    db.close().await;
}

fn restore_services(services: &Services) -> crate::restore::Restore {
    crate::restore::Restore::new(
        services.pool.clone(),
        crate::restore::Settings {
            enabled: true,
            source_authority: COMMAND_AUTHORITY.into(),
            exchange_available: true,
            ..Default::default()
        },
    )
}

fn service_restore_notice() -> String {
    include_str!("../restore/fixtures/notice.json")
        .replace(
            "018f2a10-0000-7000-8000-000000000001",
            &Uuid::now_v7().to_string(),
        )
        .replace("oteryn-game-eu1", COMMAND_AUTHORITY)
}

#[tokio::test]
async fn postgres_staff_resolves_paid_conflicts_from_current_replacement_receipts() {
    use crate::restore::operator::{Decision, Error as ReviewError, Operator, Recorded};
    const TEST: &str =
        "services::tests::postgres_staff_resolves_paid_conflicts_from_current_replacement_receipts";
    if std::env::var_os("OTERYN_TEST_RESTORE_PAID_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env("OTERYN_TEST_RESTORE_PAID_CHILD", "1")
            .env("OTERYN_WALLET_ENABLED", "true")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let services = Services::new(db.pool.clone(), settings());
    let staff = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale)
                 VALUES($1,'restore-operator@example.test','test','active','en')",
    )
    .bind(staff)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
                 SELECT $1,id FROM roles WHERE key='game_master_senior'",
    )
    .bind(staff)
    .execute(&db.pool)
    .await
    .unwrap();
    let operator = Operator::new(db.pool.clone(), true);
    let mut operations = Vec::new();
    for committed in [false, true] {
        let payer = Uuid::now_v7();
        let character = Uuid::now_v7();
        seed(&services, payer, character, 100).await;
        let command = services
            .request_rename_fixture(payer, rename(character))
            .await
            .unwrap();
        let conflict = receipt(&command, false, 3)
            .replace("CHAR_CMD_INTENT_EXPIRED", "CHAR_CMD_OPERATION_CONFLICT");
        services.receive(conflict.as_bytes()).await.unwrap();
        let review = operator
            .inspect(staff, 0, 10)
            .await
            .unwrap()
            .into_iter()
            .find(|review| review.operation_id == Some(command.operation_id))
            .unwrap();
        assert!(matches!(
            operator
                .record(staff, review.id, &review.version, Decision::Resolve)
                .await,
            Err(ReviewError::MissingEvidence)
        ));
        operations.push((payer, character, command, review, committed));
    }
    let restore = restore_services(&services);
    let notice = service_restore_notice();
    restore.notice(notice.as_bytes()).await.unwrap();
    for (payer, character, command, prior, committed) in operations {
        let replacement = receipt(&command, committed, 4);
        services.receive(replacement.as_bytes()).await.unwrap();
        services.receive(replacement.as_bytes()).await.unwrap();
        assert_eq!(balance(&services, payer).await, (30, 70));
        assert!(matches!(
            operator
                .record(staff, prior.id, &prior.version, Decision::Resolve)
                .await,
            Err(ReviewError::StaleReview)
        ));
        let review = operator
            .inspect(staff, 0, 10)
            .await
            .unwrap()
            .into_iter()
            .find(|review| review.id == prior.id)
            .unwrap();
        assert!(review.releasable);
        assert!(matches!(
            operator
                .record(payer, review.id, &review.version, Decision::Resolve)
                .await,
            Err(ReviewError::Denied)
        ));
        assert_eq!(balance(&services, payer).await, (30, 70));
        let (first, second) = tokio::join!(
            operator.record(staff, review.id, &review.version, Decision::Resolve),
            operator.record(staff, review.id, &review.version, Decision::Resolve),
        );
        assert!(matches!(
            (first.unwrap(), second.unwrap()),
            (Recorded::Applied, Recorded::Replay) | (Recorded::Replay, Recorded::Applied)
        ));
        assert_eq!(
            balance(&services, payer).await,
            (if committed { 30 } else { 100 }, 0)
        );
        let (financial, audit_count): (String, i64) = sqlx::query_as(
            "SELECT financial_state, (SELECT count(*) FROM audit_log
             WHERE actor=$2 AND target=$3 AND after->>'financial_state'=financial_state)
             FROM character_service_orders WHERE operation_id=$1",
        )
        .bind(command.operation_id)
        .bind(staff)
        .bind(format!("character_restore_queue:{}", review.id))
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(financial, if committed { "SETTLED" } else { "RELEASED" });
        assert_eq!(audit_count, 1);
        let mut tx = db.pool.begin().await.unwrap();
        assert!(!has_conflicting_operation(&mut tx, character).await.unwrap());
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_large_deletion_deadline_keeps_current_and_history_views_available() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let services = Services::new(db.pool.clone(), settings());
    for effective in [253_402_300_800, u64::MAX] {
        let payer = Uuid::now_v7();
        let character = Uuid::now_v7();
        seed(&services, payer, character, 100).await;
        let schedule = services
            .request_confirmed(
                payer,
                Request {
                    accepted_price: None,
                    request_id: Uuid::now_v7(),
                    character_id: character,
                    action: Action::Schedule,
                },
                None,
                Some(DeletionConfirmation {
                    name: "Aldric".into(),
                    revision: 8,
                }),
            )
            .await
            .unwrap();
        let schedule_receipt =
            receipt(&schedule, true, 3).replace("1790000100", &effective.to_string());
        services.receive(schedule_receipt.as_bytes()).await.unwrap();
        let now = current(&db.pool).await;
        services
            .ingest(
                snapshot(
                    payer,
                    character,
                    2,
                    9,
                    "DELETION_PENDING",
                    Some((schedule.operation_id, now - 1, effective)),
                    now,
                )
                .as_bytes(),
                false,
            )
            .await
            .unwrap();
        let character_text = character.to_string();
        let render = |lang| {
            browser::show_with(
                &services,
                Some(payer),
                &character_text,
                lang,
                "b".repeat(64),
                true,
            )
        };
        let pending = render("en").await;
        assert_eq!(pending.status(), StatusCode::OK);
        let html = to_bytes(pending.into_body(), 65536).await.unwrap();
        let html = String::from_utf8_lossy(&html);
        let fallback = format!("{effective} s since the Unix epoch");
        assert_eq!(html.matches(&fallback).count(), 2);
        assert!(html.contains("value=\"cancel\""));
        let outcomes = services.deletion_outcomes(payer, "en").await.unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].id, schedule.operation_id);
        assert_eq!(outcomes[0].outcome, "Confirmed by the game");
        assert_eq!(outcomes[0].detail.as_deref(), Some(fallback.as_str()));
        assert!(
            services
                .deletion_outcomes(Uuid::now_v7(), "en")
                .await
                .unwrap()
                .is_empty()
        );
        let cancel = services
            .request_confirmed(
                payer,
                Request {
                    accepted_price: None,
                    request_id: Uuid::now_v7(),
                    character_id: character,
                    action: Action::Cancel {
                        deletion_operation_id: schedule.operation_id,
                    },
                },
                None,
                Some(DeletionConfirmation {
                    name: "Aldric".into(),
                    revision: 9,
                }),
            )
            .await
            .unwrap();
        services
            .receive(receipt(&cancel, true, 3).as_bytes())
            .await
            .unwrap();
        services
            .ingest(
                snapshot(
                    payer,
                    character,
                    3,
                    10,
                    "ACTIVE",
                    None,
                    current(&db.pool).await,
                )
                .as_bytes(),
                false,
            )
            .await
            .unwrap();
        let outcomes = services.deletion_outcomes(payer, "en").await.unwrap();
        assert_eq!(outcomes[0].id, cancel.operation_id);
        assert_eq!(outcomes[0].outcome, "Confirmed by the game");
        let active = render("en").await;
        assert_eq!(active.status(), StatusCode::OK);
        let html = to_bytes(active.into_body(), 65536).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&html).matches(&fallback).count(), 1);
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_overview_finalization_survives_roster_removal() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let services = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&services, account, character, 100).await;
    let schedule = services
        .request_confirmed(
            account,
            Request {
                accepted_price: None,
                request_id: Uuid::now_v7(),
                character_id: character,
                action: Action::Schedule,
            },
            None,
            Some(DeletionConfirmation {
                name: "Aldric".into(),
                revision: 8,
            }),
        )
        .await
        .unwrap();
    services
        .receive(receipt(&schedule, true, 3).as_bytes())
        .await
        .unwrap();
    let now = current(&db.pool).await;
    for (revision, deletion, expected) in [
        (2, Uuid::now_v7(), "Confirmed by the game"),
        (3, schedule.operation_id, "Deletion finalized"),
    ] {
        services
            .ingest(
                snapshot(
                    account,
                    character,
                    revision,
                    8 + revision,
                    "DELETED",
                    Some((deletion, 1790000000, 1790000100)),
                    now - 60,
                )
                .as_bytes(),
                false,
            )
            .await
            .unwrap();
        sqlx::query("DELETE FROM account_characters WHERE account_id=$1")
            .bind(account)
            .execute(&db.pool)
            .await
            .unwrap();
        let outcomes = services.deletion_outcomes(account, "en").await.unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].id, schedule.operation_id);
        assert_eq!(outcomes[0].outcome, expected);
    }
    sqlx::query("UPDATE character_service_feed SET complete_through=$1,observed_at=$1")
        .bind(i64::try_from(now - 45).unwrap())
        .execute(&db.pool)
        .await
        .unwrap();
    let outcomes = services.deletion_outcomes(account, "en").await.unwrap();
    assert_eq!(outcomes[0].outcome, "Deletion finalized");
    db.close().await;
}

#[tokio::test]
async fn saturated_v2_poller_preserves_other_publisher_and_route_budgets() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    let configured = [
        (1, commands::GROUP),
        (2, super::transport::PROJECTION_GROUP),
        (3, commands::GROUP),
    ];
    let identities = Arc::new(
        IdentityMap::new(
            configured
                .into_iter()
                .map(|(peer, group)| Binding {
                    identity: Identity::spki_sha256([peer; 32]),
                    group: group.into(),
                })
                .collect(),
        )
        .unwrap(),
    );
    let app = router(Services::new(pool, settings()), identities);
    let pending = "/internal/v2/game-auth/character-commands/pending";
    let receipt = "/internal/v2/game-auth/character-commands/receipt";
    // The empty listing cursor lies beyond the persisted bigint range, so
    // the real handler responds successfully without requiring a database.
    let listing = list(2)
        .replace(
            "\"after_source_revision\":\"0\"",
            "\"after_source_revision\":\"18446744073709551615\"",
        )
        .replace(&Uuid::nil().to_string(), &Uuid::now_v7().to_string());
    for _ in 0..120 {
        assert_eq!(
            http(app.clone(), pending, &listing, 1).await.0,
            StatusCode::OK
        );
    }
    assert_eq!(
        http(app.clone(), pending, &listing, 1).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        http(app.clone(), pending, &listing, 3).await.0,
        StatusCode::OK
    );
    assert_eq!(
        http(app.clone(), receipt, "{}", 1).await.0,
        StatusCode::BAD_REQUEST
    );
    for path in [
        "/internal/v2/game-auth/character-services/state",
        "/internal/v2/game-auth/character-services/watermark",
    ] {
        assert_eq!(
            http(app.clone(), path, "{}", 2).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        http(app, pending, &listing, 2).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn round2_retired_create_backlog_leaves_capacity_for_services() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("test PostgreSQL required");
    let service = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&service, account, character, 100).await;
    let create = include_str!("../commands/fixtures/create-intent.json");
    sqlx::query(
        "INSERT INTO character_commands
        (id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
        SELECT uuidv7(),uuidv7(),'legacy:'||n,'CreateCharacter',$1,'{}',$2
        FROM generate_series(1,40) AS n",
    )
    .bind(account)
    .bind(create)
    .execute(&db.pool)
    .await
    .unwrap();
    let requested = service
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    assert_eq!(requested.command, "RenameCharacter");
    assert_eq!(sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM character_commands WHERE state='PENDING' AND command='CreateCharacter'"
    ).fetch_one(&db.pool).await.unwrap(), 40);
    assert!(matches!(
        service
            .request_rename_fixture(Uuid::now_v7(), rename(character))
            .await,
        Err(Error::Denied)
    ));
    db.close().await;
}

fn restore_notice(restored: u64) -> (Uuid, String) {
    let event = Uuid::now_v7();
    let raw = include_str!("../restore/fixtures/notice.json")
        .replace("018f2a10-0000-7000-8000-000000000001", &event.to_string())
        .replace("oteryn-game-eu1", COMMAND_AUTHORITY)
        .replace(
            "\"restored_generation\":\"3\"",
            &format!("\"restored_generation\":\"{restored}\""),
        )
        .replace(
            "\"new_recovery_generation\":\"4\"",
            &format!("\"new_recovery_generation\":\"{}\"", restored + 1),
        );
    (event, raw)
}

fn restore_exchange(pool: &PgPool) -> Restore {
    Restore::new(
        pool.clone(),
        crate::restore::Settings {
            enabled: true,
            source_authority: COMMAND_AUTHORITY.into(),
            exchange_available: true,
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn round3_v2_receipt_refusals_alarm_once() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("test database required");
    let services = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&services, account, character, 100).await;
    let command = services
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    let old = receipt(&command, false, 3);
    let missing = Uuid::now_v7();
    let unknown = old.replace(&command.operation_id.to_string(), &missing.to_string());
    let restore = restore_exchange(&db.pool);
    let (_, notice) = restore_notice(3);
    let app = router(services.clone(), identities());
    let path = "/internal/v2/game-auth/character-commands/receipt";
    assert_eq!(http(app.clone(), path, &old, 1).await.0, StatusCode::OK);
    restore.notice(notice.as_bytes()).await.unwrap();

    assert_eq!(
        http(app.clone(), path, &unknown, 2).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert!(restore.queue().await.unwrap().is_empty());
    for _ in 0..2 {
        assert_eq!(
            http(app.clone(), path, &unknown, 1).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            http(app.clone(), path, &old, 1).await.0,
            StatusCode::CONFLICT
        );
    }
    let alarms = restore.queue().await.unwrap();
    assert_eq!(alarms.len(), 2);
    assert_eq!(alarms[0].operation_id, Some(missing));
    assert_eq!(alarms[0].account_id, None);
    assert_eq!(
        alarms[0].reason,
        "character_authority.command_receipt_without_intent"
    );
    assert_eq!(alarms[1].operation_id, Some(command.operation_id));
    assert_eq!(alarms[1].account_id, Some(account));
    assert_eq!(
        alarms[1].reason,
        "character_authority.command_receipt_lost_to_restore"
    );
    assert_eq!(balance(&services, account).await, (100, 0));

    let replacement = receipt(&command, false, 4);
    for _ in 0..2 {
        assert_eq!(
            http(app.clone(), path, &replacement, 1).await.0,
            StatusCode::OK
        );
    }
    assert!(
        restore
            .notice(notice.as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );
    assert_eq!(balance(&services, account).await, (100, 0));
    db.close().await;
}

#[tokio::test]
async fn round3_conflict_receipt_leaves_restore_outstanding() {
    exercise_conflict_receipt(false).await;
}

#[tokio::test]
async fn round3_upgrade_reopens_historical_conflict_receipt() {
    exercise_conflict_receipt(true).await;
}

async fn assert_restore_status(app: &axum::Router, notice: &str, expected: &str) {
    let (status, body) = http(app.clone(), crate::restore::PATH, notice, 3).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["status"], expected, "{body}");
}

#[tokio::test]
async fn round4_upgrade_reopens_notice_answered_by_archived_conflict() {
    use crate::restore::{
        PATH,
        operator::{Decision, Error as OperatorError, Operator},
    };

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open_at(Some(20261220121130))
        .await
        .expect("test database required");
    let services = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&services, account, character, 100).await;
    let command = services
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    let restore_settings = crate::restore::Settings {
        enabled: true,
        source_authority: COMMAND_AUTHORITY.into(),
        exchange_available: true,
        ..Default::default()
    };
    let app = |restore_settings| {
        router_with_restore(
            Services::new(db.pool.clone(), settings()),
            restore_settings,
            None,
            None,
            commands::Settings {
                source_authority: COMMAND_AUTHORITY.into(),
                ..Default::default()
            },
            identities(),
        )
    };
    let before = app(restore_settings.clone()).await;
    let receipt_path = "/internal/v2/game-auth/character-commands/receipt";
    let (prior_id, prior) = restore_notice(2);
    let (first_id, first) = restore_notice(3);
    let (second_id, second) = restore_notice(4);
    sqlx::query(
        "WITH role AS (INSERT INTO roles(key) VALUES ('restore_operator') RETURNING id)
         INSERT INTO role_permissions(role_id,permission)
         SELECT id,unnest(ARRAY['admin.access','game.player.manage']) FROM role",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='restore_operator'",
    )
    .bind(account)
    .execute(&db.pool)
    .await
    .unwrap();
    let operator = Operator::new(db.pool.clone(), true);
    for (generation, notice) in [(2, &prior), (3, &first)] {
        assert_eq!(
            http(
                before.clone(),
                receipt_path,
                &receipt(&command, true, generation),
                1
            )
            .await
            .0,
            StatusCode::OK
        );
        if generation == 3 {
            let unavailable = app(crate::restore::Settings {
                exchange_available: false,
                ..restore_settings.clone()
            })
            .await;
            assert_eq!(
                http(unavailable, PATH, notice, 3).await.0,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        assert_restore_status(&before, notice, "RECONCILING").await;
    }
    let conflict = receipt(&command, false, 4)
        .replace("CHAR_CMD_INTENT_EXPIRED", "CHAR_CMD_OPERATION_CONFLICT");
    // Only the retired receipt writer treated contradictory evidence as terminal.
    // The actual history trigger still archives and links its exact bytes.
    let mut legacy = db.pool.begin().await.unwrap();
    sqlx::query("UPDATE character_commands SET state='TERMINAL',receipt_json=$2 WHERE id=$1")
        .bind(command.operation_id)
        .bind(&conflict)
        .execute(&mut *legacy)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO character_restore_queue(operation_id,account_id,reason)
         VALUES ($1,$2,'character_authority.operation_conflict')",
    )
    .bind(command.operation_id)
    .bind(account)
    .execute(&mut *legacy)
    .await
    .unwrap();
    legacy.commit().await.unwrap();
    assert_restore_status(&before, &first, "ACKNOWLEDGED").await;
    assert_restore_status(&before, &second, "RECONCILING").await;

    let stale_review = operator.inspect(account, 0, 1).await.unwrap().remove(0);
    assert_eq!(stale_review.event_id, Some(first_id));
    assert!(stale_review.releasable);
    drop(before);
    oteryn_db::migrate(&db.pool).await.unwrap();
    let disabled = app(crate::restore::Settings {
        enabled: false,
        ..restore_settings.clone()
    })
    .await;
    assert_eq!(
        http(disabled.clone(), PATH, &first, 3).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let pending_path = "/internal/v2/game-auth/character-commands/pending";
    let (status, body) = http(disabled, pending_path, &list(2), 1).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(&command.operation_id.to_string()), "{body}");

    let after = app(restore_settings).await;
    assert_eq!(
        http(after.clone(), PATH, &first, 1).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http(after.clone(), PATH, "{}", 3).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        http(after.clone(), receipt_path, &conflict, 1).await.0,
        StatusCode::CONFLICT
    );
    assert_restore_status(&after, &prior, "ACKNOWLEDGED").await;
    for notice in [&first, &second] {
        assert_restore_status(&after, notice, "RECONCILING").await;
    }
    assert!(matches!(
        operator
            .record(
                account,
                stale_review.id,
                &stale_review.version,
                Decision::Resolve
            )
            .await,
        Err(OperatorError::StaleReview)
    ));
    let review = operator.inspect(account, 0, 1).await.unwrap().remove(0);
    assert_eq!(review.id, stale_review.id);
    assert!(!review.releasable);
    let (third_id, third) = restore_notice(5);
    assert_restore_status(&after, &third, "RECONCILING").await;
    let current = receipt(&command, true, 6);
    for _ in 0..2 {
        assert_eq!(
            http(after.clone(), receipt_path, &current, 1).await.0,
            StatusCode::OK
        );
    }
    let linked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM character_restore_reopens x
         JOIN character_restore_notices n USING (restore_event_id)
         JOIN character_restore_receipts r ON r.id=x.new_receipt_id
         WHERE x.operation_id=$1 AND x.restore_event_id=ANY($2)
           AND n.acknowledged_at IS NOT NULL AND r.receipt_json=$3",
    )
    .bind(command.operation_id)
    .bind(&[first_id, second_id, third_id][..])
    .bind(&current)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(linked, 3);
    for notice in [&first, &second, &third] {
        assert_restore_status(&after, notice, "ACKNOWLEDGED").await;
    }
    let review = operator.inspect(account, 0, 1).await.unwrap().remove(0);
    assert_eq!(review.id, stale_review.id);
    assert!(review.releasable);
    let history: Vec<(String, bool)> = sqlx::query_as(
        "SELECT r.receipt_json,r.superseded_at IS NOT NULL
         FROM character_restore_receipts r JOIN character_restore_reopens x
           ON x.new_receipt_id=r.id WHERE x.restore_event_id=$1
         UNION ALL
         SELECT receipt_json,superseded_at IS NOT NULL FROM character_restore_receipts
         WHERE operation_id=$2 AND receipt_json=$3",
    )
    .bind(prior_id)
    .bind(command.operation_id)
    .bind(&conflict)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(history.len(), 2);
    assert!(history.contains(&(receipt(&command, true, 3), true)));
    assert!(history.contains(&(conflict, true)));
    assert_eq!(balance(&services, account).await, (30, 0));
    db.close().await;
}

async fn exercise_conflict_receipt(legacy: bool) {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("test database required");
    let services = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&services, account, character, 100).await;
    let cmd = services
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    services
        .receive(receipt(&cmd, true, 3).as_bytes())
        .await
        .unwrap();
    let restore = restore_exchange(&db.pool);
    let (_, notice) = restore_notice(3);
    assert!(
        restore
            .notice(notice.as_bytes())
            .await
            .unwrap()
            .contains("RECONCILING")
    );
    let conflict =
        receipt(&cmd, false, 4).replace("CHAR_CMD_INTENT_EXPIRED", "CHAR_CMD_OPERATION_CONFLICT");
    let app = router(services.clone(), identities());
    let path = "/internal/v2/game-auth/character-commands/receipt";

    if legacy {
        // Materialize the pre-upgrade terminal conflict using the unchanged
        // receipt-history trigger, then apply the migration to populated data.
        let mut tx = db.pool.begin().await.unwrap();
        sqlx::query("UPDATE character_commands SET state='TERMINAL',receipt_json=$2 WHERE id=$1")
            .bind(cmd.operation_id)
            .bind(&conflict)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO character_restore_queue(operation_id,account_id,reason) VALUES ($1,$2,'character_authority.operation_conflict')")
            .bind(cmd.operation_id).bind(account).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(
            restore
                .notice(notice.as_bytes())
                .await
                .unwrap()
                .contains("ACKNOWLEDGED")
        );

        let mut tx = db.pool.begin().await.unwrap();
        sqlx::query("DROP INDEX character_restore_archived_receipts")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261205032000_character_restore_conflict_evidence.sql"
        ))
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert!(
            restore
                .notice(notice.as_bytes())
                .await
                .unwrap()
                .contains("RECONCILING")
        );
    }
    for _ in 0..2 {
        assert_eq!(
            http(app.clone(), path, &conflict, 1).await.0,
            StatusCode::OK
        );
    }
    assert_eq!(
        http(app.clone(), path, &receipt(&cmd, false, 4), 1).await.0,
        StatusCode::CONFLICT
    );
    assert!(
        restore
            .notice(notice.as_bytes())
            .await
            .unwrap()
            .contains("RECONCILING")
    );
    let saved: (Option<String>, i64, i64) = sqlx::query_as(
        "SELECT receipt_json,
           (SELECT count(*) FROM character_restore_reopens WHERE operation_id=$1 AND new_receipt_id IS NULL),
           (SELECT count(*) FROM character_restore_receipts WHERE operation_id=$1 AND receipt_json=$2)
         FROM character_commands WHERE id=$1",
    )
    .bind(cmd.operation_id).bind(&conflict).fetch_one(&db.pool).await.unwrap();
    assert_eq!(saved, (None, 1, 1));
    assert_eq!(balance(&services, account).await, (30, 0));
    let alarms = restore.queue().await.unwrap();
    assert_eq!(
        alarms
            .iter()
            .filter(|q| q.operation_id == Some(cmd.operation_id)
                && q.reason == "character_authority.operation_conflict")
            .count(),
        1
    );
    // The old trigger also wrote a reversal alarm. Keep historical queue evidence.
    assert_eq!(alarms.len(), if legacy { 2 } else { 1 });

    let (_, next) = restore_notice(4);
    assert!(
        restore
            .notice(next.as_bytes())
            .await
            .unwrap()
            .contains("RECONCILING")
    );
    assert_eq!(
        http(app, path, &receipt(&cmd, true, 5), 1).await.0,
        StatusCode::OK
    );
    for raw in [&notice, &next] {
        assert!(
            restore
                .notice(raw.as_bytes())
                .await
                .unwrap()
                .contains("ACKNOWLEDGED")
        );
    }
    assert_eq!(balance(&services, account).await, (30, 0));
    db.close().await;
}

#[tokio::test]
async fn round4_free_conflict_resolves_after_two_clean_replacements() {
    use crate::restore::operator::{Decision, Error as ReviewError, Operator, Recorded};

    const TEST: &str =
        "services::tests::round4_free_conflict_resolves_after_two_clean_replacements";
    if std::env::var_os("PORTAL_TEST_FREE_RESTORE_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env("PORTAL_TEST_FREE_RESTORE_CHILD", "1")
            .env("OTERYN_MFA_KEY", "c".repeat(64))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("test database required");
    let services = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&services, account, character, 0).await;
    let actor: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
         VALUES (uuidv7(),'restore-staff@example.invalid','test','active',now(),'en') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='game_master_senior'",
    )
    .bind(actor)
    .execute(&db.pool)
    .await
    .unwrap();
    let grant = "d".repeat(64);
    let generation: Uuid = sqlx::query_scalar(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true) RETURNING generation",
    )
    .bind(actor)
    .bind(vec![0u8; 32])
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
         VALUES($1,$2,$3,$4,'grant',now()+interval '1 hour')",
    )
    .bind(oteryn_identity::mfa::digest(&grant))
    .bind(actor)
    .bind(generation)
    .bind(oteryn_identity::mfa::digest("test"))
    .execute(&db.pool)
    .await
    .unwrap();
    let token = "a".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until)
         VALUES ($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day',now()+interval '5 minutes')",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(account)
    .bind("b".repeat(64))
    .execute(&db.pool)
    .await
    .unwrap();
    let schedule = || Request {
        accepted_price: None,
        request_id: Uuid::now_v7(),
        character_id: character,
        action: Action::Schedule,
    };
    // Deletion binds the owner-confirmed name and revision of the seeded character.
    let confirmed = || {
        Some(DeletionConfirmation {
            name: "Aldric".into(),
            revision: 8,
        })
    };
    let command = services
        .request_confirmed(account, schedule(), None, confirmed())
        .await
        .unwrap();
    let app = router(Services::new(db.pool.clone(), settings()), identities());
    let path = "/internal/v2/game-auth/character-commands/receipt";
    let restore = restore_exchange(&db.pool);
    let operator = Operator::new(db.pool.clone(), true);
    assert_eq!(
        http(app.clone(), path, &receipt(&command, false, 3), 1)
            .await
            .0,
        StatusCode::OK
    );
    let (_, to_four) = restore_notice(3);
    assert!(
        restore
            .notice(to_four.as_bytes())
            .await
            .unwrap()
            .contains("RECONCILING")
    );
    let conflict = receipt(&command, false, 4)
        .replace("CHAR_CMD_INTENT_EXPIRED", "CHAR_CMD_OPERATION_CONFLICT");
    assert_eq!(
        http(app.clone(), path, &conflict, 1).await.0,
        StatusCode::OK
    );
    let pending = operator.inspect(actor, 0, 10).await.unwrap().remove(0);
    assert_eq!(pending.operation_id, Some(command.operation_id));
    assert_eq!(pending.reason, "character_authority.operation_conflict");
    assert!(matches!(
        operator
            .record(actor, pending.id, &pending.version, Decision::Resolve)
            .await,
        Err(ReviewError::MissingEvidence)
    ));

    let (_, to_five) = restore_notice(4);
    assert!(
        restore
            .notice(to_five.as_bytes())
            .await
            .unwrap()
            .contains("RECONCILING")
    );
    assert_eq!(
        http(app, path, &receipt(&command, false, 5), 1).await.0,
        StatusCode::OK
    );
    for notice in [&to_four, &to_five] {
        assert!(
            restore
                .notice(notice.as_bytes())
                .await
                .unwrap()
                .contains("ACKNOWLEDGED")
        );
    }
    let previous = operator.inspect(actor, 0, 10).await.unwrap().remove(0);
    assert_eq!(previous.id, pending.id);
    assert!(previous.releasable);

    // New instances recover the hold and receipt history from PostgreSQL.
    let restore = restore_exchange(&db.pool);
    let (_, to_six) = restore_notice(5);
    assert!(
        restore
            .notice(to_six.as_bytes())
            .await
            .unwrap()
            .contains("RECONCILING")
    );
    let app = router(Services::new(db.pool.clone(), settings()), identities());
    let pending_path = "/internal/v2/game-auth/character-commands/pending";
    let (status, queued) = http(app.clone(), pending_path, &list(2), 1).await;
    assert_eq!(status, StatusCode::OK);
    assert!(queued.contains(&command.operation_id.to_string()));
    let sixth = receipt(&command, false, 6);
    for _ in 0..2 {
        assert_eq!(http(app.clone(), path, &sixth, 1).await.0, StatusCode::OK);
    }
    assert!(
        restore
            .notice(to_six.as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );
    // Both projections must publish fresh watermarks after the restore before
    // the character service reaches its independent operation-conflict fence.
    sqlx::raw_sql(
        "UPDATE character_service_feed SET updated_at=clock_timestamp(),
            complete_through=floor(extract(epoch FROM statement_timestamp())),
            observed_at=floor(extract(epoch FROM statement_timestamp()));
         UPDATE account_character_feed SET updated_at=clock_timestamp(),
            complete_through=floor(extract(epoch FROM statement_timestamp())),
            observed_at=floor(extract(epoch FROM statement_timestamp()));",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    // A restore notice fences fresh schedule issuance ahead of the
    // operation-conflict fence, which still holds the character here.
    assert!(matches!(
        services
            .request_confirmed(account, schedule(), None, confirmed())
            .await,
        Err(Error::Unavailable)
    ));
    let mut tx = db.pool.begin().await.unwrap();
    assert!(has_conflicting_operation(&mut tx, character).await.unwrap());
    tx.rollback().await.unwrap();
    assert_service_conflict_page(&services, account, character, true).await;
    assert_restore_conflict_readers(&db.pool, actor, account, &grant, &token, true).await;

    let operator = Operator::new(db.pool.clone(), true);
    let current = operator.inspect(actor, 0, 10).await.unwrap().remove(0);
    assert_eq!(current.id, pending.id);
    assert!(matches!(
        operator
            .record(actor, current.id, &previous.version, Decision::Resolve)
            .await,
        Err(ReviewError::StaleReview)
    ));
    assert!(matches!(
        operator
            .record(actor, current.id, "bad", Decision::Resolve)
            .await,
        Err(ReviewError::BadInput)
    ));
    assert!(matches!(
        operator
            .record(account, current.id, &current.version, Decision::Resolve)
            .await,
        Err(ReviewError::Denied)
    ));
    let off = Operator::new(db.pool.clone(), false);
    assert!(matches!(
        off.record(actor, current.id, &current.version, Decision::Resolve)
            .await,
        Err(ReviewError::Disabled)
    ));
    assert_eq!(
        operator
            .record(actor, current.id, &current.version, Decision::Resolve)
            .await
            .unwrap(),
        Recorded::Applied
    );
    assert!(current.releasable);
    assert!(current.evidence_receipt_id.is_some());
    let audit: (String, bool, bool) = sqlx::query_as(
        "SELECT d.decision,q.resolved_at IS NOT NULL,r.receipt_json=$2
         FROM character_restore_dispositions d JOIN character_restore_queue q ON q.id=d.queue_id
         JOIN audit_log a ON a.id=d.audit_id AND a.actor=$3
         JOIN character_restore_receipts r ON r.id=(a.before->>'evidence_receipt_id')::bigint
         WHERE q.id=$1",
    )
    .bind(current.id)
    .bind(&sixth)
    .bind(actor)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(audit, ("resolve".into(), true, true));
    let restarted = Operator::new(db.pool.clone(), true);
    assert_eq!(
        restarted
            .record(actor, current.id, &current.version, Decision::Resolve)
            .await
            .unwrap(),
        Recorded::Replay
    );
    assert!(restarted.inspect(actor, 0, 10).await.unwrap().is_empty());
    assert!(restore.queue().await.unwrap().is_empty());
    assert_service_conflict_page(&services, account, character, false).await;
    assert_restore_conflict_readers(&db.pool, actor, account, &grant, &token, false).await;

    // Resolution releases the operation-conflict fence; the restore notice
    // keeps fresh schedule issuance fenced and leaves no order behind.
    let mut tx = db.pool.begin().await.unwrap();
    assert!(!has_conflicting_operation(&mut tx, character).await.unwrap());
    tx.rollback().await.unwrap();
    let retry = schedule();
    assert!(matches!(
        services
            .request_confirmed(account, retry.clone(), None, confirmed())
            .await,
        Err(Error::Unavailable)
    ));
    let orders: i64 =
        sqlx::query_scalar("SELECT count(*) FROM character_service_orders WHERE request_id=$1")
            .bind(retry.request_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(orders, 0);
    let (status, queued) = http(app, pending_path, &list(2), 1).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!queued.contains(&command.operation_id.to_string()));
    db.close().await;
}

async fn assert_restore_conflict_readers(
    pool: &PgPool,
    actor: Uuid,
    account: Uuid,
    grant: &str,
    token: &str,
    held: bool,
) {
    for lang in ["pl", "en"] {
        let page = operator_status(pool, Some(actor), Some(grant.into()), lang).await;
        assert_eq!(page.status(), StatusCode::OK);
        let body = to_bytes(page.into_body(), 65536).await.unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.contains(&format!(
            r#"data-counter="operator-review">{}</dd>"#,
            u8::from(held)
        )));
    }
    use oteryn_identity::export::{ExportConfig, stream_download};
    let export = stream_download(pool, &ExportConfig { enabled: true }, token)
        .await
        .unwrap();
    let raw = to_bytes(export, 65536).await.unwrap();
    let document: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(document["account"]["id"], account.to_string());
    let [alarm] = document["character_restore_queue"]
        .as_array()
        .unwrap()
        .as_slice()
    else {
        panic!("expected one account restore alarm");
    };
    assert_eq!(alarm["resolved_at"].is_null(), held);
}

async fn assert_service_conflict_page(
    services: &Services,
    account: Uuid,
    character: Uuid,
    held: bool,
) {
    let off = Services::new(
        services.pool.clone(),
        Settings {
            enabled: false,
            ..settings()
        },
    );
    assert!(!off.has_owner_view(account, character).await);
    assert!(services.has_owner_view(account, character).await);
    for lang in ["pl", "en"] {
        let disabled = browser::show_with(
            &off,
            Some(account),
            &character.to_string(),
            lang,
            String::new(),
            true,
        )
        .await;
        assert_eq!(disabled.status(), StatusCode::NOT_FOUND);
        let page = browser::show_with(
            services,
            Some(account),
            &character.to_string(),
            lang,
            String::new(),
            true,
        )
        .await;
        assert_eq!(page.status(), StatusCode::OK);
        let body = to_bytes(page.into_body(), 65536).await.unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.contains(&format!(r#"<html lang="{lang}""#)));
        // Both calls follow a restore notice, which keeps fresh scheduling
        // off the page whether or not the conflict is held.
        assert!(!html.contains(r#"name="action" value="schedule""#));
        assert_eq!(html.contains(&browser::text(lang, "reconciling")), held);
        assert_eq!(html.contains(&browser::text(lang, "rejected")), !held);
    }
}

#[tokio::test]
async fn round3_historical_ack_does_not_authorize_paid_rename() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("test database required");
    let services = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&services, account, character, 100).await;
    let command = services
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    services
        .receive(receipt(&command, false, 3).as_bytes())
        .await
        .unwrap();
    let restore = restore_exchange(&db.pool);
    let (event, notice) = restore_notice(3);
    restore.notice(notice.as_bytes()).await.unwrap();
    services
        .receive(receipt(&command, false, 4).as_bytes())
        .await
        .unwrap();

    // Historical mixed-notice state: the Character replacement closed the
    // notice early and both independent feeds have since refreshed.
    sqlx::query("UPDATE character_restore_notices SET reopened_count=2 WHERE restore_event_id=$1")
        .bind(event)
        .execute(&db.pool)
        .await
        .unwrap();
    let enforcement = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO support_enforcement_commands
         (position,operation_id,sanction_stream_id,decision_revision,intent,profile,account_id,character_id,command,command_digest)
         VALUES(1,$1,$2,1,'APPLY','MUTE',$3,$4,convert_to($5,'UTF8'),repeat('0',64))",
    )
    .bind(enforcement).bind(Uuid::now_v7()).bind(account).bind(character)
    .bind(r#"{"expires_at_ms":1790000100000}"#)
    .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO support_enforcement_restore_events VALUES($1,3,4)")
        .bind(event)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO support_enforcement_reopens VALUES($1,4)")
        .bind(enforcement)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "UPDATE character_service_feed SET updated_at=clock_timestamp();
         UPDATE account_character_feed SET updated_at=clock_timestamp();",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    assert!(matches!(
        restore.notice(notice.as_bytes()).await,
        Err(crate::restore::Error::Unavailable)
    ));
    let request = rename(character);
    assert!(matches!(
        services
            .request_rename_fixture(account, request.clone())
            .await,
        Err(Error::Unavailable)
    ));
    assert_eq!(balance(&services, account).await, (100, 0));
    let orders: i64 = sqlx::query_scalar("SELECT count(*) FROM character_service_orders")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(orders, 1);

    sqlx::query(
        "INSERT INTO support_enforcement_replacement_results
         (operation_id,receipt_revision,state,terminal,result,result_digest,result_epoch)
         VALUES($1,1,'ACCEPTED_PENDING',false,convert_to($2,'UTF8'),
                encode(sha256(convert_to($2,'UTF8')),'hex'),4)",
    )
    .bind(enforcement)
    .bind(r#"{"recovery_generation":4}"#)
    .execute(&db.pool)
    .await
    .unwrap();
    assert!(matches!(
        services
            .request_rename_fixture(account, request.clone())
            .await,
        Err(Error::Unavailable)
    ));
    assert_eq!(balance(&services, account).await, (100, 0));

    sqlx::query(
        "INSERT INTO support_enforcement_replacement_results
         (operation_id,receipt_revision,state,terminal,result,result_digest,result_epoch)
         VALUES($1,2,'APPLIED',true,convert_to($2,'UTF8'),
                encode(sha256(convert_to($2,'UTF8')),'hex'),4)",
    )
    .bind(enforcement)
    .bind(r#"{"recovery_generation":4}"#)
    .execute(&db.pool)
    .await
    .unwrap();
    assert!(
        restore
            .notice(notice.as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );
    // GAME-CHAR-RENAME-V1 lines 47 and 70 require qualified freshness.
    // The acknowledged notice and terminal enforcement result leave issuance fenced.
    assert!(matches!(
        services.request_rename_fixture(account, request).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(balance(&services, account).await, (100, 0));
    assert_eq!(
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM character_service_orders),
                    (SELECT count(*) FROM wallet_reservations)",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        (1, 1)
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_placement_browser_to_v2_receipt() {
    const TEST: &str = "services::tests::postgres_placement_browser_to_v2_receipt";
    if std::env::var_os("PORTAL_TEST_PLACEMENT_CHILD").is_none() {
        if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
            return;
        }
        // The public router snapshots process configuration at startup.
        for world_transfer in ["false", "true"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env("PORTAL_TEST_PLACEMENT_CHILD", world_transfer)
                .env("OTERYN_ENV", "testing")
                .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
                .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
                .env("OTERYN_CHARACTER_SERVICES_ENABLED", "true")
                .env("OTERYN_CHARACTER_SERVICES_PROJECTION_ENABLED", "true")
                .env("OTERYN_CHARACTER_SERVICES_EXCHANGE_ENABLED", "true")
                .env(
                    "OTERYN_CHARACTER_SERVICES_COMMAND_AUTHORITY",
                    COMMAND_AUTHORITY,
                )
                .env(
                    "OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY",
                    PROJECTION_AUTHORITY,
                )
                .env("OTERYN_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS", "0")
                .env(
                    "OTERYN_CHARACTER_SERVICES_WORLD_TRANSFER_ENABLED",
                    world_transfer,
                )
                .env(
                    "PORTAL_CHARACTER_SERVICES_WORLD_TRANSFER_CAPABILITY",
                    "true",
                )
                .env("OTERYN_CHARACTER_SERVICES_SEX_CHANGE_ENABLED", "true")
                .env("PORTAL_CHARACTER_SERVICES_SEX_CHANGE_CAPABILITY", "true")
                .env("OTERYN_WALLET_ENABLED", "true")
                .env("GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED", "true")
                .env(
                    "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES",
                    format!(
                        r#"{{"placement.example.test":["{PLACEMENT_WORLD}/{PLACEMENT_CHANNEL}"]}}"#
                    ),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let service = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let foreign = Uuid::now_v7();
    let character = Uuid::now_v7();
    let refused_character = Uuid::now_v7();
    let sex_character = Uuid::now_v7();
    seed(&service, account, character, 1500).await;
    seed(&service, account, refused_character, 0).await;
    seed(&service, account, sex_character, 0).await;
    seed(&service, foreign, Uuid::now_v7(), 0).await;
    let source: Uuid = "01934f10-7c02-7001-805b-3b1122334401".parse().unwrap();
    let destination: Uuid = PLACEMENT_WORLD.parse().unwrap();
    sqlx::query(
        "INSERT INTO world_status(id,name,world_transfer_eligible) VALUES($1,'Antica',true)",
    )
    .bind(source)
    .execute(&db.pool)
    .await
    .unwrap();
    let owner_token = "a".repeat(64);
    let foreign_token = "b".repeat(64);
    let csrf = "c".repeat(64);
    for (owner, token) in [(account, &owner_token), (foreign, &foreign_token)] {
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                 idle_expires_at,absolute_expires_at,sudo_until,authorization_generation)
             SELECT $1,id,$2,'test',now()+interval '30 minutes',now()+interval '1 day',
                    now()+interval '5 minutes',native_security_generation FROM accounts WHERE id=$3",
        ).bind(Sha256::digest(token.as_bytes()).to_vec()).bind(&csrf).bind(owner)
            .execute(&db.pool).await.unwrap();
    }

    oteryn_web::configure_character_services_exchange(Some(COMMAND_AUTHORITY.into()));
    let browser = oteryn_web::router(
        oteryn_web::AppState {
            db: db.pool.clone(),
        },
        "../../static",
    );
    let game = router(service.clone(), identities());
    let get = |character: Uuid| {
        HttpRequest::get(format!("/en/account/characters/{character}/services"))
            .header("cookie", format!("__Host-oteryn_session={owner_token}"))
            .body(Body::empty())
            .unwrap()
    };
    let post = |character: Uuid, token: &str, body: String| {
        HttpRequest::post(format!("/en/account/characters/{character}/services"))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", "https://portal.example.test")
            .header("cookie", format!("__Host-oteryn_session={token}"))
            .body(Body::from(body))
            .unwrap()
    };
    let request = |csrf: &str, id: Uuid| {
        format!(
            "_csrf={csrf}&request_id={id}&action=world-transfer&confirm=yes&source_world_id={source}&character_revision=8&accepted_price=750&destination_world_id={destination}"
        )
    };
    let html = |response: axum::response::Response| async {
        assert_eq!(response.status(), StatusCode::OK);
        String::from_utf8(
            to_bytes(response.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    };
    let request_id = Uuid::now_v7();
    let first = html(browser.clone().oneshot(get(character)).await.unwrap()).await;
    assert!(!first.contains("id=\"destination-world\""));
    assert!(first.contains("id=\"requested-sex\""));
    let status = browser
        .clone()
        .oneshot(post(character, &owner_token, request(&csrf, request_id)))
        .await
        .unwrap()
        .status();
    let enabled = std::env::var("PORTAL_TEST_PLACEMENT_CHILD").as_deref() == Ok("true");
    assert_eq!(
        status,
        if enabled {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::BAD_REQUEST
        }
    );
    assert_eq!(balance(&service, account).await, (1500, 0));
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM character_commands),(SELECT count(*) FROM wallet_reservations)",
    ).fetch_one(&db.pool).await.unwrap();
    assert_eq!(counts, (0, 0));

    let sex_form = format!(
        "_csrf={csrf}&request_id={}&action=sex-change&confirm=yes&source_world_id={source}&character_revision=8&requested_sex=1",
        Uuid::now_v7()
    );
    assert_eq!(
        browser
            .clone()
            .oneshot(post(sex_character, &owner_token, sex_form))
            .await
            .unwrap()
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(balance(&service, account).await, (1500, 0));
    sqlx::query(
        "INSERT INTO world_status(id,name,world_transfer_eligible) VALUES($1,'Secura',true)",
    )
    .bind(destination)
    .execute(&db.pool)
    .await
    .unwrap();
    let page = html(browser.clone().oneshot(get(character)).await.unwrap()).await;
    assert_eq!(page.contains("id=\"destination-world\""), enabled);
    if !enabled {
        assert_eq!(
            browser
                .oneshot(post(character, &owner_token, request(&csrf, request_id)))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(balance(&service, account).await, (1500, 0));
        db.close().await;
        return;
    }

    assert!(page.contains("Secura"));
    for (token, csrf_proof) in [
        (&foreign_token, csrf.as_str()),
        (&owner_token, &"d".repeat(64)),
    ] {
        assert_eq!(
            browser
                .clone()
                .oneshot(post(character, token, request(csrf_proof, request_id)))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(balance(&service, account).await, (1500, 0));
    for _ in 0..2 {
        assert_eq!(
            browser
                .clone()
                .oneshot(post(character, &owner_token, request(&csrf, request_id)))
                .await
                .unwrap()
                .status(),
            StatusCode::SEE_OTHER
        );
    }
    assert_eq!(balance(&service, account).await, (750, 750));
    let page = html(browser.clone().oneshot(get(character)).await.unwrap()).await;
    assert!(page.contains("Pending game confirmation"));

    const COMMANDS: &str = "/internal/v2/game-auth/character-commands";
    let listing = format!(
        r#"{{"contract_version":2,"operation":"ListPendingCharacterCommandsV2","source_authority":"{COMMAND_AUTHORITY}","after_source_revision":"0","after_operation_id":"{}","max_entries":32}}"#,
        Uuid::nil()
    );
    let (status, list) = http(game.clone(), &format!("{COMMANDS}/pending"), &listing, 1).await;
    assert_eq!(status, StatusCode::OK);
    let list: serde_json::Value = serde_json::from_str(&list).unwrap();
    let operations = list["pending"].as_array().unwrap();
    assert_eq!(operations.len(), 2);
    assert_eq!(operations[0]["command"], wire::SEX_CHANGE);
    assert_eq!(operations[1]["command"], wire::WORLD_TRANSFER);
    let operation = operations[1]["operation_id"].as_str().unwrap();
    let read = format!(
        r#"{{"contract_version":2,"operation":"ReadCharacterCommandIntentV2","source_authority":"{COMMAND_AUTHORITY}","issuer_authority":"{}","command":"{}","operation_id":"{operation}"}}"#,
        commands::ISSUER,
        wire::WORLD_TRANSFER
    );
    let (status, intent) = http(game.clone(), &format!("{COMMANDS}/read"), &read, 1).await;
    assert_eq!(status, StatusCode::OK);
    let intent: serde_json::Value = serde_json::from_str(&intent).unwrap();
    assert_eq!(intent["target_world_id"], destination.to_string());
    assert_eq!(intent["expected_from_world_id"], source.to_string());
    assert_eq!(intent["operation_id"], operation);
    assert_eq!(intent["source_revision"], operations[1]["source_revision"]);
    assert_eq!(intent["character_id"], character.to_string());

    let committed = format!(
        r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV2","source_authority":"{COMMAND_AUTHORITY}","command":"{}","operation_id":"{operation}","outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":"{character}","account_id":"{account}","character_revision":"9","projection_epoch":"1","projection_revision":"2","from_world_id":"{source}","world_id":"{destination}","recovery_generation":"2","decided_at":"{}"}}"#,
        wire::WORLD_TRANSFER,
        current(&db.pool).await
    );
    let receipt_path = format!("{COMMANDS}/receipt");
    let wrong_account = committed.replace(&account.to_string(), &foreign.to_string());
    assert_eq!(
        http(game.clone(), &receipt_path, &wrong_account, 1).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(balance(&service, account).await, (750, 750));
    let state: String =
        sqlx::query_scalar("SELECT state FROM character_placement_orders WHERE operation_id=$1")
            .bind(Uuid::parse_str(operation).unwrap())
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(state, "RECONCILE");
    let (status, retry_intent) = http(game.clone(), &format!("{COMMANDS}/read"), &read, 1).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&retry_intent).unwrap(),
        intent
    );
    for _ in 0..2 {
        assert_eq!(
            http(game.clone(), &receipt_path, &committed, 1).await.0,
            StatusCode::OK
        );
    }
    assert_eq!(balance(&service, account).await, (750, 0));
    let page = html(browser.clone().oneshot(get(character)).await.unwrap()).await;
    assert!(page.contains("Confirmed by the game"));
    let next_form = format!(
        "_csrf={csrf}&request_id={}&action=sex-change&confirm=yes&source_world_id={destination}&character_revision=9&requested_sex=1",
        Uuid::now_v7()
    );
    let at = current(&db.pool).await;
    let projection = snapshot(account, character, 2, 9, "ACTIVE", None, at)
        .replace(&source.to_string(), PLACEMENT_WORLD);
    assert_eq!(
        http(
            game.clone(),
            "/internal/v2/game-auth/character-services/state",
            &projection,
            2
        )
        .await
        .0,
        StatusCode::OK
    );
    let watermark = format!(
        r#"{{"contract_version":2,"operation":"PublishCharacterServiceWatermarkV2","source_authority":"{PROJECTION_AUTHORITY}","projection_epoch":"1","complete_through":"{at}","observed_at":"{at}"}}"#
    );
    assert_eq!(
        http(
            game.clone(),
            "/internal/v2/game-auth/character-services/watermark",
            &watermark,
            2
        )
        .await
        .0,
        StatusCode::OK
    );
    sqlx::query(
        "UPDATE account_characters SET world_id=$1 WHERE account_id=$2 AND character_id=$3",
    )
    .bind(destination)
    .bind(account)
    .bind(character)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE account_character_feed SET complete_through=$1,observed_at=$1 WHERE id=1")
        .bind(i64::try_from(at).unwrap())
        .execute(&db.pool)
        .await
        .unwrap();

    // Agreement between projections is necessary, and a live, assigned route
    // for their destination must also exist before a fresh mutation proceeds.
    assert_eq!(
        browser
            .clone()
            .oneshot(post(character, &owner_token, next_form.clone()))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    placement_ready_route(&db.pool, destination).await;
    let page = html(browser.clone().oneshot(get(character)).await.unwrap()).await;
    assert!(page.contains("id=\"requested-sex\""));
    let fenced: bool =
        sqlx::query_scalar("SELECT fenced FROM character_placement_orders WHERE operation_id=$1")
            .bind(Uuid::parse_str(operation).unwrap())
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(fenced, "preview must not mutate the placement fence");

    assert_eq!(
        browser
            .clone()
            .oneshot(post(character, &owner_token, next_form))
            .await
            .unwrap()
            .status(),
        StatusCode::SEE_OTHER
    );

    let fenced: bool =
        sqlx::query_scalar("SELECT fenced FROM character_placement_orders WHERE operation_id=$1")
            .bind(Uuid::parse_str(operation).unwrap())
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(!fenced);
    assert_eq!(
        browser
            .clone()
            .oneshot(post(
                refused_character,
                &owner_token,
                request(&csrf, Uuid::now_v7())
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(balance(&service, account).await, (0, 750));
    let sex_operation = operations[0]["operation_id"].as_str().unwrap();
    let sex_receipt = format!(
        r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV2","source_authority":"{COMMAND_AUTHORITY}","command":"{}","operation_id":"{sex_operation}","outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":"{sex_character}","account_id":"{account}","character_revision":"9","projection_epoch":"1","projection_revision":"2","previous_sex":2,"sex":1,"recovery_generation":"1","decided_at":"{}"}}"#,
        wire::SEX_CHANGE,
        current(&db.pool).await,
    );
    assert_eq!(
        http(game.clone(), &receipt_path, &sex_receipt, 1).await.0,
        StatusCode::OK
    );
    assert_eq!(balance(&service, account).await, (0, 750));
    let refused: Uuid = sqlx::query_scalar(
        "SELECT operation_id FROM character_placement_requests WHERE character_id=$1",
    )
    .bind(refused_character)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let receipt = format!(
        r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV2","source_authority":"{COMMAND_AUTHORITY}","command":"{}","operation_id":"{refused}","outcome":"REJECTED","result_code":"CHAR_CMD_WORLD_NOT_ACCEPTED","recovery_generation":"1","decided_at":"{}"}}"#,
        wire::WORLD_TRANSFER,
        current(&db.pool).await
    );
    for _ in 0..2 {
        assert_eq!(
            http(game.clone(), &receipt_path, &receipt, 1).await.0,
            StatusCode::OK
        );
    }
    assert_eq!(balance(&service, account).await, (750, 0));
    let page = html(
        browser
            .clone()
            .oneshot(get(refused_character))
            .await
            .unwrap(),
    )
    .await;
    assert!(page.contains("Refused by the game"));
    let dispositions: Vec<String> = sqlx::query_scalar(
        "SELECT w.kind FROM wallet_operations w JOIN character_placement_orders o ON w.reference_id=o.reservation_id
         ORDER BY w.kind",
    ).fetch_all(&db.pool).await.unwrap();
    assert_eq!(dispositions, ["capture", "release"]);

    let restore = restore_exchange(&db.pool).with_services_exchange(true);
    let (_, notice) = restore_notice(2);
    let pending = restore.notice(notice.as_bytes()).await.unwrap();
    assert!(pending.contains("RECONCILING"), "{pending}");
    assert_eq!(
        http(game.clone(), &receipt_path, &committed, 1).await.0,
        StatusCode::CONFLICT
    );
    let surviving = committed.replace(
        r#""recovery_generation":"2""#,
        r#""recovery_generation":"3""#,
    );
    assert_eq!(
        http(game.clone(), &receipt_path, &surviving, 1).await.0,
        StatusCode::OK
    );
    assert!(
        restore
            .notice(notice.as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );
    assert_eq!(balance(&service, account).await, (750, 0));

    let (_, notice) = restore_notice(1);
    let notice = notice.replace(
        r#""new_recovery_generation":"2""#,
        r#""new_recovery_generation":"4""#,
    );
    let pending = restore.notice(notice.as_bytes()).await.unwrap();
    assert!(pending.contains("RECONCILING"), "{pending}");
    let (status, pending) = http(game.clone(), &format!("{COMMANDS}/pending"), &listing, 1).await;
    assert_eq!(status, StatusCode::OK);
    assert!(pending.contains(&refused.to_string()));
    let tombstone_read = read.replace(operation, &refused.to_string());
    assert_eq!(
        http(
            game.clone(),
            &format!("{COMMANDS}/read"),
            &tombstone_read,
            1
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (_, reopened) = http(game.clone(), &format!("{COMMANDS}/read"), &read, 1).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&reopened).unwrap(),
        intent
    );

    let reaffirm = |raw: &str| {
        raw.replace(
            r#""recovery_generation":"1""#,
            r#""recovery_generation":"4""#,
        )
    };
    let lost_commit = reaffirm(&receipt).replace(&refused.to_string(), operation);
    for result in [
        reaffirm(&receipt),
        reaffirm(&sex_receipt),
        lost_commit.clone(),
        lost_commit,
    ] {
        assert_eq!(
            http(game.clone(), &receipt_path, &result, 1).await.0,
            StatusCode::OK
        );
    }
    assert!(
        restore
            .notice(notice.as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );
    assert_eq!(balance(&service, account).await, (1500, 0));
    db.close().await;
}

const PLACEMENT_WORLD: &str = "019c0000-0000-7000-8000-000000000001";
const PLACEMENT_CHANNEL: &str = "019c0000-0000-7000-8000-000000000002";

async fn placement_ready_route(pool: &PgPool, world: Uuid) {
    use oteryn_gameauth::{admission::route_revision, runtime};

    let channel: Uuid = PLACEMENT_CHANNEL.parse().unwrap();
    let host = "placement.example.test";
    let revision = route_revision(1, world, channel, host, 7172, host).unwrap();
    sqlx::query(
        "INSERT INTO game_channels(world_id,channel_id,channel_key,native_login_enabled,
         native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision)
         VALUES($1,$2,'alpha',true,$3,7172,$3,1,$4)",
    ).bind(world).bind(channel).bind(host).bind(&revision).execute(pool).await.unwrap();
    sqlx::query(
        "INSERT INTO native_scope_assignments(world_id,channel_id,assignment_epoch,ownership_generation,node_identity,assigned_at)
         VALUES($1,$2,1,1,$3,0)",
    ).bind(world).bind(channel).bind(host).execute(pool).await.unwrap();
    let at = current(pool).await;
    let raw = format!(
        r#"{{"contract_version":1,"operation":"ReportRuntimeStatusV1","source_authority":"game","world_id":"{world}","channel_id":"{channel}","node_id":"019c0000-0000-4000-8000-000000000004","assignment_epoch":"1","scope_ownership_generation":"1","source_revision":"1","decision_identity":"publication","ready":true,"published_at":"{at}","protocol_major":1,"transport_profile":1,"route_revision":"{revision}","runtime_observation_revision":"r1","ruleset_revision":"r1","content_revision":"r1","map_revision":"r1","world_policy_revision":"r1","offer_revision":"r1","observed_at":"{at}"}}"#,
    );
    let value = oteryn_internal_api::canonical::decode(raw.as_bytes(), 2048, 2).unwrap();
    let report = runtime::Report::decode(&value).unwrap();
    assert_eq!(
        runtime::ingest(pool, host, &report).await.unwrap(),
        "accepted"
    );
}

#[tokio::test]
async fn postgres_placement_conflicts_restore_and_settle_through_operator() {
    use crate::restore::operator::{Decision, Error as ReviewError, Operator, Recorded};
    use world_transfer::{Change, ConfirmedRequest, Flags, Sex, Store};

    const CHILD: &str = "PORTAL_TEST_PLACEMENT_CONFLICT_CHILD";
    const TEST: &str =
        "services::tests::postgres_placement_conflicts_restore_and_settle_through_operator";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("OTERYN_WALLET_ENABLED", "true")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let service = Services::new(db.pool.clone(), settings());
    let store = Store::new(
        service.clone(),
        Flags {
            world_transfer: true,
            sex_change: true,
        },
    );
    let game = router(service.clone(), identities());
    const RECEIPT: &str = "/internal/v2/game-auth/character-commands/receipt";
    let restore = restore_services(&service).with_services_exchange(true);
    let operator = Operator::new(db.pool.clone(), true);
    let staff = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale)
                 VALUES($1,'placement-review@example.test','test','active','en')",
    )
    .bind(staff)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
                 SELECT $1,id FROM roles WHERE key='game_master_senior'",
    )
    .bind(staff)
    .execute(&db.pool)
    .await
    .unwrap();

    const SOURCE: &str = "01934f10-7c02-7001-805b-3b1122334401";
    let source: Uuid = SOURCE.parse().unwrap();
    let destination = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO world_status(id,name,world_transfer_eligible)
                 VALUES($1,'Source',true),($2,'Destination',true)",
    )
    .bind(source)
    .bind(destination)
    .execute(&db.pool)
    .await
    .unwrap();

    let mut attempts = Vec::new();
    // Cover capture, release and the free command. The free command models the
    // pre-fix state with an alarm but no stored conflict receipt.
    for (index, committed) in [true, false, false].into_iter().enumerate() {
        let paid = index < 2;
        let payer = Uuid::now_v7();
        let character = Uuid::now_v7();
        let operation = Uuid::now_v7();
        seed(&service, payer, character, 1000).await;
        let token = format!("{:064x}", index + 1);
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            format!("__Host-oteryn_session={token}").parse().unwrap(),
        );
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                         idle_expires_at,absolute_expires_at,sudo_until,authorization_generation)
                     SELECT $1,id,repeat('a',64),'test',now()+interval '30 minutes',now()+interval '1 day',
                        now()+interval '5 minutes',native_security_generation FROM accounts WHERE id=$2")
            .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(payer).execute(&db.pool).await.unwrap();
        let change = if paid {
            Change::WorldTransfer {
                destination_world_id: destination,
            }
        } else {
            Change::SexChange {
                requested_sex: Sex::Female,
            }
        };
        let proof = recent(&db.pool, Some(payer), &headers).await.unwrap();
        store
            .issue(
                payer,
                ConfirmedRequest {
                    request_id: Uuid::now_v7(),
                    operation_id: operation,
                    character_id: character,
                    source_world_id: source,
                    change,
                    expected_character_revision: 8,
                    policy_revision: 1,
                    expires_at: 0,
                },
                &proof,
            )
            .await
            .unwrap();

        let command = if paid {
            wire::WORLD_TRANSFER
        } else {
            wire::SEX_CHANGE
        };
        let at = current(&db.pool).await;
        let rejected = |code: &str, generation: u64| {
            format!(
                r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV2","source_authority":"{COMMAND_AUTHORITY}","command":"{command}","operation_id":"{operation}","outcome":"REJECTED","result_code":"{code}","recovery_generation":"{generation}","decided_at":"{at}"}}"#
            )
        };
        let conflict = rejected("CHAR_CMD_OPERATION_CONFLICT", 3);
        let replacement = if committed {
            format!(
                r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV2","source_authority":"{COMMAND_AUTHORITY}","command":"{command}","operation_id":"{operation}","outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":"{character}","account_id":"{payer}","character_revision":"9","projection_epoch":"1","projection_revision":"2","from_world_id":"{source}","world_id":"{destination}","recovery_generation":"7","decided_at":"{at}"}}"#
            )
        } else {
            rejected("CHAR_CMD_CHARACTER_IN_SESSION", 7)
        };
        if paid {
            for _ in 0..2 {
                assert_eq!(
                    http(game.clone(), RECEIPT, &conflict, 1).await.0,
                    StatusCode::OK
                );
            }
            let stored: String = sqlx::query_scalar(
                "SELECT receipt_json FROM character_commands WHERE id=$1 AND state='TERMINAL'",
            )
            .bind(operation)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            assert_eq!(stored, conflict);
            assert_eq!(
                http(game.clone(), RECEIPT, &replacement, 1).await.0,
                StatusCode::CONFLICT
            );
        } else {
            sqlx::query(
                "INSERT INTO character_restore_queue(operation_id,account_id,reason)
                         VALUES($1,$2,'character_authority.operation_conflict')",
            )
            .bind(operation)
            .bind(payer)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        let review = operator
            .inspect(staff, 0, 10)
            .await
            .unwrap()
            .into_iter()
            .find(|review| review.operation_id == Some(operation))
            .unwrap();
        assert!(matches!(
            operator
                .record(staff, review.id, &review.version, Decision::Resolve)
                .await,
            Err(ReviewError::MissingEvidence)
        ));
        attempts.push((index, payer, operation, conflict, replacement, review.id));
    }

    // A held conflict predating the restored snapshot must still be eligible.
    let (_, first_notice) = restore_notice(5);
    assert!(
        restore
            .notice(first_notice.as_bytes())
            .await
            .unwrap()
            .contains(r#""outstanding":2"#)
    );
    for (index, _, _, conflict, _, _) in &attempts {
        let status = if *index == 2 {
            StatusCode::CONFLICT
        } else {
            StatusCode::OK
        };
        let evidence = if *index == 2 {
            conflict.clone()
        } else {
            conflict.replace(
                r#""recovery_generation":"3""#,
                r#""recovery_generation":"6""#,
            )
        };
        for _ in 0..2 {
            assert_eq!(http(game.clone(), RECEIPT, &evidence, 1).await.0, status);
        }
    }
    assert!(
        restore
            .notice(first_notice.as_bytes())
            .await
            .unwrap()
            .contains(r#""outstanding":2"#)
    );
    let (_, next_notice) = restore_notice(6);
    assert!(
        restore
            .notice(next_notice.as_bytes())
            .await
            .unwrap()
            .contains(r#""outstanding":3"#)
    );

    // A further restore can supersede a valid replacement before staff
    // action. The replacement after that restore still has the original
    // conflict as its evidence, even though it superseded a valid receipt.
    for (_, _, _, _, replacement, _) in &attempts {
        assert_eq!(
            http(game.clone(), RECEIPT, replacement, 1).await.0,
            StatusCode::OK
        );
    }
    let (_, review_notice) = restore_notice(8);
    assert!(
        restore
            .notice(review_notice.as_bytes())
            .await
            .unwrap()
            .contains(r#""outstanding":3"#)
    );

    for (index, payer, operation, _, replacement, id) in attempts {
        let replacement = replacement.replace(
            r#""recovery_generation":"7""#,
            r#""recovery_generation":"9""#,
        );
        for _ in 0..2 {
            assert_eq!(
                http(game.clone(), RECEIPT, &replacement, 1).await.0,
                StatusCode::OK
            );
        }
        let held = if index < 2 { (250, 750) } else { (1000, 0) };
        assert_eq!(balance(&service, payer).await, held);
        let review = operator
            .inspect(staff, 0, 10)
            .await
            .unwrap()
            .into_iter()
            .find(|review| review.id == id)
            .unwrap();
        assert!(review.releasable);
        for expected in [Recorded::Applied, Recorded::Replay] {
            assert_eq!(
                operator
                    .record(staff, review.id, &review.version, Decision::Resolve)
                    .await
                    .unwrap(),
                expected
            );
        }
        let (state, fenced, effects): (String, bool, i64) = sqlx::query_as(
            "SELECT o.state,o.fenced,(SELECT count(*) FROM wallet_operations
                                     WHERE id IN (o.capture_id,o.release_id))
             FROM character_placement_orders o WHERE o.operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        let committed = index == 0;
        assert_eq!(state, if committed { "COMMITTED" } else { "REFUSED" });
        assert_eq!(fenced, committed);
        assert_eq!(effects, i64::from(index < 2));
        assert_eq!(
            balance(&service, payer).await,
            (if committed { 250 } else { 1000 }, 0)
        );
    }
    for notice in [first_notice, next_notice, review_notice] {
        assert!(
            restore
                .notice(notice.as_bytes())
                .await
                .unwrap()
                .contains("ACKNOWLEDGED")
        );
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_placement_participates_in_shared_service_invariants() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let service = Services::new(db.pool.clone(), settings());
    let actor = Uuid::now_v7();
    let fresh = Uuid::now_v7();
    seed(&service, actor, fresh, 100).await;

    sqlx::query(
        "WITH legacy AS (
             INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
             SELECT uuidv7(),uuidv7(),uuidv7()::text,'ScheduleCharacterDeletion',$1,'{}','{}'
             FROM generate_series(1,8) RETURNING id
         ) INSERT INTO character_service_orders
              (operation_id,account_id,character_id,request_id,action_json,settlement_id,financial_state,intent_digest)
           SELECT id,$1,uuidv7(),uuidv7(),'{}',uuidv7(),'FREE',decode(repeat('00',32),'hex') FROM legacy",
    ).bind(actor).execute(&db.pool).await.unwrap();

    struct Accounts;
    impl commands::AccountStateReader for Accounts {
        async fn state(&self, _: Uuid) -> commands::AccountState {
            commands::AccountState::Eligible
        }
    }
    let commands = commands::Commands::new(
        db.pool.clone(),
        commands::Settings {
            enabled: true,
            transfer_enabled: true,
            source_authority: COMMAND_AUTHORITY.into(),
            ..Default::default()
        },
    );
    let mut placements = Vec::new();
    for (kind, expiry) in [(wire::WORLD_TRANSFER, 1), (wire::SEX_CHANGE, i64::MAX)] {
        let character = Uuid::now_v7();
        let operation = Uuid::now_v7();
        sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
                     VALUES($1,uuidv7(),$1::text,$2,$3,jsonb_build_object('character_id',$4::uuid)::text,'{}')")
            .bind(operation).bind(kind).bind(actor).bind(character).execute(&db.pool).await.unwrap();
        sqlx::query("INSERT INTO character_placement_requests
                      (operation_id,account_id,request_id,character_id,source_world_id,destination_world_id,
                       requested_sex,expected_character_revision,policy_revision,expires_at)
                     VALUES($1,$2,uuidv7(),$3,uuidv7(),
                       CASE WHEN $4='TransferCharacterWorld' THEN uuidv7() END,
                       CASE WHEN $4='ChangeCharacterSex' THEN 1 END,8,1,$5)")
            .bind(operation).bind(actor).bind(character).bind(kind).bind(expiry).execute(&db.pool).await.unwrap();

        // Exercise the ownership command's explicit conflict classification
        // before its publication trigger would reject a durable order fence.
        assert!(matches!(
            commands
                .enqueue(
                    &Accounts,
                    Uuid::now_v7(),
                    "test-placement-conflict",
                    commands::Intent::Transfer {
                        character_id: character,
                        from_account_id: actor,
                        to_account_id: Uuid::now_v7(),
                        purpose: commands::TransferPurpose::ListingEscrow,
                    }
                )
                .await,
            Err(Error::Conflict)
        ));
        sqlx::query(
            "INSERT INTO character_placement_orders(operation_id,character_id) VALUES($1,$2)",
        )
        .bind(operation)
        .bind(character)
        .execute(&db.pool)
        .await
        .unwrap();
        placements.push((operation, character));
    }
    // Neither family's eight/two requests alone would exhaust the shared budget.
    assert!(matches!(
        service.request_rename_fixture(actor, rename(fresh)).await,
        Err(Error::BacklogFull)
    ));

    let (op, character) = placements[0];
    sqlx::query(
        "INSERT INTO character_restore_queue(operation_id,account_id,reason)
                 VALUES($1,$2,'character_authority.operation_conflict')",
    )
    .bind(op)
    .bind(actor)
    .execute(&db.pool)
    .await
    .unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    assert_eq!(
        super::operator::counts(&mut tx).await.unwrap(),
        [10, 1, 0, 1, 0]
    );
    tx.rollback().await.unwrap();

    sqlx::query("UPDATE character_commands SET state='TERMINAL',receipt_json=$2 WHERE id=$1")
        .bind(op)
        .bind(r#"{"outcome":"COMMITTED","recovery_generation":"1"}"#)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE character_placement_orders SET state='COMMITTED',character_revision=9,fenced=false WHERE operation_id=$1")
        .bind(op).execute(&db.pool).await.unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    assert!(awaiting_projection(&mut tx, character, 8).await.unwrap());
    assert!(!awaiting_projection(&mut tx, character, 9).await.unwrap());
    tx.rollback().await.unwrap();
    db.close().await;
}

async fn stage_placement_projection(
    service: &Services,
    account: Uuid,
    character: Uuid,
    world: Uuid,
    epoch: u64,
    revision: u64,
    character_revision: u64,
) {
    let at = current(&service.pool).await;
    let projection = snapshot(
        account,
        character,
        revision,
        character_revision,
        "ACTIVE",
        None,
        at,
    )
    .replace("01934f10-7c02-7001-805b-3b1122334401", &world.to_string())
    .replace(
        r#""projection_epoch":"1""#,
        &format!(r#""projection_epoch":"{epoch}""#),
    );
    service.ingest(projection.as_bytes(), false).await.unwrap();
    service.ingest(format!(r#"{{"contract_version":2,"operation":"PublishCharacterServiceWatermarkV2","source_authority":"{PROJECTION_AUTHORITY}","projection_epoch":"{epoch}","complete_through":"{at}","observed_at":"{at}"}}"#).as_bytes(), true).await.unwrap();
    sqlx::query(
        "UPDATE account_characters SET world_id=$1 WHERE account_id=$2 AND character_id=$3",
    )
    .bind(world)
    .bind(account)
    .bind(character)
    .execute(&service.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE account_character_snapshots SET projection_epoch=$2 WHERE account_id=$1")
        .bind(account)
        .bind(epoch.to_string())
        .execute(&service.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE account_character_feed SET complete_through=$1,observed_at=$1,updated_at=now(),
         watermark_epoch=$2,source_authority='lcfa'",
    )
    .bind(i64::try_from(at).unwrap())
    .bind(epoch.to_string())
    .execute(&service.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn postgres_placement_clearance_after_compensated_transfer_chain() {
    use world_transfer::{Change, ConfirmedRequest, Flags, Store};

    const TEST: &str =
        "services::tests::postgres_placement_clearance_after_compensated_transfer_chain";
    const CHILD: &str = "PORTAL_TEST_PLACEMENT_CHAIN_CHILD";
    let worlds: [Uuid; 3] =
        [1u128, 2, 3].map(|n| Uuid::from_u128(0x019c0000_0000_7000_8000_000000000010 + n));
    let [a, b, c] = worlds;
    if std::env::var_os(CHILD).is_none() {
        let scopes: Vec<_> = worlds
            .iter()
            .map(|world| format!("{world}/{PLACEMENT_CHANNEL}"))
            .collect();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED", "true")
            .env(
                "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES",
                serde_json::json!({ "placement.example.test": scopes }).to_string(),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PostgreSQL test database required");
    let service = Services::new(db.pool.clone(), settings());
    let store = Store::new(
        service.clone(),
        Flags {
            world_transfer: true,
            sex_change: false,
        },
    );
    for world in worlds {
        sqlx::query("INSERT INTO world_status(id,name,world_transfer_eligible) VALUES($1,$2,true)")
            .bind(world)
            .bind(world.to_string())
            .execute(&db.pool)
            .await
            .unwrap();
        placement_ready_route(&db.pool, world).await;
    }

    let cases: &[(&str, &[bool], Uuid, bool)] = &[
        ("both compensated", &[true, true], a, true),
        ("single compensated", &[true], a, true),
        ("first survives", &[false, true], b, true),
        ("last survives", &[true, false], c, true),
        ("placement mismatch", &[true, true], b, false),
    ];
    let mut attempts = Vec::new();
    for &(case, compensated, world, allowed) in cases {
        let account = Uuid::now_v7();
        let character = Uuid::now_v7();
        seed(&service, account, character, 2_000).await;
        let token = format!("{}{}", account.simple(), character.simple());
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                 idle_expires_at,absolute_expires_at,sudo_until,authorization_generation)
             SELECT $1,id,repeat('a',64),'test',now()+interval '30 minutes',now()+interval '1 day',
                    now()+interval '5 minutes',native_security_generation FROM accounts WHERE id=$2",
        ).bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account)
            .execute(&db.pool).await.unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "cookie",
            format!("__Host-oteryn_session={token}").parse().unwrap(),
        );
        let proof = super::browser::recent(&db.pool, Some(account), &headers)
            .await
            .unwrap();
        let mut receipts = Vec::new();
        for (index, (&lost, route)) in compensated.iter().zip(worlds.windows(2)).enumerate() {
            let (source, destination) = (route[0], route[1]);
            let operation = Uuid::now_v7();
            let character_revision = 9 + index as u64;
            stage_placement_projection(
                &service,
                account,
                character,
                source,
                1,
                2 + index as u64,
                character_revision - 1,
            )
            .await;
            store
                .issue(
                    account,
                    ConfirmedRequest {
                        request_id: Uuid::now_v7(),
                        operation_id: operation,
                        character_id: character,
                        source_world_id: source,
                        change: Change::WorldTransfer {
                            destination_world_id: destination,
                        },
                        expected_character_revision: character_revision - 1,
                        policy_revision: 1,
                        expires_at: current(&db.pool).await + 300,
                    },
                    &proof,
                )
                .await
                .unwrap();
            let at = current(&db.pool).await;
            let projection_revision = 3 + index as u64;
            let command = wire::WORLD_TRANSFER;
            let committed = format!(
                r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV2","source_authority":"{COMMAND_AUTHORITY}","command":"{command}","operation_id":"{operation}","outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":"{character}","account_id":"{account}","character_revision":"{character_revision}","projection_epoch":"1","projection_revision":"{projection_revision}","from_world_id":"{source}","world_id":"{destination}","recovery_generation":"1","decided_at":"{at}"}}"#,
            );
            service.receive(committed.as_bytes()).await.unwrap();
            let replacement = if lost {
                format!(
                    r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV2","source_authority":"{COMMAND_AUTHORITY}","command":"{command}","operation_id":"{operation}","outcome":"REJECTED","result_code":"CHAR_CMD_INTENT_EXPIRED","recovery_generation":"2","decided_at":"{at}"}}"#,
                )
            } else {
                committed.replace(
                    r#""recovery_generation":"1""#,
                    r#""recovery_generation":"2""#,
                )
            };
            receipts.push((operation, replacement));
        }
        attempts.push((
            case,
            compensated,
            account,
            character,
            world,
            allowed,
            receipts,
            proof,
        ));
    }

    let restore = restore_exchange(&db.pool).with_services_exchange(true);
    let (_, notice) = restore_notice(1);
    assert!(
        restore
            .notice(notice.as_bytes())
            .await
            .unwrap()
            .contains("RECONCILING")
    );
    for (_, _, _, _, _, _, receipts, _) in &attempts {
        for (_, replacement) in receipts.iter().rev() {
            service.receive(replacement.as_bytes()).await.unwrap();
        }
    }
    assert!(
        restore
            .notice(notice.as_bytes())
            .await
            .unwrap()
            .contains("ACKNOWLEDGED")
    );

    for (case, compensated, account, character, world, allowed, receipts, proof) in attempts {
        let character_revision = match compensated {
            [true, false] => 10,
            [false, true] => 9,
            _ => 8,
        };
        stage_placement_projection(
            &service,
            account,
            character,
            world,
            2,
            1,
            character_revision,
        )
        .await;
        let expected_coins = 2_000 - 750 * compensated.iter().filter(|&&lost| !lost).count() as i64;
        assert_eq!(
            balance(&service, account).await,
            (expected_coins, 0),
            "{case}"
        );
        let rename_result = service
            .request_rename_fixture(account, rename(character))
            .await;
        assert!(
            matches!(rename_result, Err(Error::Unavailable)),
            "{case}: {rename_result:?}"
        );

        // World-transfer issuance reconciles the placement chain under the
        // publication lock and commits clearance with the new command.
        let result = store
            .issue(
                account,
                ConfirmedRequest {
                    request_id: Uuid::now_v7(),
                    operation_id: Uuid::now_v7(),
                    character_id: character,
                    source_world_id: world,
                    change: Change::WorldTransfer {
                        destination_world_id: if world == a { b } else { a },
                    },
                    expected_character_revision: character_revision,
                    policy_revision: 1,
                    expires_at: current(&db.pool).await + 300,
                },
                &proof,
            )
            .await;
        if allowed {
            assert!(result.is_ok(), "{case}: {result:?}");
        } else {
            assert!(matches!(result, Err(Error::Conflict)), "{case}: {result:?}");
        }
        for (operation, _) in receipts {
            let fenced: bool = sqlx::query_scalar(
                "SELECT fenced FROM character_placement_orders WHERE operation_id=$1",
            )
            .bind(operation)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            assert_eq!(fenced, !allowed, "{case}: {operation}");
        }
    }
    db.close().await;
}

const DELETION_RECEIPT_PATH: &str = "/internal/v2/game-auth/character-commands/receipt";
const DELETION_STATE_PATH: &str = "/internal/v2/game-auth/character-services/state";

struct DeletionBrowser {
    account: Uuid,
    character: String,
    csrf: String,
    headers: axum::http::HeaderMap,
}

impl DeletionBrowser {
    async fn new(services: &Services, account: Uuid, character: Uuid) -> Self {
        let token = format!("{account}{character}").replace('-', "");
        let csrf = "b".repeat(64);
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until,authorization_generation)
            VALUES ($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day',now()+interval '5 minutes',1)")
            .bind(Sha256::digest(token.as_bytes()).to_vec())
            .bind(account).bind(&csrf).execute(&services.pool).await.unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "cookie",
            format!("__Host-oteryn_session={token}").parse().unwrap(),
        );
        Self {
            account,
            character: character.to_string(),
            csrf,
            headers,
        }
    }

    async fn page(&self, services: &Services) -> (StatusCode, String) {
        let response = browser::show_with(
            services,
            Some(self.account),
            &self.character,
            "en",
            self.csrf.clone(),
            true,
        )
        .await;
        let status = response.status();
        let html = to_bytes(response.into_body(), 65536).await.unwrap();
        (status, String::from_utf8(html.to_vec()).unwrap())
    }

    async fn form(&self, services: &Services, action: &str) -> Vec<(String, String)> {
        let (status, page) = self.page(services).await;
        assert_eq!(status, StatusCode::OK);
        let marker = format!("name=\"action\" value=\"{action}\"");
        let form = page
            .split("</form>")
            .find(|form| form.contains(&marker))
            .unwrap();
        let form = form.rsplit("<form ").next().unwrap();
        form.split("name=\"")
            .skip(1)
            .filter_map(|field| {
                let (name, rest) = field.split_once('"')?;
                let value = rest.strip_prefix(" value=\"")?.split_once('"')?.0;
                Some((name.to_owned(), value.to_owned()))
            })
            .collect()
    }

    async fn submit(&self, services: &Services, fields: Vec<(String, String)>) -> StatusCode {
        let proof = recent(&services.pool, Some(self.account), &self.headers)
            .await
            .unwrap();
        browser::submit_with(
            services,
            Some(self.account),
            &self.character,
            "en",
            Some(proof),
            fields,
        )
        .await
        .status()
    }
}

async fn deletion_command(services: &Services, account: Uuid) -> commands::CommandStatus {
    let (operation_id, command, intent_json, receipt_json) = sqlx::query_as(
        "SELECT id,command,intent_json,receipt_json FROM character_commands WHERE account_id=$1 ORDER BY source_revision DESC LIMIT 1",
    ).bind(account).fetch_one(&services.pool).await.unwrap();
    commands::CommandStatus {
        operation_id,
        command,
        intent_json,
        receipt_json,
    }
}

#[tokio::test]
async fn postgres_deletion_confirmation_refuses_changed_name_or_revision() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let services = Services::new(db.pool.clone(), settings());
    let (account, character) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&services, account, character, 0).await;
    let browser = DeletionBrowser::new(&services, account, character).await;
    let form = browser.form(&services, "schedule").await;
    let at = current(&db.pool).await;
    let changed = snapshot(account, character, 2, 9, "ACTIVE", None, at);
    assert_eq!(
        http(
            router(services.clone(), identities()),
            DELETION_STATE_PATH,
            &changed,
            2
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(browser.submit(&services, form).await, StatusCode::CONFLICT);

    let form = browser.form(&services, "schedule").await;
    let changed =
        snapshot(account, character, 3, 9, "ACTIVE", None, at).replace("Aldric", "Aldric Vale");
    assert_eq!(
        http(
            router(services.clone(), identities()),
            DELETION_STATE_PATH,
            &changed,
            2
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(browser.submit(&services, form).await, StatusCode::CONFLICT);
    let mut forged = browser.form(&services, "schedule").await;
    forged
        .iter_mut()
        .find(|(key, _)| key == "request_id")
        .unwrap()
        .1 = Uuid::now_v7().to_string();
    assert_eq!(
        browser.submit(&services, forged).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_commands")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );

    let fresh = browser.form(&services, "schedule").await;
    assert_eq!(
        browser.submit(&services, fresh.clone()).await,
        StatusCode::ACCEPTED
    );
    let command = deletion_command(&services, account).await;
    assert!(
        command
            .intent_json
            .contains("\"expected_character_revision\":\"9\"")
    );
    assert_eq!(browser.submit(&services, fresh).await, StatusCode::ACCEPTED);
    assert_eq!(
        deletion_command(&services, account).await.operation_id,
        command.operation_id
    );
    let now = current(&db.pool).await;
    let app = router(services.clone(), identities());
    let scheduled = receipt(&command, true, 1);
    assert_eq!(
        http(app.clone(), DELETION_RECEIPT_PATH, &scheduled, 1)
            .await
            .0,
        StatusCode::OK
    );
    let pending = |projection, root| {
        snapshot(
            account,
            character,
            projection,
            root,
            "DELETION_PENDING",
            Some((command.operation_id, now - 1, now + 120)),
            now,
        )
        .replace("Aldric", "Aldric Vale")
    };
    assert_eq!(
        http(app.clone(), DELETION_STATE_PATH, &pending(4, 10), 2)
            .await
            .0,
        StatusCode::OK
    );
    let stale_cancel = browser.form(&services, "cancel").await;
    assert_eq!(
        http(app, DELETION_STATE_PATH, &pending(5, 11), 2).await.0,
        StatusCode::OK
    );
    assert_eq!(
        browser.submit(&services, stale_cancel).await,
        StatusCode::CONFLICT
    );
    let cancel = browser.form(&services, "cancel").await;
    assert_eq!(
        browser.submit(&services, cancel).await,
        StatusCode::ACCEPTED
    );
    let cancel = deletion_command(&services, account).await;
    assert!(
        cancel
            .intent_json
            .contains("\"expected_character_revision\":\"11\"")
    );
    assert!(cancel.intent_json.contains(&format!(
        "\"deletion_operation_id\":\"{}\"",
        command.operation_id
    )));
    db.close().await;
}

#[tokio::test]
async fn postgres_deletion_in_session_refusal_comes_from_game_receipt() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let services = Services::new(db.pool.clone(), settings());
    let (account, character) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&services, account, character, 0).await;
    let browser = DeletionBrowser::new(&services, account, character).await;
    let form = browser.form(&services, "schedule").await;
    // LCFA availability is not an offline fence for deletion.
    sqlx::query("UPDATE account_characters SET availability='UNAVAILABLE' WHERE character_id=$1")
        .bind(character)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(browser.submit(&services, form).await, StatusCode::ACCEPTED);
    let command = deletion_command(&services, account).await;
    let raw = include_str!("fixtures/deletion/schedule-in-session-receipt.json").replace(
        "0192a000-0000-7000-8000-000000000001",
        &command.operation_id.to_string(),
    );
    let app = router(services.clone(), identities());
    assert_eq!(
        http(app.clone(), DELETION_RECEIPT_PATH, &raw, 1).await.0,
        StatusCode::OK
    );
    assert_eq!(
        http(app, DELETION_RECEIPT_PATH, &raw, 1).await.0,
        StatusCode::OK
    );
    let (_, page) = browser.page(&services).await;
    assert!(page.contains("The game reported that this character was in session."));
    assert!(page.contains("value=\"schedule\""));
    db.close().await;
}

#[tokio::test]
async fn postgres_deletion_terminal_state_requires_the_game_tombstone() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let services = Services::new(db.pool.clone(), settings());
    let (account, character) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&services, account, character, 0).await;
    let browser = DeletionBrowser::new(&services, account, character).await;
    let form = browser.form(&services, "schedule").await;
    assert_eq!(browser.submit(&services, form).await, StatusCode::ACCEPTED);
    let command = deletion_command(&services, account).await;
    let app = router(services.clone(), identities());
    let now = current(&db.pool).await;
    let raw = receipt(&command, true, 1);
    assert_eq!(
        http(app.clone(), DELETION_RECEIPT_PATH, &raw, 1).await.0,
        StatusCode::OK
    );
    let pending = snapshot(
        account,
        character,
        2,
        9,
        "DELETION_PENDING",
        Some((command.operation_id, now - 60, now - 1)),
        now,
    );
    assert_eq!(
        http(app.clone(), DELETION_STATE_PATH, &pending, 2).await.0,
        StatusCode::OK
    );
    let (status, page) = browser.page(&services).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Deletion is still pending in the game."));
    assert_eq!(
        services.deletion_outcomes(account, "en").await.unwrap()[0].outcome,
        "Confirmed by the game"
    );
    let tombstone = include_str!("fixtures/deletion/finalized-state.json")
        .replace(
            "0192a000-0000-7000-8000-000000000001",
            &command.operation_id.to_string(),
        )
        .replace(
            "01934f10-7c04-7001-805b-3b1122334401",
            &character.to_string(),
        )
        .replace("0190f2a1-3b4c-7d5e-8f60-718293a4b5c6", &account.to_string());
    assert_eq!(
        http(app, DELETION_STATE_PATH, &tombstone, 2).await.0,
        StatusCode::OK
    );
    assert_eq!(
        services.deletion_outcomes(account, "en").await.unwrap()[0].outcome,
        "Deletion finalized"
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_deletion_restore_fences_fresh_schedule_keeps_cancel_and_retains_original_binding()
{
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let services = Services::new(db.pool.clone(), settings());
    let (account, character) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&services, account, character, 0).await;
    let browser = DeletionBrowser::new(&services, account, character).await;
    let form = browser.form(&services, "schedule").await;
    assert_eq!(
        browser.submit(&services, form.clone()).await,
        StatusCode::ACCEPTED
    );
    let command = deletion_command(&services, account).await;
    let app = router(services.clone(), identities());
    let raw = receipt(&command, true, 3);
    assert_eq!(
        http(app.clone(), DELETION_RECEIPT_PATH, &raw, 1).await.0,
        StatusCode::OK
    );

    let (other, other_character) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&services, other, other_character, 0).await;
    let other_browser = DeletionBrowser::new(&services, other, other_character).await;
    let fresh = other_browser.form(&services, "schedule").await;
    let (pending_account, pending_character) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&services, pending_account, pending_character, 0).await;
    let pending_browser = DeletionBrowser::new(&services, pending_account, pending_character).await;
    let now = current(&db.pool).await;
    let pending = snapshot(
        pending_account,
        pending_character,
        2,
        9,
        "DELETION_PENDING",
        Some((Uuid::now_v7(), now - 1, now + 120)),
        now,
    );
    assert_eq!(
        http(app.clone(), DELETION_STATE_PATH, &pending, 2).await.0,
        StatusCode::OK
    );
    let cancel = pending_browser.form(&services, "cancel").await;
    let notice = service_restore_notice();
    let restore = restore_services(&services);
    restore.notice(notice.as_bytes()).await.unwrap();
    assert_eq!(
        other_browser.submit(&services, fresh.clone()).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(browser.submit(&services, form).await, StatusCode::ACCEPTED);
    assert_eq!(
        http(app.clone(), DELETION_RECEIPT_PATH, &raw, 1).await.0,
        StatusCode::CONFLICT
    );
    let list = format!(
        r#"{{"contract_version":2,"operation":"ListPendingCharacterCommandsV2","source_authority":"{COMMAND_AUTHORITY}","after_source_revision":"0","after_operation_id":"00000000-0000-0000-0000-000000000000","max_entries":32}}"#,
    );
    let read = format!(
        r#"{{"contract_version":2,"operation":"ReadCharacterCommandIntentV2","source_authority":"{COMMAND_AUTHORITY}","issuer_authority":"{}","command":"{}","operation_id":"{}"}}"#,
        commands::ISSUER,
        wire::SCHEDULE,
        command.operation_id,
    );
    let (status, pending) = http(
        app.clone(),
        "/internal/v2/game-auth/character-commands/pending",
        &list,
        1,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(pending.contains(&command.operation_id.to_string()));
    assert_eq!(
        http(
            app.clone(),
            "/internal/v2/game-auth/character-commands/read",
            &read,
            1
        )
        .await,
        (StatusCode::OK, command.intent_json.clone())
    );
    assert!(restore.queue().await.unwrap().iter().any(|row| {
        row.operation_id == Some(command.operation_id)
            && row.reason == "character_authority.command_receipt_lost_to_restore"
    }));
    let reopened = deletion_command(&services, account).await;
    assert_eq!(reopened.operation_id, command.operation_id);
    assert_eq!(reopened.intent_json, command.intent_json);
    assert!(reopened.receipt_json.is_none());
    // Model a qualified resolution of the original operation, then acknowledge
    // the notice. This still supplies no protocol proof for a fresh deletion.
    let replacement = receipt(&command, false, 4);
    assert_eq!(
        http(app, DELETION_RECEIPT_PATH, &replacement, 1).await.0,
        StatusCode::OK
    );
    restore.notice(notice.as_bytes()).await.unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT acknowledged_at IS NOT NULL FROM character_restore_notices"
        )
        .fetch_one(&db.pool)
        .await
        .unwrap()
    );
    // Replayed feed coverage alone cannot qualify fresh v2 command execution.
    sqlx::query("UPDATE account_character_feed SET updated_at=clock_timestamp()")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE character_service_feed SET updated_at=clock_timestamp()")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        other_browser.submit(&services, fresh).await,
        StatusCode::SERVICE_UNAVAILABLE
    );

    // GAME-CHAR-DELETION-V1 (Game PR #3898): Game may commit a cancel bound to
    // the exact retained pending schedule in the current recovery generation,
    // so the restored scope keeps the owner's cancel available.
    assert!(
        pending_browser
            .page(&services)
            .await
            .1
            .contains("value=\"cancel\"")
    );
    assert_eq!(
        pending_browser.submit(&services, cancel).await,
        StatusCode::ACCEPTED
    );
    let cancelled = deletion_command(&services, pending_account).await;
    assert_eq!(cancelled.command, wire::CANCEL);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_commands")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        2
    );
    // The committed cancel receipt in the current generation is accepted as
    // terminal, not held as lost to restore.
    let app = router(services.clone(), identities());
    assert_eq!(
        http(app, DELETION_RECEIPT_PATH, &receipt(&cancelled, true, 4), 1)
            .await
            .0,
        StatusCode::OK
    );
    assert!(
        deletion_command(&services, pending_account)
            .await
            .receipt_json
            .is_some()
    );
    assert!(
        !restore
            .queue()
            .await
            .unwrap()
            .iter()
            .any(|row| { row.operation_id == Some(cancelled.operation_id) })
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_deletion_cancel_submitted_before_deadline_settles_after_it() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let services = Services::new(db.pool.clone(), settings());
    let (account, character) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&services, account, character, 0).await;
    let browser = DeletionBrowser::new(&services, account, character).await;
    let app = router(services.clone(), identities());
    let now = current(&db.pool).await;
    let effective = now + 120;
    let pending = snapshot(
        account,
        character,
        2,
        9,
        "DELETION_PENDING",
        Some((Uuid::now_v7(), now - 1, effective)),
        now,
    );
    assert_eq!(
        http(app.clone(), DELETION_STATE_PATH, &pending, 2).await.0,
        StatusCode::OK
    );
    let cancel = browser.form(&services, "cancel").await;
    assert_eq!(
        browser.submit(&services, cancel).await,
        StatusCode::ACCEPTED
    );
    let command = deletion_command(&services, account).await;
    assert_eq!(command.command, wire::CANCEL);
    // Game decides a cancel submitted before the deadline even when its
    // decision lands after it; Platform accepts that committed receipt.
    let late = receipt(&command, true, 3).replace(
        "\"decided_at\":\"1790000002\"",
        &format!("\"decided_at\":\"{}\"", effective + 60),
    );
    assert_eq!(
        http(app, DELETION_RECEIPT_PATH, &late, 1).await.0,
        StatusCode::OK
    );
    assert_eq!(
        deletion_command(&services, account).await.receipt_json,
        Some(late)
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_deletion_browser_and_exchange_are_default_off() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let enabled = Services::new(db.pool.clone(), settings());
    let disabled = Services::new(db.pool.clone(), Settings::default());
    let (account, character) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&enabled, account, character, 0).await;
    let browser = DeletionBrowser::new(&enabled, account, character).await;
    let form = browser.form(&enabled, "schedule").await;
    assert_eq!(browser.page(&disabled).await.0, StatusCode::NOT_FOUND);
    assert_eq!(browser.submit(&disabled, form).await, StatusCode::NOT_FOUND);
    let raw = include_str!("fixtures/deletion/schedule-in-session-receipt.json");
    assert_eq!(
        http(
            router(disabled, identities()),
            DELETION_RECEIPT_PATH,
            raw,
            1
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_commands")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_game_rename_cooldown_blocks_fresh_issuance_after_projection_catches_up() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PostgreSQL required for rename cooldown");
    let service = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&service, account, character, 200).await;

    let command = service
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    let decided = current(&db.pool).await;
    let raw = receipt(&command, true, 1).replace("1790000002", &decided.to_string());
    service.receive(raw.as_bytes()).await.unwrap();
    service.receive(raw.as_bytes()).await.unwrap();
    service
        .ingest(
            snapshot(account, character, 2, 9, "ACTIVE", None, decided).as_bytes(),
            false,
        )
        .await
        .unwrap();

    assert!(matches!(
        service
            .request_rename_fixture(account, rename(character))
            .await,
        Err(Error::Conflict)
    ));
    assert_eq!(balance(&service, account).await, (130, 0));
    db.close().await;
}

#[tokio::test]
async fn postgres_game_rename_session_refusal_comes_from_game_receipt() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PostgreSQL required for rename receipt");
    let service = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&service, account, character, 100).await;
    let command = service
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    assert_eq!(balance(&service, account).await, (30, 70));

    let raw = receipt(&command, false, 1)
        .replace("CHAR_CMD_INTENT_EXPIRED", "CHAR_CMD_CHARACTER_IN_SESSION");
    let response = http(
        router(service.clone(), identities()),
        "/internal/v2/game-auth/character-commands/receipt",
        &raw,
        1,
    )
    .await;
    assert_eq!(response.0, StatusCode::OK);
    assert_eq!(balance(&service, account).await, (100, 0));
    let page = browser::show_with(
        &service,
        Some(account),
        &character.to_string(),
        "en",
        String::new(),
        true,
    )
    .await;
    let body = axum::body::to_bytes(page.into_body(), 256 * 1024)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&body).contains("The game reported an active character session.")
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_game_rename_stale_confirmation_refuses_without_an_order() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PostgreSQL required for rename confirmation");
    let service = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&service, account, character, 100).await;
    let token = "a".repeat(64);
    let hash = Sha256::digest(token.as_bytes()).to_vec();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until,authorization_generation) VALUES ($1,$2,repeat('b',64),'test',now()+interval '30 minutes',now()+interval '1 day',now()+interval '5 minutes',1)")
        .bind(hash).bind(account).execute(&db.pool).await.unwrap();
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "cookie",
        format!("__Host-oteryn_session={token}").parse().unwrap(),
    );
    let proof = recent(&db.pool, Some(account), &headers).await.unwrap();

    let fields = vec![
        ("_csrf".into(), "b".repeat(64)),
        ("request_id".into(), Uuid::now_v7().to_string()),
        ("action".into(), "rename".into()),
        ("requested_name".into(), "Aldric Vale".into()),
        ("confirmed_name".into(), "Aldric".into()),
        ("confirmed_revision".into(), "8".into()),
        ("confirm".into(), "yes".into()),
        ("accepted_price".into(), "70".into()),
    ];
    let at = current(&db.pool).await;
    let updated =
        snapshot(account, character, 2, 9, "ACTIVE", None, at).replace("Aldric", "Aldric Hill");
    service.ingest(updated.as_bytes(), false).await.unwrap();
    let response = browser::submit_with(
        &service,
        Some(account),
        &character.to_string(),
        "en",
        Some(proof),
        fields,
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_no_service_issuance(&service, account).await;
    db.close().await;
}

#[tokio::test]
async fn postgres_game_rename_surviving_receipt_keeps_original_generation_and_hold() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PostgreSQL required for rename restore");
    let service = Services::new(db.pool.clone(), settings());
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    seed(&service, account, character, 100).await;
    let command = service
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    let other = Uuid::now_v7();
    seed(&service, account, other, 0).await;
    let raw = receipt(&command, true, 1);
    let (_, notice) = restore_notice(1);
    restore_exchange(&db.pool)
        .notice(notice.as_bytes())
        .await
        .unwrap();

    assert_eq!(balance(&service, account).await, (30, 70));
    let app = router(service.clone(), identities());
    for _ in 0..2 {
        assert_eq!(
            http(
                app.clone(),
                "/internal/v2/game-auth/character-commands/receipt",
                &raw,
                1
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
    }
    assert_eq!(balance(&service, account).await, (30, 70));
    let evidence: Vec<(String, String)> = sqlx::query_as(
        "SELECT receipt_json,recovery_generation FROM character_restore_receipts
         WHERE operation_id=$1 AND superseded_at IS NOT NULL",
    )
    .bind(command.operation_id)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(evidence, vec![(raw, format!("{:020}", 1))]);
    sqlx::raw_sql(
        "UPDATE character_service_feed SET updated_at=clock_timestamp();
         UPDATE account_character_feed SET updated_at=clock_timestamp();",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert!(matches!(
        service.request_rename_fixture(account, rename(other)).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(balance(&service, account).await, (30, 70));
    db.close().await;
}

#[tokio::test]
async fn postgres_v2_restore_retry_requires_the_services_exchange() {
    use crate::restore::{self, PATH};
    const PENDING: &str = "/internal/v2/game-auth/character-commands/pending";
    const READ: &str = "/internal/v2/game-auth/character-commands/read";
    const RECEIPT: &str = "/internal/v2/game-auth/character-commands/receipt";
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL fixture required");
    let service = Services::new(db.pool.clone(), settings());
    let (account, character) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&service, account, character, 100).await;
    let command = service
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    let notice = include_str!("../restore/fixtures/notice.json")
        .replace("oteryn-game-eu1", COMMAND_AUTHORITY);
    let restore_settings = restore::Settings {
        enabled: true,
        source_authority: COMMAND_AUTHORITY.into(),
        exchange_available: true,
        ..restore::Settings::default()
    };
    let commands = commands::Settings {
        enabled: true,
        source_authority: COMMAND_AUTHORITY.into(),
        ..commands::Settings::default()
    };
    let peers = Arc::new(
        IdentityMap::new(vec![
            Binding {
                identity: Identity::spki_sha256([1; 32]),
                group: commands::GROUP.into(),
            },
            Binding {
                identity: Identity::spki_sha256([2; 32]),
                group: restore::GROUP.into(),
            },
        ])
        .unwrap(),
    );
    let mount = |exchange_enabled, notices_enabled| {
        router_with_restore(
            Services::new(
                db.pool.clone(),
                Settings {
                    exchange_enabled,
                    ..settings()
                },
            ),
            restore::Settings {
                enabled: notices_enabled,
                ..restore_settings.clone()
            },
            None,
            None,
            commands.clone(),
            peers.clone(),
        )
    };
    let on = mount(true, true).await;
    assert_eq!(
        http(on.clone(), RECEIPT, &receipt(&command, true, 3), 1)
            .await
            .0,
        StatusCode::OK
    );
    let progress = http(on.clone(), PATH, &notice, 2).await;
    assert_eq!(progress.0, StatusCode::OK);
    assert!(progress.1.contains("RECONCILING"));
    let read = format!(
        "{{\"contract_version\":2,\"operation\":\"ReadCharacterCommandIntentV2\",\"source_authority\":\"{COMMAND_AUTHORITY}\",\"issuer_authority\":\"{}\",\"command\":\"RenameCharacter\",\"operation_id\":\"{}\"}}",
        commands::ISSUER,
        command.operation_id,
    );
    let replacement = receipt(&command, true, 4);
    let off = mount(false, true).await;
    for (path, body) in [
        (PENDING, list(2).as_str()),
        (READ, &read),
        (RECEIPT, &replacement),
    ] {
        assert_eq!(
            http(off.clone(), path, body, 1).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(
        http(off.clone(), PATH, &notice, 1).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http(off.clone(), PATH, "{}", 2).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        http(mount(true, false).await, PATH, &notice, 2).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let v1_only = restore::router(
        restore::Restore::new(db.pool.clone(), restore_settings.clone()),
        commands.clone(),
        peers.clone(),
    );
    let (first, duplicate, bare) = tokio::join!(
        http(off.clone(), PATH, &notice, 2),
        http(off, PATH, &notice, 2),
        http(v1_only, PATH, &notice, 2),
    );
    assert_eq!(
        [first, duplicate, bare],
        std::array::from_fn(|_| { (StatusCode::SERVICE_UNAVAILABLE, String::new()) })
    );
    let queue = restore::Restore::new(db.pool.clone(), restore_settings.clone())
        .queue()
        .await
        .unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(
        queue[0].reason,
        "character_authority.restore_notice_exchange_unavailable"
    );
    assert_eq!(balance(&service, account).await, (30, 0));
    assert_eq!(
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM character_restore_notices WHERE acknowledged_at IS NULL),
                    (SELECT count(*) FROM character_restore_reopens WHERE new_receipt_id IS NULL),
                    (SELECT count(*) FROM character_restore_receipts)",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        (1, 1, 1)
    );
    let revived = mount(true, true).await;
    assert_eq!(http(revived.clone(), PATH, &notice, 2).await, progress);
    let pending = http(revived.clone(), PENDING, &list(2), 1).await;
    assert_eq!(pending.0, StatusCode::OK);
    assert!(pending.1.contains(&command.operation_id.to_string()));
    assert_eq!(
        http(revived.clone(), READ, &read, 1).await.0,
        StatusCode::OK
    );
    assert_eq!(
        http(revived, RECEIPT, &replacement, 1).await.0,
        StatusCode::OK
    );
    let completed = http(mount(false, true).await, PATH, &notice, 2).await;
    assert_eq!(completed.0, StatusCode::OK);
    assert!(completed.1.contains("ACKNOWLEDGED"));
    assert_eq!(balance(&service, account).await, (30, 0));
    db.close().await;
}

#[tokio::test]
async fn postgres_staff_view_needs_a_live_active_and_free_character() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let service = Services::new(db.pool.clone(), settings());
    let view = async |account: Uuid, character: Uuid| {
        let mut tx = db.pool.begin().await.unwrap();
        let view = service.staff_view(&mut tx, account, character).await;
        tx.rollback().await.unwrap();
        view
    };
    let (account, character) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&service, account, character, 100).await;
    let seen = view(account, character).await.unwrap();
    assert_eq!((seen.name.as_str(), seen.character_revision), ("Aldric", 8));
    assert_eq!(
        seen.world_id.to_string(),
        "01934f10-7c02-7001-805b-3b1122334401"
    );
    assert!(view(Uuid::now_v7(), character).await.is_err());

    // An owner's rename in progress.
    service
        .request_rename_fixture(account, rename(character))
        .await
        .unwrap();
    assert!(matches!(
        view(account, character).await,
        Err(Error::Conflict)
    ));

    // A Bazaar listing.
    let (seller, listed) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&service, seller, listed, 0).await;
    assert!(view(seller, listed).await.is_ok());
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("UPDATE bazaar_game_issuer SET source_revision=1, projection_epoch=1, recovery_generation=1 WHERE singleton")
        .execute(&mut *tx).await.unwrap();
    let world = Uuid::now_v7();
    let listing = bazaar_character_listing(&mut tx, seller, listed, world).await;
    let (operation, decision) = (Uuid::now_v7(), Uuid::now_v7());
    let issued = current(&db.pool).await;
    let expires = issued + 300;
    let intent = format!(
        r#"{{"contract_version":2,"command":"LockBazaarCharacter","variant":"PLATFORM_BAZAAR","issuer_authority":"OTERYN_PLATFORM_BAZAAR_AUTHORITY","issuer_decision_id":"{decision}","source_revision":"1","operation_id":"{operation}","listing_id":"{listing}","seller_account_id":"{seller}","world_id":"{world}","character_id":"{listed}","expected_character_revision":"8","eligibility_revision":"1","snapshot_schema_version":1,"issued_at_source":"{issued}","expires_at_source":"{expires}","audience":"OTERYN_GAME_BAZAAR_AUTHORITY"}}"#
    );
    bazaar_intent(&mut tx, seller, listing, &intent).await;
    tx.commit().await.unwrap();
    assert!(matches!(view(seller, listed).await, Err(Error::Conflict)));

    // A scheduled deletion, then a state older than 30 seconds.
    let (leaving, deleted) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&service, leaving, deleted, 0).await;
    let at = current(&db.pool).await;
    let deletion = Some((Uuid::now_v7(), at, at + 100));
    service
        .ingest(
            snapshot(leaving, deleted, 2, 9, "DELETION_PENDING", deletion, at).as_bytes(),
            false,
        )
        .await
        .unwrap();
    assert!(matches!(view(leaving, deleted).await, Err(Error::Denied)));
    let (idle, stale) = (Uuid::now_v7(), Uuid::now_v7());
    seed(&service, idle, stale, 0).await;
    assert!(view(idle, stale).await.is_ok());
    sqlx::query("UPDATE character_service_feed SET complete_through=complete_through-120,observed_at=observed_at-120")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(matches!(view(idle, stale).await, Err(Error::Unavailable)));
    db.close().await;
}

#[tokio::test]
async fn postgres_sex_change_waits_for_a_paid_store_change() {
    use crate::commands::{Error as CommandError, services as wire};
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let character = Uuid::now_v7();
    let paid = Uuid::now_v7();
    let mut tx = db.pool.begin().await.unwrap();
    // Only the rows that the check reads: catalogue and wallet parents stay out.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    for insert in [
        "INSERT INTO store_orders(order_id,purchase_request_id,account_id,character_id,world_id,
             wallet_operation_id,wallet_idempotency_key,currency,total_price)
         VALUES ($1,$1,$1,$2,$1,$1,'paid','COINS',250)",
        "INSERT INTO store_order_lines(line_id,order_id,catalog_revision,offer_key,quantity,unit_price)
         SELECT $1,$1,'revision','offer',1,250 WHERE $2::uuid IS NOT NULL",
        "INSERT INTO store_fulfilment_units(entitlement_id,line_id,unit_index,account_id,product_id,
             product_version,unit_kind,grant_key,grant_revision,quantity)
         SELECT $1,$1,0,$1,'service','1','SERVICE','store:character-name-change','1',1
         WHERE $2::uuid IS NOT NULL",
        "INSERT INTO store_operations(operation_id,issuer_authority,operation_kind,entitlement_id,
             intent_bytes,binding_digest)
         SELECT $1,'OTERYN_PLATFORM_STORE_AUTHORITY','DELIVER',$1,'x',repeat('a',64)
         WHERE $2::uuid IS NOT NULL",
    ] {
        sqlx::query(insert)
            .bind(paid)
            .bind(character)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    sqlx::query("SET LOCAL session_replication_role=origin")
        .execute(&mut *tx)
        .await
        .unwrap();
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 300;
    for (subject, state, free) in [
        (character, "PENDING", false),
        (character, "REOPENED", false),
        (Uuid::now_v7(), "PENDING", true),
        (character, "COMMITTED", true),
    ] {
        sqlx::query("UPDATE store_operations SET state=$1")
            .bind(state)
            .execute(&mut *tx)
            .await
            .unwrap();
        let intent = wire::Intent {
            character_id: subject,
            account_id: Uuid::now_v7(),
            expected_character_revision: 1,
            action: wire::OptionalAction::SexChange {
                requested_sex: crate::commands::Sex::Female,
            },
        };
        let sent = wire::enqueue_optional_in(
            &mut tx,
            Uuid::now_v7(),
            Uuid::now_v7(),
            expires,
            &intent,
            wire::OptionalCapabilities::from_configured(&[wire::SEX_CHANGE_CAPABILITY]),
        )
        .await;
        if free {
            sent.unwrap();
        } else {
            assert!(matches!(sent, Err(CommandError::Conflict)), "{state}");
        }
    }
    tx.rollback().await.unwrap();
    db.close().await;
}

struct LockedOwner {
    services: Services,
    actor: Uuid,
    character: Uuid,
    stream: Uuid,
}

impl LockedOwner {
    async fn new(db: &Database) -> Self {
        let owner = Self {
            services: Services::new(
                db.pool.clone(),
                Settings {
                    namelock: true,
                    ..settings()
                },
            ),
            actor: Uuid::now_v7(),
            character: Uuid::now_v7(),
            stream: Uuid::now_v7(),
        };
        seed(&owner.services, owner.actor, owner.character, 100).await;
        owner.decision(owner.stream, 1, "active").await.unwrap();
        owner
    }

    async fn decision(&self, stream: Uuid, revision: i64, state: &str) -> Result<(), Error> {
        let mut tx = self.services.pool.begin().await?;
        namelock::apply(
            &mut tx,
            namelock::Decision {
                character: self.character,
                stream,
                revision,
                state,
                reason: "OFFENSIVE_NAME",
                expires_at: None,
            },
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn issue(&self, name: &str) -> Result<commands::CommandStatus, Error> {
        let mut request = rename(self.character);
        request.action = Action::Rename {
            requested_name: name.into(),
        };
        request.accepted_price = Some(0);
        self.services
            .request_in_session(
                self.actor,
                request,
                None,
                Some(&RenameConfirmation {
                    lock_quote: Some(format!("{}:1", self.stream)),
                    name: "Aldric".into(),
                    revision: 8,
                }),
            )
            .await
    }

    async fn status(&self) -> String {
        sqlx::query_scalar("SELECT state FROM character_namelock_status WHERE stream_id=$1")
            .bind(self.stream)
            .fetch_one(&self.services.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn postgres_namelock_concurrent_renames_claim_once() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let owner = LockedOwner::new(&db).await;
    let (first, second) = tokio::join!(owner.issue("Aldric Vale"), owner.issue("Aldric Vale"));
    assert_ne!(first.is_ok(), second.is_ok());
    let cmd = first.or(second).unwrap();
    let decided = current(&db.pool).await;
    let raw = receipt(&cmd, true, 3).replace("1790000002", &decided.to_string());
    let drain = Services::new(db.pool.clone(), settings());
    drain.receive(raw.as_bytes()).await.unwrap();
    drain.receive(raw.as_bytes()).await.unwrap();
    owner.decision(owner.stream, 1, "active").await.unwrap();
    assert_eq!(owner.status().await, "lifted");
    assert_eq!(balance(&owner.services, owner.actor).await, (100, 0));
    let service = &owner.services;
    service
        .ingest(
            snapshot(owner.actor, owner.character, 2, 9, "ACTIVE", None, decided).as_bytes(),
            false,
        )
        .await
        .unwrap();
    assert!(matches!(
        service
            .request_rename_fixture(owner.actor, rename(owner.character))
            .await,
        Err(Error::Conflict)
    ));
    let next = Uuid::now_v7();
    owner.decision(next, 1, "active").await.unwrap();
    let browser = DeletionBrowser::new(service, owner.actor, owner.character).await;
    let mut form = browser.form(service, "rename").await;
    form.push(("requested_name".into(), "Aldric Vale".into()));
    assert_eq!(
        browser.submit(service, form.clone()).await,
        StatusCode::ACCEPTED
    );
    assert_eq!(browser.submit(service, form).await, StatusCode::ACCEPTED);
    assert_eq!(balance(service, owner.actor).await, (100, 0));
    db.close().await;
}

#[tokio::test]
async fn postgres_namelock_rejection_preserves_credit_and_retry() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let owner = LockedOwner::new(&db).await;
    let service = &owner.services;
    let paid = Services::new(db.pool.clone(), settings());
    let prior = paid
        .request_rename_fixture(owner.actor, rename(owner.character))
        .await
        .unwrap();
    paid.receive(receipt(&prior, false, 3).as_bytes())
        .await
        .unwrap();
    sqlx::query("UPDATE character_service_orders SET financial_state='RECOVERY_REQUIRED' WHERE operation_id=$1")
        .bind(prior.operation_id).execute(&db.pool).await.unwrap();
    let cmd = owner.issue("Aldric Vale").await.unwrap();
    service
        .receive(receipt(&cmd, false, 3).as_bytes())
        .await
        .unwrap();
    assert_eq!(owner.status().await, "active");
    let retry = owner.issue("Aldric Vale").await.unwrap();
    service
        .receive(receipt(&retry, true, 3).as_bytes())
        .await
        .unwrap();
    let unused: bool = sqlx::query_scalar(
        "SELECT credit_used_by IS NULL FROM character_service_orders WHERE operation_id=$1",
    )
    .bind(prior.operation_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(unused);
    assert_eq!(owner.status().await, "lifted");
    db.close().await;
}

#[tokio::test]
async fn postgres_namelock_blocks_old_name_bazaar_service_and_placement() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let owner = LockedOwner::new(&db).await;
    assert!(matches!(
        owner.issue("Admin Vale").await,
        Err(Error::NameNotAllowed)
    ));
    assert!(owner.issue("Aldric").await.is_err());
    assert!(owner.issue("ALDRIC").await.is_err());
    let mut tx = db.pool.begin().await.unwrap();
    let listing =
        bazaar_character_listing(&mut tx, owner.actor, owner.character, Uuid::now_v7()).await;
    sqlx::query("UPDATE bazaar_listings SET state='active' WHERE id=$1")
        .bind(listing)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(
        owner.issue("Aldric Vale").await,
        Err(Error::Conflict)
    ));
    let other = LockedOwner::new(&db).await;
    sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
        VALUES(uuidv7(),uuidv7(),uuidv7()::text,'ChangeCharacterSex',$1,jsonb_build_object('character_id',$2::uuid)::text,'{}')")
        .bind(other.actor).bind(other.character).execute(&db.pool).await.unwrap();
    assert!(matches!(
        other.issue("Aldric Vale").await,
        Err(Error::Conflict)
    ));
    assert_no_service_issuance(&owner.services, owner.actor).await;
    db.close().await;
}

#[tokio::test]
async fn postgres_namelock_commit_and_reopen_preserve_newer_decision() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let owner = LockedOwner::new(&db).await;
    let cmd = owner.issue("Aldric Vale").await.unwrap();
    owner
        .services
        .receive(receipt(&cmd, true, 3).as_bytes())
        .await
        .unwrap();
    assert_eq!(owner.status().await, "lifted");
    owner.decision(owner.stream, 2, "lifted").await.unwrap();
    owner.decision(owner.stream, 1, "active").await.unwrap();
    assert!(owner.decision(owner.stream, 2, "active").await.is_err());
    restore_exchange(&db.pool)
        .notice(restore_notice(3).1.as_bytes())
        .await
        .unwrap();
    owner
        .services
        .receive(receipt(&cmd, false, 4).as_bytes())
        .await
        .unwrap();
    assert_eq!(owner.status().await, "lifted");
    let state: (String, String) = sqlx::query_as(
        "SELECT financial_state,namelock_claim FROM character_service_orders WHERE operation_id=$1",
    )
    .bind(cmd.operation_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(state, ("FREE".into(), "released".into()));
    db.close().await;
}

type Revision = (Uuid, i64, String, i32, Option<i64>, bool);

/// The Platform revisions in stream order; the last member says whether staff decided.
async fn revisions(pool: &PgPool) -> Vec<Revision> {
    sqlx::query_as(
        "SELECT stream_id,decision_revision,state,reason_code,expires_at_ms,decided_by IS NOT NULL
         FROM character_name_lock_revisions ORDER BY position",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn platform_lock(owner: &LockedOwner, name: &str, days: Option<i32>) -> Result<Uuid, Error> {
    let mut tx = owner.services.pool.begin().await?;
    let by = namelock::DecidedBy {
        account: owner.actor,
        note: "case 41",
    };
    let stream =
        namelock::issue(&mut tx, (owner.character, name), "OFFENSIVE_NAME", days, by).await?;
    tx.commit().await?;
    Ok(stream)
}

async fn platform_lift(owner: &LockedOwner, stream: Uuid, revision: i64) -> Result<Uuid, Error> {
    let mut tx = owner.services.pool.begin().await?;
    let by = namelock::DecidedBy {
        account: owner.actor,
        note: "case 42",
    };
    let character = namelock::lift(&mut tx, (stream, revision), "DECIDED_BY_MISTAKE", by).await?;
    tx.commit().await?;
    Ok(character)
}

#[tokio::test]
async fn postgres_platform_name_lock_is_issued_and_lifted_once() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    // The lock another system decided is neither published nor in the way.
    let owner = LockedOwner::new(&db).await;
    assert!(revisions(&db.pool).await.is_empty());
    let (a, b) = tokio::join!(
        platform_lock(&owner, "Aldric", Some(7)),
        platform_lock(&owner, "Aldric", None)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let stream = a.or(b).unwrap();
    assert!(matches!(
        platform_lift(&owner, owner.stream, 1).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        platform_lift(&owner, stream, 2).await,
        Err(Error::Conflict)
    ));
    let (a, b) = tokio::join!(
        platform_lift(&owner, stream, 1),
        platform_lift(&owner, stream, 1)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    assert_eq!(a.or(b).unwrap(), owner.character);
    let rows = revisions(&db.pool).await;
    let [issued, lifted] = rows.as_slice() else {
        panic!("two revisions expected: {rows:?}");
    };
    assert_eq!(
        (issued.0, issued.1, issued.2.as_str(), issued.3),
        (stream, 1, "ACTIVE", 1)
    );
    assert_eq!(
        (lifted.0, lifted.1, lifted.2.as_str(), lifted.3),
        (stream, 2, "LIFTED", 5)
    );
    assert_eq!(issued.4, lifted.4, "a lift keeps the end of the lock");
    // A lifted stream is closed, and a new decision is a new stream.
    assert!(platform_lift(&owner, stream, 2).await.is_err());
    assert_ne!(platform_lock(&owner, "Aldric", None).await.unwrap(), stream);
    assert!(
        sqlx::query("DELETE FROM character_name_lock_revisions")
            .execute(&db.pool)
            .await
            .is_err()
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_platform_name_lock_refuses_an_unknown_reason_and_rolls_back() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let owner = LockedOwner::new(&db).await;
    let by = namelock::DecidedBy {
        account: owner.actor,
        note: "case 41",
    };
    let mut tx = db.pool.begin().await.unwrap();
    assert!(matches!(
        namelock::issue(&mut tx, (owner.character, "Aldric"), "OTHER", None, by).await,
        Err(Error::BadInput)
    ));
    namelock::issue(&mut tx, (owner.character, "Aldric"), "NAME_RULE", None, by)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(revisions(&db.pool).await.is_empty());
    let locks: i64 = sqlx::query_scalar("SELECT count(*) FROM character_namelocks")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(locks, 1);
    db.close().await;
}

#[tokio::test]
async fn postgres_committed_rename_publishes_lifted_platform_locks() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let owner = LockedOwner::new(&db).await;
    let command = owner.issue("Aldric Vale").await.unwrap();
    let old = platform_lock(&owner, "Aldric", Some(7)).await.unwrap();
    owner
        .services
        .receive(receipt(&command, true, 3).as_bytes())
        .await
        .unwrap();
    let rows = revisions(&db.pool).await;
    let [issued, lifted] = rows.as_slice() else {
        panic!("two revisions expected: {rows:?}");
    };
    assert_eq!(
        *lifted,
        (old, 2, "LIFTED".into(), 6, issued.4, false),
        "the rename itself is the decision"
    );
    // The same receipt again publishes nothing.
    owner
        .services
        .receive(receipt(&command, true, 3).as_bytes())
        .await
        .unwrap();
    assert_eq!(revisions(&db.pool).await.len(), 2);

    // A lock already decided for the new name survives that rename.
    let new = platform_lock(&owner, "Aldric Vale", None).await.unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    namelock::renamed(&mut tx, owner.character, "ALDRIC VALE")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let rows = revisions(&db.pool).await;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2], (new, 1, "ACTIVE".into(), 1, None, true));
    db.close().await;
}

#[tokio::test]
async fn postgres_rejected_rename_keeps_the_platform_lock() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let owner = LockedOwner::new(&db).await;
    let command = owner.issue("Aldric Vale").await.unwrap();
    platform_lock(&owner, "Aldric", None).await.unwrap();
    owner
        .services
        .receive(receipt(&command, false, 3).as_bytes())
        .await
        .unwrap();
    assert_eq!(revisions(&db.pool).await.len(), 1);
    db.close().await;
}

#[tokio::test]
async fn postgres_namelock_owner_pages_and_stale_quote() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let owner = LockedOwner::new(&db).await;
    let service = &owner.services;
    let browser = DeletionBrowser::new(service, owner.actor, owner.character).await;
    let page = browser.page(service).await.1;
    assert!(page.contains("offensive language") && !page.contains("OFFENSIVE_NAME"));
    let actions = service
        .overview_actions(owner.actor, owner.character)
        .await
        .unwrap();
    assert!(
        actions
            .lock
            .message("en")
            .is_some_and(|message| page.contains(&message))
    );
    let mut form = browser.form(service, "rename").await;
    assert!(form.contains(&("accepted_price".into(), "0".into())));
    form.push(("requested_name".into(), "Aldric Vale".into()));
    owner.decision(Uuid::now_v7(), 1, "active").await.unwrap();
    assert!(browser.page(service).await.1.contains("Several name locks"));
    assert_eq!(browser.submit(service, form).await, StatusCode::CONFLICT);
    assert_no_service_issuance(service, owner.actor).await;
    db.close().await;
}
