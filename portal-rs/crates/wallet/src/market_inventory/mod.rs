//! Game restore uses one publisher/world lock and the original settlement key.
//! Lock order is operation key, publisher, then Wallets in UUID order.
mod codec;
mod recovery;

use crate::{Error, Refusal};
use axum::{Router, http::StatusCode};
use codec::*;
use oteryn_internal_api::{
    canonical::Value,
    coin_market_inventory::{self as wire, Call, Route},
    coins_v2::{object, text},
    guard::IdentityMap,
};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

#[derive(sqlx::FromRow)]
pub(crate) struct Scope {
    authority: String,
    world: String,
    pub(crate) generation: String,
    inventory_floor: Option<String>,
    fenced: bool,
}

impl Scope {
    pub(crate) fn current(&self) -> Result<&str, Error> {
        if self.fenced {
            return Err(Refusal::MarketRestoreFenced.into());
        }
        Ok(&self.generation)
    }

    fn bind(&self, intent: &Intent<'_>) -> Result<(), Error> {
        if intent.authority != self.authority || intent.world != self.world {
            return Err(Refusal::IdempotencyConflict.into());
        }
        Ok(())
    }

    fn restoring(&self) -> Result<&str, Error> {
        self.inventory_floor
            .as_deref()
            .filter(|_| self.fenced)
            .ok_or_else(|| Refusal::MarketEvidenceIncomplete.into())
    }

    fn covers(&self, generation: &str) -> bool {
        generation <= self.generation.as_str()
            && self
                .inventory_floor
                .as_deref()
                .is_none_or(|floor| generation >= floor)
    }
}

async fn lock_scope(db: &mut PgConnection, publisher: &[u8]) -> Result<Scope, Error> {
    find_offer_scope(db, publisher)
        .await?
        .ok_or_else(|| Refusal::Disabled.into())
}

pub(crate) async fn find_offer_scope(
    db: &mut PgConnection,
    publisher: &[u8],
) -> Result<Option<Scope>, Error> {
    if !lock_publisher(db, publisher).await? {
        return Ok(None);
    }
    Ok(Some(
        sqlx::query_as(
            "SELECT s.authority,s.world,s.generation,c.inventory_floor,
                (c.generation IS NOT NULL AND c.game_checkpoint_digest IS NULL) AS fenced
         FROM wallet_market_scopes s
         LEFT JOIN wallet_market_checkpoints c ON c.publisher=s.publisher
           AND c.generation=s.generation
         WHERE s.publisher=$1",
        )
        .bind(publisher)
        .fetch_one(db)
        .await?,
    ))
}

async fn lock_inventory_key(tx: &mut Transaction<'_, Postgres>, key: Uuid) -> Result<(), Error> {
    crate::native_intent::lock_operation_in(tx, key).await?;
    sqlx::query("INSERT INTO wallet_market_operation_keys VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn schema_exists(db: &mut PgConnection) -> Result<bool, Error> {
    Ok(
        sqlx::query_scalar("SELECT to_regclass('wallet_market_operation_keys') IS NOT NULL")
            .fetch_one(db)
            .await?,
    )
}

/// The caller holds the Wallet account lock. Fences survive turning issuance off.
pub(crate) async fn check_account(db: &mut PgConnection, account: Uuid) -> Result<(), Error> {
    if sqlx::query_scalar::<_, bool>("SELECT to_regclass('wallet_market_fences') IS NOT NULL")
        .fetch_one(&mut *db)
        .await?
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM wallet_market_fences WHERE account_id=$1)",
        )
        .bind(account)
        .fetch_one(db)
        .await?
    {
        return Err(Refusal::MarketRestoreFenced.into());
    }
    Ok(())
}

pub(crate) async fn reject_tombstone(db: &mut PgConnection, key: Uuid) -> Result<(), Error> {
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT FROM wallet_market_dispositions
                        WHERE operation_id=$1 AND kind='no_settlement')",
    )
    .bind(key)
    .fetch_one(db)
    .await?
    {
        return Err(Refusal::MarketNoSettlement.into());
    }
    Ok(())
}

