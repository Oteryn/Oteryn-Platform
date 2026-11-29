use crate::database::{Database, TestResult};
use ed25519_dalek::SigningKey;
use oteryn_bazaar::{
    Bazaar, Currency, Flags, Form, Kind, Listing, NewListing, Settlement,
    game::{
        Authority, AuthorityConfig, BazaarAuthorityDecisionV1, CoinReservations, Outbox,
        PINNED_CONTRACT_SHA256, PlatformAccounts, PreparedIntent, ReceiptResult, RecoveryFence,
        Settings, event_wire,
    },
};
use prost::Message;
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

pub const SELLER: Uuid = fixture_id(0x11);
pub const BUYER: Uuid = fixture_id(0x13);
const WORLD: Uuid = fixture_id(0x12);
const ITEM: Uuid = fixture_id(0x22);
const SELLER_CHARACTER: Uuid = fixture_id(0x21);
const FIXTURE_LISTING: Uuid = fixture_id(0x20);
const PROJECTION: &str = "oteryn:game:primary";
const RECEIPTS: &str = "oteryn:character-authority:primary";
const VECTORS: &str = include_str!("../fixtures/plat3/decisions.json");

const fn fixture_id(suffix: u128) -> Uuid {
    Uuid::from_u128(0x0192a000_0000_7000_8000_000000000000 | suffix)
}

pub type Market = Bazaar<PlatformAccounts, CoinReservations, Authority>;

pub struct Game {
    pub market: Market,
    authority: Authority,
    now: u64,
}