/// The caller holds the operation advisory lock for wire and Store writers.
pub(crate) async fn check_claim(
    db: &mut PgConnection,
    key: Uuid,
    offer: bool,
) -> Result<(), Error> {
    if schema_exists(db).await?
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM wallet_market_inventory WHERE operation_id=$1)
                 OR (NOT $2 AND EXISTS (SELECT FROM wallet_market_take_admissions WHERE parent_take_id=$1))",
        )
        .bind(key)
        .bind(offer)
        .fetch_one(db)
        .await?
    {
        return Err(Refusal::IdempotencyConflict.into());
    }
    Ok(())
}

/// Acquire the world before the Wallet locks. Check generation on fresh work
/// only, so a committed settlement can replay during or after any restore.
pub(crate) async fn lock_publisher(db: &mut PgConnection, publisher: &[u8]) -> Result<bool, Error> {
    Ok(
        sqlx::query("SELECT publisher FROM wallet_market_scopes WHERE publisher=$1 FOR UPDATE")
            .bind(publisher)
            .fetch_optional(db)
            .await?
            .is_some(),
    )
}

pub(crate) async fn check_world(db: &mut PgConnection, publisher: &[u8]) -> Result<(), Error> {
    let fenced: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM wallet_market_scopes s JOIN wallet_market_checkpoints c
                        USING (publisher, generation)
                        WHERE s.publisher=$1 AND c.game_checkpoint_digest IS NULL)",
    )
    .bind(publisher)
    .fetch_one(db)
    .await?;
    if fenced {
        return Err(Refusal::MarketRestoreFenced.into());
    }
    Ok(())
}

pub(crate) async fn require_intent(
    db: &mut PgConnection,
    publisher: &[u8],
    key: Uuid,
    reservation: Uuid,
    seller: Uuid,
    buyer: Uuid,
    coins: i64,
) -> Result<(), Error> {
    let scope = lock_scope(db, publisher).await?;
    let current = scope.current()?;
    let bytes: Vec<u8> = sqlx::query_scalar(
        "SELECT intent FROM wallet_market_inventory
         WHERE operation_id=$1 AND publisher=$2 AND generation=$3 AND reservation_id=$4
           AND seller=$5 AND buyer=$6 AND coins=$7",
    )
    .bind(key)
    .bind(publisher)
    .bind(current)
    .bind(reservation)
    .bind(seller)
    .bind(buyer)
    .bind(coins)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(Refusal::MarketEvidenceIncomplete)?;
    let value = decoded(&bytes)?;
    let intent = Intent::decode(&value)?;
    if intent.parent.is_none() {
        let matches_price: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM wallet_operations WHERE id=$1 AND kind='reserve'
                 AND CASE WHEN reason ~ '^gold-price:[1-9][0-9]{0,18}$'
                          THEN substring(reason FROM 12)::numeric <= $2::bigint ELSE false END
                 AND NOT EXISTS (SELECT FROM wallet_market_take_admissions WHERE reservation_id=$1))",
        )
        .bind(reservation)
        .bind(intent.price)
        .fetch_one(db)
        .await?;
        if !matches_price {
            return Err(Refusal::IdempotencyConflict.into());
        }
    } else {
        check_take_reserve(db, publisher, &intent, false).await?;
    }
    Ok(())
}

async fn check_take_reserve(
    db: &mut PgConnection,
    publisher: &[u8],
    intent: &Intent<'_>,
    restoring: bool,
) -> Result<(), Error> {
    let exact: Option<bool> = sqlx::query_scalar(
        "SELECT r.account_id=$3 AND r.amount=$4 AND r.consumed=0 AND r.status='active'
                AND a.publisher=$2 AND a.seller=$3 AND a.coins=$4 AND a.price=$5
                AND a.offer_id=$6 AND a.generation <= $7
                AND (a.buyer=$8 OR ($9 AND a.buyer IS NULL))
         FROM wallet_reservations r JOIN wallet_market_take_admissions a ON a.reservation_id=r.id
         WHERE r.id=$1 FOR UPDATE OF r",
    )
    .bind(intent.reservation)
    .bind(publisher)
    .bind(intent.seller)
    .bind(intent.coins)
    .bind(intent.price)
    .bind(intent.offer)
    .bind(&intent.generation)
    .bind(intent.buyer)
    .bind(restoring)
    .fetch_optional(db)
    .await?;
    if exact != Some(true) {
        return Err(Refusal::MarketEvidenceIncomplete.into());
    }
    Ok(())
}

async fn admit_take(pool: &PgPool, publisher: &[u8], body: &Value) -> Result<Value, Error> {
    let [
        parent,
        offer,
        seller,
        buyer,
        quantity,
        price,
        requested_generation,
    ] = members(
        body,
        [
            "parent_take_id",
            "offer_id",
            "seller_account_id",
            "buyer_account_id",
            "quantity",
            "price",
            "generation",
        ],
    )?;
    let parent = id(parent, true)?;
    let offer = id(offer, true)?;
    let seller = id(seller, false)?;
    let buyer = id(buyer, false)?;
    let coins = unsigned::<i64>(string(quantity)?)?;
    let price = unsigned::<i64>(string(price)?)?;
    let requested_generation = generation(string(requested_generation)?)?;
    if parent == offer || seller == buyer || coins == 0 || price == 0 {
        return Err(Refusal::InvalidIdentifier.into());
    }
    let mut tx = pool.begin().await?;
    lock_inventory_key(&mut tx, parent).await?;
    let scope = lock_scope(&mut tx, publisher).await?;
    let prior = sqlx::query_scalar::<_, bool>(
        "SELECT publisher=$2 AND generation=$3 AND offer_id=$4 AND seller=$5 AND coins=$6 AND price=$7 AND buyer IS NOT DISTINCT FROM $8
         FROM wallet_market_take_admissions WHERE parent_take_id=$1",
    )
    .bind(parent).bind(publisher).bind(&requested_generation).bind(offer).bind(seller)
    .bind(coins).bind(price).bind(buyer).fetch_optional(&mut *tx).await?;
    if prior == Some(false) {
        return Err(Refusal::IdempotencyConflict.into());
    }
    if prior.is_none() {
        if scope.fenced {
            return Err(Refusal::MarketRestoreFenced.into());
        }
        check_claim(&mut tx, parent, false).await?;
        let compatible = sqlx::query_scalar::<_, bool>(
            "SELECT route='market/offers' AND publisher=$2 AND account_id=$3
                    AND settlement_buyer_id IS NOT DISTINCT FROM $4 AND market_generation IS NOT DISTINCT FROM $5
             FROM wallet_coin_wire_intents WHERE operation_id=$1",
        )
        .bind(parent).bind(publisher).bind(seller).bind(buyer).bind(&requested_generation)
        .fetch_optional(&mut *tx).await?;
        if requested_generation != scope.generation
            || wallet_has_operation(&mut tx, parent).await?
            || compatible == Some(false)
        {
            return Err(Refusal::IdempotencyConflict.into());
        }
        crate::ledger::lock(&mut tx, seller).await?;
        check_account(&mut tx, seller).await?;
        if sqlx::query(
            "INSERT INTO wallet_market_take_admissions
             (parent_take_id,publisher,generation,offer_id,seller,coins,price,buyer)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING",
        )
        .bind(parent)
        .bind(publisher)
        .bind(&requested_generation)
        .bind(offer)
        .bind(seller)
        .bind(coins)
        .bind(price)
        .bind(buyer)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            != 1
        {
            return Err(Refusal::IdempotencyConflict.into());
        }
    }
    tx.commit().await?;
    Ok(object([("result", text("recorded"))]))
}

pub(crate) struct OfferAdmission<'a> {
    pub key: Uuid,
    pub publisher: &'a [u8],
    pub generation: &'a str,
    pub seller: Uuid,
    pub coins: i64,
    pub price: i64,
    pub buyer: Option<Uuid>,
}