impl Game {
    pub async fn open(db: &Database) -> TestResult<Self> {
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
                receipt_authority: RECEIPTS.into(),
                projection_authority: PROJECTION.into(),
                worlds: vec![WORLD],
                snapshot_keys: vec![(
                    "fixture-example-1".into(),
                    SigningKey::from_bytes(&[9; 32]).verifying_key(),
                )],
                ..AuthorityConfig::default()
            },
            fence: RecoveryFence {
                projection_epoch: 3,
                recovery_generation: 3,
            },
        };
        let market = Bazaar::new(
            db.pool.clone(),
            PlatformAccounts {
                enabled: true,
                session_hash: Some([1; 32]),
            },
            CoinReservations {
                authority: authority.clone(),
            },
            authority.clone(),
            Flags {
                enabled: true,
                gold_enabled: false,
            },
        );
        sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
            .bind(SELLER)
            .bind([0_u8; 32].as_slice())
            .execute(&db.pool)
            .await?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                     idle_expires_at,absolute_expires_at,sudo_until)
             VALUES($1,$2,$3,'fixture',now()+interval '1 hour',now()+interval '1 day',
                    now()+interval '15 minutes')",
        )
        .bind([1_u8; 32].as_slice())
        .bind(SELLER)
        .bind("c".repeat(64))
        .execute(&db.pool)
        .await?;
        sqlx::query("UPDATE bazaar_game_issuer SET projection_epoch=3,recovery_generation=3")
            .execute(&db.pool)
            .await?;
        let now = u64::try_from(db.clock().await?.unix_timestamp())?;
        Ok(Self {
            market,
            authority,
            now,
        })
    }

    pub async fn listing(
        &self,
        db: &Database,
        clock: OffsetDateTime,
        price: i64,
    ) -> TestResult<Listing> {
        let listing = self
            .market
            .create(NewListing {
                owner: SELLER,
                kind: Kind::Item,
                form: Form::FixedPrice,
                currency: Currency::Coins,
                price,
                accept_offers: false,
                ends_at: clock,
            })
            .await?;
        let mut tx = db.pool.begin().await?;
        sqlx::query(
            "INSERT INTO bazaar_item_details(id,definition_key,definition_revision,world_id,
                                            seller_character_id,item_instance_id,quantity)
             VALUES($1,'fixture-sword','v1',$2,$3,$4,1)",
        )
        .bind(listing.id)
        .bind(WORLD)
        .bind(SELLER_CHARACTER)
        .bind(ITEM)
        .execute(&mut *tx)
        .await?;

        let escrow = self.wire("escrow_intent", listing.id)?;
        let receipt = self.wire("escrow_receipt", listing.id)?;
        self.accept(&mut tx, listing.id, &escrow, &receipt, "acceptance-escrow")
            .await?;
        let status = self
            .wire("delivered_status", listing.id)?
            .replace(
                "\"projection_revision\":\"2\"",
                "\"projection_revision\":\"1\"",
            )
            .replace("\"custody_revision\":\"2\"", "\"custody_revision\":\"1\"")
            .replace("DELIVERED", "ESCROWED")
            .replace(&fixture_id(4).to_string(), &fixture_id(2).to_string());
        self.ingest(&mut tx, &status).await?;
        self.ingest(
            &mut tx,
            &format!(
                r#"{{"contract_version":2,"operation":"PublishBazaarTransferabilityV1","source_authority":"{PROJECTION}","world_id":"{WORLD}","projection_epoch":"3","projection_revision":"4","source_observed_at":"{now}","eligibility_revision":"4","definitions":[{{"definition":{{"family":"item","production_key":"fixture-sword","revision_ref":"v1"}},"tradeable":true,"max_quantity":1,"allowed_attribute_keys":["tier"]}}]}}"#,
                now = self.now,
            ),
        )
        .await?;
        self.ingest(
            &mut tx,
            &format!(
                r#"{{"contract_version":2,"operation":"PublishBazaarWatermarkV1","source_authority":"{PROJECTION}","projection_epoch":"3","complete_through":"{now}","observed_at":"{now}"}}"#,
                now = self.now,
            ),
        )
        .await?;
        self.authority.finish_resync(&mut tx, &[WORLD]).await?;
        tx.commit().await?;
        self.market.publish(listing.id, SELLER).await?;
        Ok(self.market.get(listing.id).await?)
    }

    pub async fn deliver(&self, db: &Database, sale: &Settlement) -> TestResult {
        let digest = format!(
            "{:x}",
            Sha256::digest(self.wire("escrow_receipt", sale.listing_id)?)
        );
        let delivery = self
            .wire("delivery_intent", sale.listing_id)?
            .replace(&fixture_id(0x24).to_string(), &sale.id.to_string())
            .replace(&fixture_id(0x25).to_string(), &sale.reservation.to_string())
            .replace("\"10000\"", &format!("\"{}\"", sale.amount))
            .replace(
                "5699ea4e045065a96e356f226df67a32fb5a19342af25678d80e35531ea080fc",
                &digest,
            );
        let receipt = self.wire("delivery_receipt", sale.listing_id)?;
        let status = self.wire("delivered_status", sale.listing_id)?;
        let mut tx = db.pool.begin().await?;
        self.accept(
            &mut tx,
            sale.listing_id,
            &delivery,
            &receipt,
            &format!("bazaar:{}:DeliverBazaarItem:{}:1", sale.listing_id, sale.id),
        )
        .await?;
        self.ingest(&mut tx, &status).await?;
        tx.commit().await?;
        self.market.complete_delivery(sale.listing_id).await?;
        Ok(())
    }

    fn wire(&self, name: &str, listing: Uuid) -> TestResult<String> {
        let fixtures: serde_json::Value = serde_json::from_str(VECTORS)?;
        let wire = fixtures["vectors"]
            .as_array()
            .and_then(|vectors| vectors.iter().find(|vector| vector["name"] == name))
            .and_then(|vector| vector["wire"].as_str())
            .ok_or_else(|| format!("missing PLAT3 fixture {name}"))?;
        Ok(wire
            .replace(&FIXTURE_LISTING.to_string(), &listing.to_string())
            .replace("1790000000", &self.now.to_string())
            .replace("1790000002", &self.now.to_string())
            .replace("1790000300", &(self.now + 300).to_string()))
    }

    async fn ingest(&self, tx: &mut Transaction<'_, Postgres>, body: &str) -> TestResult {
        Outbox {
            settings: Settings {
                preparation_enabled: true,
                game_enabled: false,
            },
        }
        .ingest(tx, PROJECTION, body.as_bytes(), self.now)
        .await?;
        Ok(())
    }

    async fn accept(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        listing: Uuid,
        raw_intent: &str,
        receipt: &str,
        issuance_key: &str,
    ) -> TestResult {
        let intent = PreparedIntent::parse(raw_intent)?;
        let fields: serde_json::Value = serde_json::from_str(raw_intent)?;
        let operation = Uuid::parse_str(fields["operation_id"].as_str().ok_or("operation_id")?)?;
        // Model a retained Platform intent. The public ingress verifies the
        // corresponding Game receipt, audit envelope and STATUS projection.
        sqlx::query(
            "INSERT INTO bazaar_game_outbox(operation_id,issuance_key,listing_id,actor_id,
                                           command,source_revision,intent,binding_digest,
                                           projection_epoch,recovery_generation)
             VALUES($1,$2,$3,$4,$5,$6::text::numeric,$7,$8,3,3)",
        )
        .bind(operation)
        .bind(issuance_key)
        .bind(listing)
        .bind(SELLER)
        .bind(intent.command().wire())
        .bind(
            fields["source_revision"]
                .as_str()
                .ok_or("source_revision")?,
        )
        .bind(raw_intent)
        .bind(intent.binding_digest())
        .execute(&mut **tx)
        .await?;
        assert_eq!(
            self.authority
                .receive(tx, RECEIPTS, receipt.as_bytes(), self.now)
                .await?,
            ReceiptResult::Stored
        );
        let payload = BazaarAuthorityDecisionV1 {
            intent_sha256: Sha256::digest(intent.bytes()).to_vec(),
            receipt_sha256: Sha256::digest(receipt.as_bytes()).to_vec(),
            recovery_generation: 3,
        }
        .encode_to_vec();
        let event = event_wire::EventEnvelope {
            envelope_revision: 1,
            event_id: Uuid::now_v7().as_bytes().to_vec(),
            event_type_id: 6,
            event_schema_revision: 1,
            durability_class: 2,
            privacy_class: 3,
            retention_profile_id: "PLAT3_AUTHORITY_AUDIT_RETENTION_V1".into(),
            occurred_at_unix_ms: i64::try_from(self.now)? * 1000,
            operation_id: Some(operation.as_bytes().to_vec()),
            world_id: Some(WORLD.as_bytes().to_vec()),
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
            self.authority
                .ingest_decision(tx, PROJECTION, &event.encode_to_vec(), self.now)
                .await?,
            ReceiptResult::Stored
        );
        Ok(())
    }
}