pub(crate) async fn check_offer_admission(
    db: &mut PgConnection,
    offer: &OfferAdmission<'_>,
) -> Result<(), Error> {
    let prior: Option<bool> = sqlx::query_scalar(
        "SELECT a.publisher=$2 AND a.generation=$3 AND a.seller=$4
                AND a.coins=$5 AND a.price=$6 AND a.buyer IS NOT NULL
                AND a.buyer IS NOT DISTINCT FROM $7
         FROM wallet_market_take_admissions a WHERE a.parent_take_id=$1",
    )
    .bind(offer.key)
    .bind(offer.publisher)
    .bind(offer.generation)
    .bind(offer.seller)
    .bind(offer.coins)
    .bind(offer.price)
    .bind(offer.buyer)
    .fetch_optional(db)
    .await?;
    if prior == Some(false) {
        return Err(Refusal::IdempotencyConflict.into());
    }
    Ok(())
}

pub(crate) async fn record_take_reserve(db: &mut PgConnection, key: Uuid) -> Result<(), Error> {
    sqlx::query(
        "UPDATE wallet_market_take_admissions SET reservation_id=$1,
             inventory_sequence=nextval(pg_get_serial_sequence('wallet_market_inventory','inventory_sequence'))
         WHERE parent_take_id=$1 AND reservation_id IS NULL",
    )
    .bind(key)
    .execute(db)
    .await?;
    Ok(())
}

pub(crate) async fn record_commit(db: &mut PgConnection, key: Uuid) -> Result<(), Error> {
    let rows = sqlx::query(
        "INSERT INTO wallet_market_commits (operation_id,receipt_digest)
         SELECT operation_id,sha256(receipt) FROM wallet_coin_wire_operations WHERE operation_id=$1",
    )
    .bind(key)
    .execute(db)
    .await?.rows_affected();
    if rows != 1 {
        return Err(Refusal::MarketEvidenceIncomplete.into());
    }
    Ok(())
}

pub(crate) fn router(pool: PgPool, enabled: bool, identities: IdentityMap) -> Router {
    wire::router(enabled, identities, move |call| {
        let pool = pool.clone();
        async move {
            match execute(&pool, call).await {
                Ok(value) => oteryn_internal_api::coins_v2::response(StatusCode::OK, &value, true),
                Err(error) => super::ledger::wire_error(error),
            }
        }
    })
}

async fn execute(pool: &PgPool, call: Call) -> Result<Value, Error> {
    let publisher = call.publisher.as_bytes();
    if matches!(call.route, Route::Inventory) {
        return page(
            pool,
            publisher,
            call.query.as_deref().ok_or(Refusal::InvalidPage)?,
        )
        .await;
    }
    let body = call.body.as_ref().ok_or(Refusal::InvalidIdentifier)?;
    match call.route {
        Route::Inventory => Err(Refusal::InvalidPage.into()),
        Route::Intent => publish_intent(pool, publisher, body).await,
        Route::ReserveTake => admit_take(pool, publisher, body).await,
        Route::Outcome => recovery::publish_outcome(pool, publisher, body).await,
        Route::Fence => recovery::fence(pool, publisher, body).await,
        Route::Reopen => recovery::reopen(pool, publisher, body).await,
        Route::NoSettlement => recovery::no_settlement(pool, publisher, body).await,
        Route::Reverse => recovery::reverse(pool, publisher, body).await,
    }
}

async fn publish_intent(pool: &PgPool, publisher: &[u8], body: &Value) -> Result<Value, Error> {
    let intent = Intent::decode(body)?;
    let mut tx = pool.begin().await?;
    lock_inventory_key(&mut tx, intent.key).await?;
    let scope = lock_scope(&mut tx, publisher).await?;
    scope.bind(&intent)?;
    let bytes = encoded(body)?;
    let prior = prior_intent(&mut tx, publisher, intent.key, &bytes).await?;
    if !prior {
        check_claim(&mut tx, intent.key, false).await?;
        if wallet_has_operation(&mut tx, intent.key).await? {
            adopt_settlement(&mut tx, publisher, &scope, &intent, &bytes).await?;
        } else {
            if intent.generation != scope.current()?
                || !platform_admission_consistent(&mut tx, publisher, &intent).await?
            {
                return Err(Refusal::IdempotencyConflict.into());
            }
            for account in crate::lock_order(intent.seller, intent.buyer) {
                crate::ledger::lock(&mut tx, account).await?;
                check_account(&mut tx, account).await?;
            }
            if intent.parent.is_some() {
                check_take_reserve(&mut tx, publisher, &intent, false).await?;
            }
            insert_intent(&mut tx, publisher, &intent, &intent.generation, &bytes).await?;
        }
    }
    let digest = hex_digest(&mut tx, &bytes).await?;
    tx.commit().await?;
    Ok(object([
        ("result", text("recorded")),
        ("intent_digest", text(digest)),
    ]))
}

// A publisher can supply missing Game evidence during restore. The immutable
// Wallet receipt must prove that this exact settlement already committed.
async fn adopt_settlement(
    db: &mut PgConnection,
    publisher: &[u8],
    scope: &Scope,
    intent: &Intent<'_>,
    bytes: &[u8],
) -> Result<(), Error> {
    if !scope.fenced || intent.generation >= scope.generation {
        return Err(Refusal::IdempotencyConflict.into());
    }
    let settlement = settlement_bytes(intent)?;
    let verified: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT FROM wallet_coin_wire_operations w
             JOIN wallet_operations o ON o.id=w.operation_id
             JOIN wallet_coin_wire_operations r ON r.operation_id=o.reference_id
             JOIN wallet_operations reserve ON reserve.id=r.operation_id
             LEFT JOIN wallet_market_take_admissions a ON a.reservation_id=r.operation_id
             LEFT JOIN wallet_coin_wire_intents proof ON proof.operation_id=r.operation_id
             WHERE w.operation_id=$1 AND w.version=2 AND w.publisher=$2
               AND w.route='market/settlements' AND w.request_digest=sha256($3)
               AND o.kind='settlement' AND o.account_id=$4 AND o.counterparty_id=$5
               AND o.reference_id=$6 AND o.amount=$7
               AND r.version=2 AND r.publisher=$2 AND r.route='market/offers'
               AND reserve.kind='reserve' AND reserve.account_id=$4
               AND (proof.settlement_buyer_id IS NULL OR proof.settlement_buyer_id=$5)
               AND CASE WHEN reserve.reason ~ '^gold-price:[1-9][0-9]{0,18}$'
                        THEN substring(reserve.reason FROM 12)::numeric <= $8::bigint ELSE false END
               AND (($9::uuid IS NULL AND a.parent_take_id IS NULL)
                 OR ($9 IS NOT NULL AND a.parent_take_id IS NULL AND reserve.amount=$7
                     AND reserve.reason='gold-price:' || $8::bigint::text)
                 OR (a.parent_take_id=$9 AND a.publisher=$2 AND a.offer_id=$10
                     AND a.seller=$4 AND (a.buyer IS NULL OR a.buyer=$5)
                     AND a.coins=$7 AND a.price=$8 AND a.generation <= $11))
         )",
    )
    .bind(intent.key)
    .bind(publisher)
    .bind(settlement)
    .bind(intent.seller)
    .bind(intent.buyer)
    .bind(intent.reservation)
    .bind(intent.coins)
    .bind(intent.price)
    .bind(intent.parent)
    .bind(intent.offer)
    .bind(&intent.generation)
    .fetch_one(&mut *db)
    .await?;
    if !verified {
        return Err(Refusal::IdempotencyConflict.into());
    }
    insert_intent(db, publisher, intent, &scope.generation, bytes).await?;
    record_commit(db, intent.key).await
}

async fn prior_intent(
    db: &mut PgConnection,
    publisher: &[u8],
    key: Uuid,
    bytes: &[u8],
) -> Result<bool, Error> {
    match sqlx::query_scalar::<_, bool>(
        "SELECT publisher=$2 AND intent=$3 FROM wallet_market_inventory WHERE operation_id=$1",
    )
    .bind(key)
    .bind(publisher)
    .bind(bytes)
    .fetch_optional(db)
    .await?
    {
        Some(false) => Err(Refusal::IdempotencyConflict.into()),
        same => Ok(same.is_some()),
    }
}

async fn insert_intent(
    db: &mut PgConnection,
    publisher: &[u8],
    intent: &Intent<'_>,
    discovered_generation: &str,
    bytes: &[u8],
) -> Result<(), Error> {
    if sqlx::query(
        "INSERT INTO wallet_market_inventory
         (operation_id,publisher,generation,discovered_generation,seller,buyer,reservation_id,parent_take_id,coins,intent)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT DO NOTHING",
    )
    .bind(intent.key)
    .bind(publisher)
    .bind(&intent.generation)
    .bind(discovered_generation)
    .bind(intent.seller)
    .bind(intent.buyer)
    .bind(intent.reservation)
    .bind(intent.parent)
    .bind(intent.coins)
    .bind(bytes)
    .execute(db)
    .await?
    .rows_affected()
        != 1
    {
        return Err(Refusal::IdempotencyConflict.into());
    }
    Ok(())
}

fn settlement_bytes(intent: &Intent<'_>) -> Result<Vec<u8>, Error> {
    encoded(&object([
        ("operation_id", text(intent.key)),
        ("reservation_id", text(intent.reservation)),
        ("buyer_account_id", text(intent.buyer)),
        ("amount", text(intent.coins)),
    ]))
}

async fn platform_admission_consistent(
    db: &mut PgConnection,
    publisher: &[u8],
    intent: &Intent<'_>,
) -> Result<bool, Error> {
    let settlement = settlement_bytes(intent)?;
    let compatible: Option<bool> = sqlx::query_scalar(
        "SELECT route='market/settlements' AND publisher=$2 AND account_id=$3
                AND request_digest=sha256($4) AND consumed_at IS NULL
         FROM wallet_coin_wire_intents WHERE operation_id=$1",
    )
    .bind(intent.key)
    .bind(publisher)
    .bind(intent.seller)
    .bind(settlement)
    .fetch_optional(db)
    .await?;
    Ok(compatible != Some(false))
}

async fn wallet_has_operation(db: &mut PgConnection, key: Uuid) -> Result<bool, Error> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM wallet_operations WHERE id=$1) OR EXISTS (SELECT FROM store_purchase_requests WHERE purchase_request_id=$1)")
            .bind(key)
            .fetch_one(db)
            .await?,
    )
}

async fn hex_digest(db: &mut PgConnection, bytes: &[u8]) -> Result<String, Error> {
    Ok(sqlx::query_scalar("SELECT encode(sha256($1),'hex')")
        .bind(bytes)
        .fetch_one(db)
        .await?)
}

#[derive(sqlx::FromRow)]
struct Evidence {
    discovered_generation: String,
    intent: Vec<u8>,
    intent_digest: String,
    platform_receipt_digest: Option<String>,
    platform_receipt: Option<Vec<u8>>,
    disposition: Option<Vec<u8>>,
    disposition_kind: Option<String>,
    release_receipt: Option<Vec<u8>>,
    gold_absence: Option<Vec<u8>>,
    gold_outcome: Option<Vec<u8>>,
    original_gold_outcome: Option<Vec<u8>>,
}

const EVIDENCE_QUERY: &str =
    "SELECT i.discovered_generation,i.intent,encode(i.intent_digest,'hex') AS intent_digest,
            encode(c.receipt_digest,'hex') AS platform_receipt_digest,
            w.receipt AS platform_receipt,d.receipt AS disposition,d.kind AS disposition_kind,
            d.release_receipt,a.evidence AS gold_absence,g.evidence AS gold_outcome,
            original.evidence AS original_gold_outcome";

const EVIDENCE_JOINS: &str = "FROM wallet_market_inventory i
     LEFT JOIN wallet_market_commits c USING (operation_id)
     LEFT JOIN wallet_coin_wire_operations w ON w.operation_id=c.operation_id
     LEFT JOIN wallet_market_dispositions d ON d.operation_id=i.operation_id
     LEFT JOIN wallet_market_gold_evidence a ON a.operation_id=i.operation_id
             AND a.generation=$2 AND a.kind='gold_absent'
     LEFT JOIN wallet_market_gold_evidence g ON g.operation_id=i.operation_id
             AND g.generation=$2 AND g.kind='terminal'
     LEFT JOIN wallet_market_gold_evidence original ON original.operation_id=i.operation_id
             AND original.generation=i.generation AND original.kind='terminal'";

impl Evidence {
    fn settlement_disposition(&self) -> Result<Value, Error> {
        if let Some(receipt) = &self.disposition {
            return Ok(object([
                (
                    "result",
                    text(
                        self.disposition_kind
                            .as_deref()
                            .ok_or(Refusal::MarketEvidenceIncomplete)?,
                    ),
                ),
                (
                    "receipt",
                    decode_receipt(
                        receipt,
                        self.disposition_kind
                            .as_deref()
                            .ok_or(Refusal::MarketEvidenceIncomplete)?,
                    )?,
                ),
                ("release_receipt", self.release_receipt()?),
            ]));
        }
        Ok(object([
            ("result", text("committed")),
            ("receipt", optional_decode(&self.platform_receipt)?),
        ]))
    }

    fn release_receipt(&self) -> Result<Value, Error> {
        self.release_receipt
            .as_deref()
            .map_or(Ok(Value::Null), |bytes| decode_receipt(bytes, "released"))
    }

    fn response(&self) -> Result<Value, Error> {
        let state =
            self.disposition_kind
                .as_deref()
                .unwrap_or(if self.platform_receipt.is_some() {
                    "committed"
                } else {
                    "interrupted"
                });
        Ok(object([
            ("state", text(state)),
            ("intent", decoded(&self.intent)?),
            ("intent_digest", text(&self.intent_digest)),
            (
                "platform_receipt_digest",
                self.platform_receipt_digest
                    .as_ref()
                    .map_or(Value::Null, text),
            ),
            ("platform_receipt", optional_decode(&self.platform_receipt)?),
            (
                "disposition",
                self.disposition
                    .as_deref()
                    .map_or(Ok(Value::Null), |bytes| decode_receipt(bytes, state))?,
            ),
            ("release_receipt", self.release_receipt()?),
            ("gold_absence", optional_decode(&self.gold_absence)?),
            ("gold_outcome", optional_decode(&self.gold_outcome)?),
            (
                "original_gold_outcome",
                optional_decode(&self.original_gold_outcome)?,
            ),
        ]))
    }
}

fn optional_decode(bytes: &Option<Vec<u8>>) -> Result<Value, Error> {
    bytes.as_deref().map_or(Ok(Value::Null), decoded)
}

async fn lookup(
    db: &mut PgConnection,
    publisher: &[u8],
    generation: &str,
    key: Uuid,
) -> Result<Option<Evidence>, Error> {
    let sql =
        format!("{EVIDENCE_QUERY} {EVIDENCE_JOINS} WHERE i.publisher=$1 AND i.operation_id=$3");
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(publisher)
        .bind(generation)
        .bind(key)
        .fetch_optional(db)
        .await?)
}

#[derive(sqlx::FromRow)]
struct ParentEntry {
    inventory_sequence: i64,
    parent_take_id: Uuid,
    offer_id: Uuid,
    generation: String,
    seller: Uuid,
    buyer: Option<Uuid>,
    coins: i64,
    price: i64,
    receipt: Vec<u8>,
}

impl ParentEntry {
    fn response(&self) -> Result<Value, Error> {
        Ok(object([
            ("state", text("reserved")),
            ("parent_take_id", text(self.parent_take_id)),
            ("offer_id", text(self.offer_id)),
            ("generation", text(self.generation.trim_start_matches('0'))),
            ("seller_account_id", text(self.seller)),
            ("buyer_account_id", self.buyer.map_or(Value::Null, text)),
            ("quantity", text(self.coins)),
            ("price", text(self.price)),
            ("platform_receipt", decoded(&self.receipt)?),
        ]))
    }
}

async fn page(pool: &PgPool, publisher: &[u8], query: &str) -> Result<Value, Error> {
    let (mut after, mut limit, mut requested_generation) = (None, None, None);
    for parameter in query.split('&') {
        match parameter.split_once('=') {
            Some(("after", cursor)) if after.is_none() => after = Some(unsigned::<i64>(cursor)?),
            Some(("limit", size)) if limit.is_none() => limit = Some(unsigned::<i64>(size)?),
            Some(("generation", value)) if requested_generation.is_none() => {
                requested_generation = Some(generation(value)?)
            }
            _ => return Err(Refusal::InvalidPage.into()),
        }
    }
    let limit = limit
        .filter(|n| (1..=100).contains(n))
        .ok_or(Refusal::InvalidPage)?;
    let requested_generation = requested_generation.ok_or(Refusal::InvalidPage)?;
    let mut tx = pool.begin().await?;
    let scope = lock_scope(&mut tx, publisher).await?;
    if requested_generation > scope.generation {
        return Err(Refusal::IdempotencyConflict.into());
    }
    let floor: Option<String> = sqlx::query_scalar(
        "SELECT inventory_floor FROM wallet_market_checkpoints WHERE publisher=$1 AND generation=$2",
    )
    .bind(publisher).bind(&requested_generation).fetch_optional(&mut *tx).await?;
    let floor = floor.as_ref().unwrap_or(&requested_generation);
    let sql = format!(
        "{EVIDENCE_QUERY},i.inventory_sequence {EVIDENCE_JOINS}
         WHERE i.publisher=$1 AND i.discovered_generation BETWEEN $3 AND $2 AND i.inventory_sequence>$4
         ORDER BY i.inventory_sequence LIMIT $5"
    );
    #[derive(sqlx::FromRow)]
    struct PageEntry {
        inventory_sequence: i64,
        #[sqlx(flatten)]
        evidence: Evidence,
    }
    let rows: Vec<PageEntry> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(publisher)
        .bind(&requested_generation)
        .bind(floor)
        .bind(after.unwrap_or(0))
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
    let parents: Vec<ParentEntry> = sqlx::query_as(
        "SELECT a.inventory_sequence,a.parent_take_id,a.offer_id,a.generation,
                a.seller,a.buyer,a.coins,a.price,w.receipt
         FROM wallet_market_take_admissions a
         JOIN wallet_coin_wire_operations w ON w.operation_id=a.reservation_id
         WHERE a.publisher=$1 AND a.generation <= $2 AND a.inventory_sequence > $3
           AND NOT EXISTS (SELECT FROM wallet_market_inventory i WHERE i.parent_take_id=a.parent_take_id
                           AND i.discovered_generation <= $2)
         ORDER BY a.inventory_sequence LIMIT $4",
    )
    .bind(publisher)
    .bind(&requested_generation)
    .bind(after.unwrap_or(0))
    .bind(limit + 1)
    .fetch_all(&mut *tx)
    .await?;
    let mut rows = rows
        .iter()
        .map(|row| (row.inventory_sequence, row.evidence.response()))
        .chain(
            parents
                .iter()
                .map(|row| (row.inventory_sequence, row.response())),
        )
        .collect::<Vec<_>>();
    rows.sort_by_key(|(sequence, _)| *sequence);
    tx.commit().await?;
    let mut entries = Vec::new();
    let mut encoded_length = 0;
    let mut rows = rows.into_iter().peekable();
    let mut last = None;
    while entries.len() < limit as usize
        && let Some((sequence, entry)) = rows.peek()
    {
        let entry = entry
            .as_ref()
            .map_err(|_| Refusal::MarketEvidenceIncomplete)?;
        // Bound the page by bytes as well as by rows.
        encoded_length += encoded(entry)?.len() + 1;
        if encoded_length > 60_000 {
            break;
        }
        last = Some(*sequence);
        entries.push(entry.clone());
        rows.next();
    }
    let cursor = if rows.peek().is_some() {
        text(last.ok_or(Refusal::MarketEvidenceIncomplete)?)
    } else {
        Value::Null
    };
    Ok(object([
        ("result", text("ok")),
        ("entries", Value::Array(entries)),
        ("next_cursor", cursor),
    ]))
}
