use super::*;
use crate::{ledger, maturity};
use sqlx::Acquire;

pub(super) async fn fence(pool: &PgPool, publisher: &[u8], body: &Value) -> Result<Value, Error> {
    let [requested_generation, floor, accounts] =
        members(body, ["generation", "restored_generation", "accounts"])?;
    let requested_generation = generation(string(requested_generation)?)?;
    let floor = generation(string(floor)?)?;
    let Value::Array(accounts) = accounts else {
        return Err(Refusal::InvalidIdentifier.into());
    };
    let requested = accounts
        .iter()
        .map(|value| id(value, false))
        .collect::<Result<Vec<_>, _>>()?;
    if requested.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(Refusal::InvalidIdentifier.into());
    }
    let mut tx = pool.begin().await?;
    let scope = lock_scope(&mut tx, publisher).await?;
    let prior = sqlx::query_scalar::<_, bool>(
        "SELECT restored_generation=$3 AND accounts=$4 FROM wallet_market_checkpoints
         WHERE publisher=$1 AND generation=$2",
    )
    .bind(publisher)
    .bind(&requested_generation)
    .bind(&floor)
    .bind(&requested)
    .fetch_optional(&mut *tx)
    .await?;
    if prior == Some(false) {
        return Err(Refusal::IdempotencyConflict.into());
    }
    if prior.is_none() {
        if requested_generation <= scope.generation || floor > scope.generation {
            return Err(Refusal::IdempotencyConflict.into());
        }
        // Carry earlier unresolved fills and earlier fills whose later Game
        // reconciliation could have been rolled back by this restore.
        let required_floor: Option<String> = sqlx::query_scalar(
            "SELECT min(i.discovered_generation) FROM wallet_market_inventory i
             WHERE i.publisher=$1 AND (
                 NOT EXISTS (SELECT FROM wallet_market_gold_evidence g
                             WHERE g.operation_id=i.operation_id AND g.kind='terminal')
                 OR EXISTS (SELECT FROM wallet_market_gold_evidence g
                            WHERE g.operation_id=i.operation_id AND g.generation >= $2)
             )",
        )
        .bind(publisher)
        .bind(&floor)
        .fetch_one(&mut *tx)
        .await?;
        let mut inventory_floor = floor.as_str();
        if let Some(required) = required_floor.as_deref() {
            inventory_floor = inventory_floor.min(required);
        }
        if scope.fenced
            && let Some(previous) = scope.inventory_floor.as_deref()
        {
            inventory_floor = inventory_floor.min(previous);
        }
        let affected: Vec<Uuid> = sqlx::query_scalar(
            "SELECT account FROM (
                SELECT unnest($3::uuid[]) AS account
                UNION SELECT seller FROM wallet_market_inventory WHERE publisher=$1 AND discovered_generation >= $2
                UNION SELECT buyer FROM wallet_market_inventory WHERE publisher=$1 AND discovered_generation >= $2
                UNION SELECT account_id FROM wallet_market_fences WHERE publisher=$1
                UNION SELECT a.seller FROM wallet_market_take_admissions a
                      WHERE a.publisher=$1 AND a.reservation_id IS NOT NULL
                        AND NOT EXISTS (SELECT FROM wallet_reservations r WHERE r.id=a.reservation_id AND r.status='released')
                        AND NOT EXISTS (SELECT FROM wallet_market_inventory i WHERE i.parent_take_id=a.parent_take_id)
                UNION SELECT a.buyer FROM wallet_market_take_admissions a
                      WHERE a.publisher=$1 AND a.reservation_id IS NOT NULL
                        AND NOT EXISTS (SELECT FROM wallet_reservations r WHERE r.id=a.reservation_id AND r.status='released')
                        AND NOT EXISTS (SELECT FROM wallet_market_inventory i WHERE i.parent_take_id=a.parent_take_id)
                UNION SELECT o.account_id FROM wallet_market_historical_receipts h
                      JOIN wallet_operations o ON o.id=h.operation_id
                      WHERE h.publisher=$1
                        AND NOT EXISTS (SELECT FROM wallet_market_commits c WHERE c.operation_id=o.id)
                UNION SELECT o.counterparty_id FROM wallet_market_historical_receipts h
                      JOIN wallet_operations o ON o.id=h.operation_id
                      WHERE h.publisher=$1
                        AND NOT EXISTS (SELECT FROM wallet_market_commits c WHERE c.operation_id=o.id)
            ) affected WHERE account IS NOT NULL ORDER BY account",
        )
        .bind(publisher).bind(inventory_floor).bind(&requested).fetch_all(&mut *tx).await?;
        for account in &affected {
            ledger::lock(&mut tx, *account).await?;
        }
        sqlx::query(
            "INSERT INTO wallet_market_checkpoints (publisher,generation,restored_generation,inventory_floor,accounts)
             VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(publisher).bind(&requested_generation).bind(&floor).bind(inventory_floor).bind(&requested).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO wallet_market_fences (publisher,generation,account_id)
             SELECT $1,$2,unnest($3::uuid[])",
        )
        .bind(publisher)
        .bind(&requested_generation)
        .bind(&affected)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE wallet_market_scopes SET generation=$2 WHERE publisher=$1")
            .bind(publisher)
            .bind(&requested_generation)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(object([("result", text("fenced"))]))
}

pub(super) async fn reopen(pool: &PgPool, publisher: &[u8], body: &Value) -> Result<Value, Error> {
    let [requested_generation, digest_value] =
        members(body, ["generation", "game_checkpoint_digest"])?;
    let requested_generation = generation(string(requested_generation)?)?;
    let digest = digest(digest_value)?;
    let mut tx = pool.begin().await?;
    let scope = lock_scope(&mut tx, publisher).await?;
    let prior: Option<Option<bool>> = sqlx::query_scalar(
        "SELECT game_checkpoint_digest=decode($3,'hex') FROM wallet_market_checkpoints
         WHERE publisher=$1 AND generation=$2",
    )
    .bind(publisher)
    .bind(&requested_generation)
    .bind(digest)
    .fetch_optional(&mut *tx)
    .await?;
    match prior {
        Some(Some(true)) => return Ok(object([("result", text("reopened"))])),
        Some(None) if requested_generation == scope.generation => {}
        _ => return Err(Refusal::IdempotencyConflict.into()),
    }
    let floor = scope.restoring()?;
    let unresolved: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT FROM wallet_market_inventory i
             WHERE i.publisher=$1 AND i.discovered_generation BETWEEN $3 AND $2 AND NOT EXISTS (
                 SELECT FROM wallet_market_gold_evidence g
                 WHERE g.operation_id=i.operation_id AND g.generation=$2 AND g.kind='terminal'
             )
         ) OR EXISTS (
             SELECT FROM wallet_market_historical_receipts h
             WHERE h.publisher=$1
               AND NOT EXISTS (SELECT FROM wallet_market_commits c WHERE c.operation_id=h.operation_id)
         ) OR EXISTS (
             SELECT FROM wallet_market_take_admissions a
             WHERE a.publisher=$1 AND a.reservation_id IS NOT NULL
               AND NOT EXISTS (SELECT FROM wallet_reservations r WHERE r.id=a.reservation_id AND r.status='released')
               AND NOT EXISTS (SELECT FROM wallet_market_inventory i WHERE i.parent_take_id=a.parent_take_id)
         )",
    )
    .bind(publisher).bind(&requested_generation).bind(floor).fetch_one(&mut *tx).await?;
    if unresolved {
        return Err(Refusal::MarketEvidenceIncomplete.into());
    }
    let accounts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT account_id FROM wallet_market_fences WHERE publisher=$1 ORDER BY account_id",
    )
    .bind(publisher).fetch_all(&mut *tx).await?;
    for account in accounts {
        ledger::lock(&mut tx, account).await?;
    }
    sqlx::query("DELETE FROM wallet_market_fences WHERE publisher=$1")
        .bind(publisher)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE wallet_market_checkpoints SET game_checkpoint_digest=decode($3,'hex')
         WHERE publisher=$1 AND generation=$2",
    )
    .bind(publisher)
    .bind(requested_generation)
    .bind(digest)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(object([("result", text("reopened"))]))
}

async fn lock_fenced_accounts(
    db: &mut PgConnection,
    publisher: &[u8],
    generation: &str,
    intent: &Intent<'_>,
) -> Result<(), Error> {
    for account in crate::lock_order(intent.seller, intent.buyer) {
        ledger::lock(db, account).await?;
        let fenced: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM wallet_market_fences
                            WHERE publisher=$1 AND generation=$2 AND account_id=$3)",
        )
        .bind(publisher)
        .bind(generation)
        .bind(account)
        .fetch_one(&mut *db)
        .await?;
        if !fenced {
            return Err(Refusal::MarketEvidenceIncomplete.into());
        }
    }
    Ok(())
}

pub(super) async fn no_settlement(
    pool: &PgPool,
    publisher: &[u8],
    body: &Value,
) -> Result<Value, Error> {
    let [requested_generation, intent_body] = members(body, ["generation", "intent"])?;
    let requested_generation = generation(string(requested_generation)?)?;
    let intent = Intent::decode(intent_body)?;
    let bytes = encoded(intent_body)?;
    let mut tx = pool.begin().await?;
    lock_key(&mut tx, intent.key, true).await?;
    let scope = lock_scope(&mut tx, publisher).await?;
    scope.bind(&intent)?;
    let prior = prior_intent(&mut tx, publisher, intent.key, &bytes).await?;
    if prior
        && let Some(evidence) =
            lookup(&mut tx, publisher, &requested_generation, intent.key).await?
        && (evidence.disposition.is_some() || evidence.platform_receipt.is_some())
    {
        return evidence.settlement_disposition();
    }
    if requested_generation != scope.generation {
        return Err(Refusal::IdempotencyConflict.into());
    }
    if intent.generation >= requested_generation {
        return Err(Refusal::MarketEvidenceIncomplete.into());
    }
    scope.restoring()?;
    lock_fenced_accounts(&mut tx, publisher, &requested_generation, &intent).await?;
    if !prior && wallet_has_operation(&mut tx, intent.key).await? {
        let receipt =
            adopt_historical(&mut tx, publisher, &requested_generation, &intent, &bytes).await?;
        tx.commit().await?;
        return Ok(receipt);
    }
    if !platform_admission_consistent(&mut tx, publisher, &intent).await? {
        return Err(Refusal::MarketEvidenceIncomplete.into());
    }
    let take = if intent.parent.is_some() {
        take_reserve_matches(&mut tx, publisher, &intent, true).await?
    } else {
        None
    };
    if take == Some(false) {
        return Err(Refusal::MarketEvidenceIncomplete.into());
    }
    // A lookup miss is only negative evidence under the settlement key lock
    // and the authenticated current checkpoint, with both wallets fenced.
    if !prior {
        insert_intent(&mut tx, publisher, &intent, &requested_generation, &bytes).await?;
    }
    if wallet_has_operation(&mut tx, intent.key).await? {
        return Err(Refusal::MarketEvidenceIncomplete.into());
    }
    let intent_digest = hex_digest(&mut tx, &bytes).await?;
    let tombstone = encoded(&disposition(
        "no_settlement",
        intent.key,
        &requested_generation,
        &intent_digest,
    ))?;
    let (release_id, release_receipt) = if let Some(parent) = intent.parent {
        if take.is_none() {
            // Retain the Game-only fill as unresolved if its reserve is absent.
            tx.commit().await?;
            return Err(Refusal::MarketEvidenceIncomplete.into());
        }
        let operation = Uuid::now_v7();
        let mut release_tx = tx.begin().await?;
        if let Err(error) = release_reserve(&mut release_tx, &intent, parent, operation).await {
            release_tx.rollback().await?;
            tx.commit().await?;
            return Err(error);
        }
        release_tx.commit().await?;
        let tombstone_digest = hex_digest(&mut tx, &tombstone).await?;
        (
            Some(operation),
            Some(encoded(&release(
                &intent,
                parent,
                operation,
                &tombstone_digest,
            ))?),
        )
    } else {
        (None, None)
    };
    sqlx::query(
        "INSERT INTO wallet_market_dispositions
         (operation_id,kind,receipt,release_operation_id,release_receipt)
         VALUES ($1,'no_settlement',$2,$3,$4)",
    )
    .bind(intent.key)
    .bind(tombstone)
    .bind(release_id)
    .bind(release_receipt)
    .execute(&mut *tx)
    .await?;
    let value = lookup(&mut tx, publisher, &requested_generation, intent.key)
        .await?
        .ok_or(Refusal::MarketEvidenceIncomplete)?
        .settlement_disposition()?;
    tx.commit().await?;
    Ok(value)
}

async fn adopt_historical(
    db: &mut PgConnection,
    publisher: &[u8],
    generation: &str,
    intent: &Intent<'_>,
    bytes: &[u8],
) -> Result<Value, Error> {
    // The missing gold-side fields come from the authenticated authority.
    // Every Wallet-side field must match the immutable operation and wire
    // binding. An unindexed or conflicting operation keeps the fence closed.
    let exact: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT FROM wallet_market_historical_receipts h
             JOIN wallet_market_settlement_receipts w USING (operation_id,publisher)
             JOIN wallet_operations o ON o.id=h.operation_id
             JOIN wallet_operations r ON r.id=o.reference_id
             LEFT JOIN wallet_market_take_admissions a ON a.reservation_id=r.id
             WHERE h.operation_id=$1 AND h.publisher=$2 AND w.request_digest=sha256($3)
               AND o.kind='settlement' AND o.account_id=$4 AND o.counterparty_id=$5
               AND o.reference_id=$6 AND o.amount=$7 AND r.kind='reserve' AND r.account_id=$4
               AND CASE WHEN r.reason ~ '^gold-price:[1-9][0-9]{0,18}$'
                   THEN substring(r.reason FROM 12)::numeric <= $8::bigint ELSE false END
               AND (w.version=1 OR EXISTS (
                    SELECT FROM wallet_coin_wire_operations rw WHERE rw.operation_id=r.id
                      AND rw.publisher=$2 AND rw.route='market/offers'
               ))
               AND a.parent_take_id IS NOT DISTINCT FROM $9
               AND ($9 IS NULL OR (a.publisher=$2 AND a.seller=$4 AND a.offer_id=$10
                    AND a.coins=$7 AND a.price=$8 AND a.generation<=$11
                    AND (a.buyer IS NULL OR a.buyer=$5)))
         )",
    )
    .bind(intent.key)
    .bind(publisher)
    .bind(settlement_request(intent)?)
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
    if !exact {
        return Err(Refusal::MarketEvidenceIncomplete.into());
    }
    insert_intent(db, publisher, intent, generation, bytes).await?;
    record_commit(db, intent.key).await?;
    lookup(db, publisher, generation, intent.key)
        .await?
        .ok_or_else(|| Refusal::MarketEvidenceIncomplete.into())
        .and_then(|evidence| evidence.settlement_disposition())
}

async fn release_reserve(
    db: &mut PgConnection,
    intent: &Intent<'_>,
    parent: Uuid,
    operation: Uuid,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id)
         VALUES ($1,'release',$2,$3,$4)",
    )
    .bind(operation)
    .bind(intent.seller)
    .bind(intent.coins)
    .bind(parent)
    .execute(&mut *db)
    .await?;
    let now = maturity::clock(db).await?;
    maturity::restore(
        db,
        intent.seller,
        operation,
        parent,
        intent.coins,
        -intent.coins,
        now,
    )
    .await?;
    sqlx::query("UPDATE wallet_reservations SET status='released',updated_at=now() WHERE id=$1")
        .bind(parent)
        .execute(&mut *db)
        .await?;
    maturity::snapshot(db, operation, intent.seller, Some(now)).await
}

pub(super) async fn publish_outcome(
    pool: &PgPool,
    publisher: &[u8],
    body: &Value,
) -> Result<Value, Error> {
    let [
        key,
        requested_generation,
        state,
        intent_digest,
        platform_digest,
        durable,
        holds,
        parent,
        release_digest,
        no_execution,
    ] = members(
        body,
        [
            "operation_id",
            "generation",
            "state",
            "intent_digest",
            "platform_receipt_digest",
            "evidence_digest",
            "hold_disposition_digest",
            "parent_receipt_digest",
            "release_receipt_digest",
            "gold_no_execution_digest",
        ],
    )?;
    let key = id(key, true)?;
    let requested_generation = generation(string(requested_generation)?)?;
    let state = string(state)?;
    let intent_digest = digest(intent_digest)?;
    let platform_digest = digest(platform_digest)?;
    digest(durable)?;
    let kind = match state {
        "gold_absent" => {
            // The authenticated Game authority attests both verified absence
            // and its durable tombstone against late gold execution.
            digest(no_execution)?;
            "gold_absent"
        }
        "committed" | "no_settlement" | "reversed" => "terminal",
        _ => return Err(Refusal::InvalidIdentifier.into()),
    };
    if kind == "terminal" && *no_execution != Value::Null {
        return Err(Refusal::InvalidIdentifier.into());
    }
    let bytes = encoded(body)?;
    let mut tx = pool.begin().await?;
    lock_key(&mut tx, key, true).await?;
    let scope = lock_scope(&mut tx, publisher).await?;
    let evidence = lookup(&mut tx, publisher, &requested_generation, key)
        .await?
        .ok_or(Refusal::MarketEvidenceIncomplete)?;
    let previous = if kind == "terminal" {
        &evidence.gold_outcome
    } else {
        &evidence.gold_absence
    };
    let reply = object([
        ("result", text("recorded")),
        ("evidence_digest", text(hex_digest(&mut tx, &bytes).await?)),
    ]);
    if let Some(previous) = previous {
        if *previous == bytes {
            return Ok(reply);
        }
        return Err(Refusal::IdempotencyConflict.into());
    }
    let value = decoded(&evidence.intent)?;
    let intent = Intent::decode(&value)?;
    if requested_generation != scope.generation
        || !scope.covers(&evidence.discovered_generation)
        || evidence.intent_digest != intent_digest
    {
        return Err(Refusal::IdempotencyConflict.into());
    }
    let expected = match (state, evidence.disposition_kind.as_deref()) {
        ("committed", None) if evidence.gold_absence.is_none() => evidence.platform_receipt_digest,
        ("gold_absent", None) if evidence.gold_outcome.is_none() => {
            scope.restoring()?;
            lock_fenced_accounts(&mut tx, publisher, &requested_generation, &intent).await?;
            evidence.platform_receipt_digest
        }
        ("no_settlement", Some("no_settlement")) | ("reversed", Some("reversed")) => {
            scope.restoring()?;
            digest(holds)?;
            if intent.parent.is_some() && state == "no_settlement" {
                digest(parent)?;
                let release = evidence
                    .release_receipt
                    .as_deref()
                    .ok_or(Refusal::MarketEvidenceIncomplete)?;
                if hex_digest(&mut tx, release).await? != digest(release_digest)? {
                    return Err(Refusal::IdempotencyConflict.into());
                }
            }
            Some(
                hex_digest(
                    &mut tx,
                    &evidence
                        .disposition
                        .ok_or(Refusal::MarketEvidenceIncomplete)?,
                )
                .await?,
            )
        }
        _ => None,
    };
    if expected.as_deref() != Some(platform_digest)
        || (matches!(state, "committed" | "gold_absent") && *holds != Value::Null)
        || (!(intent.parent.is_some() && state == "no_settlement")
            && (*parent != Value::Null || *release_digest != Value::Null))
    {
        return Err(Refusal::IdempotencyConflict.into());
    }
    sqlx::query("INSERT INTO wallet_market_gold_evidence VALUES ($1,$2,$3,$4)")
        .bind(key)
        .bind(requested_generation)
        .bind(kind)
        .bind(bytes)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(reply)
}

pub(super) async fn reverse(pool: &PgPool, publisher: &[u8], body: &Value) -> Result<Value, Error> {
    let [key, requested_generation, absence] =
        members(body, ["operation_id", "generation", "gold_absence_digest"])?;
    let key = id(key, true)?;
    let requested_generation = generation(string(requested_generation)?)?;
    let absence = digest(absence)?;
    let mut tx = pool.begin().await?;
    lock_key(&mut tx, key, true).await?;
    let scope = lock_scope(&mut tx, publisher).await?;
    let evidence = lookup(&mut tx, publisher, &requested_generation, key)
        .await?
        .ok_or(Refusal::MarketEvidenceIncomplete)?;
    if let Some(bytes) = evidence.disposition {
        let receipt = decode_receipt(
            &bytes,
            evidence
                .disposition_kind
                .as_deref()
                .ok_or(Refusal::MarketEvidenceIncomplete)?,
        )?;
        if evidence.disposition_kind.as_deref() == Some("reversed")
            && receipt.get("gold_absence_digest").map(string).transpose()? == Some(absence)
            && receipt.get("generation").map(string).transpose()?
                == Some(requested_generation.trim_start_matches('0'))
        {
            return Ok(receipt);
        }
        return Err(Refusal::IdempotencyConflict.into());
    }
    let value = decoded(&evidence.intent)?;
    let intent = Intent::decode(&value)?;
    let platform_digest = evidence
        .platform_receipt_digest
        .ok_or(Refusal::MarketEvidenceIncomplete)?;
    let game = evidence
        .gold_absence
        .ok_or(Refusal::MarketEvidenceIncomplete)?;
    if scope.generation != requested_generation
        || !scope.covers(&evidence.discovered_generation)
        || hex_digest(&mut tx, &game).await? != absence
        || evidence.gold_outcome.is_some()
    {
        return Err(Refusal::MarketEvidenceIncomplete.into());
    }
    scope.restoring()?;
    lock_fenced_accounts(&mut tx, publisher, &requested_generation, &intent).await?;
    let operation = Uuid::now_v7();
    let restored = reverse_wallet(&mut tx, &intent, operation).await?;
    let receipt = reversal(
        &intent,
        operation,
        &requested_generation,
        &platform_digest,
        absence,
        restored,
    );
    sqlx::query(
        "INSERT INTO wallet_market_dispositions (operation_id,kind,receipt,reversal_operation_id)
         VALUES ($1,'reversed',$2,$3)",
    )
    .bind(key)
    .bind(encoded(&receipt)?)
    .bind(operation)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(receipt)
}

async fn reverse_wallet(
    db: &mut PgConnection,
    intent: &Intent<'_>,
    operation: Uuid,
) -> Result<bool, Error> {
    let (status, consumed): (String, i64) = sqlx::query_as(
        "SELECT status,consumed FROM wallet_reservations WHERE id=$1 AND account_id=$2 FOR UPDATE",
    )
    .bind(intent.reservation)
    .bind(intent.seller)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(Refusal::MarketEvidenceIncomplete)?;
    if consumed < intent.coins || !matches!(status.as_str(), "active" | "captured" | "released") {
        return Err(Refusal::MarketEvidenceIncomplete.into());
    }
    let restore_reservation = status != "released";
    let reason = if restore_reservation {
        "restore-reservation"
    } else {
        "restore-released-coins"
    };
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,counterparty_id,amount,reference_id,reason)
         VALUES ($1,'market_reversal',$2,$3,$4,$5,$6)",
    )
    .bind(operation).bind(intent.buyer).bind(intent.seller).bind(intent.coins).bind(intent.key)
    .bind(reason).execute(&mut *db).await?;
    let now = maturity::clock(db).await?;
    // Recovery requires the full debit from eligible funds. Any refusal rolls
    // back the disposition and leaves the existing checkpoint closed.
    crate::debt::check_spendable_balance_in(db, intent.buyer).await?;
    crate::outgoing::check_provider_loss(db, intent.buyer).await?;
    maturity::allocate(
        db,
        operation,
        intent.buyer,
        intent.coins,
        maturity::Spend::Eligible,
        Some(now),
    )
    .await?;
    ledger::insert_entry(db, operation, intent.buyer, -intent.coins, 0).await?;
    if restore_reservation {
        let invalid_lot: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT FROM wallet_lot_allocations a
                 JOIN wallet_purchase_lots l USING (purchase_id)
                 WHERE a.operation_id=$1 AND (
                     EXISTS (SELECT FROM coin_purchase_reversals r WHERE r.order_id=l.purchase_id)
                     OR EXISTS (SELECT FROM payment_intents p WHERE p.id=l.credit_operation_id
                                AND p.state IN ('refunded','chargeback'))
                 )
             )",
        )
        .bind(intent.key)
        .fetch_one(&mut *db)
        .await?;
        if invalid_lot {
            return Err(Refusal::MarketEvidenceIncomplete.into());
        }
        ledger::credit_deltas(db, operation, intent.seller, 0, intent.coins).await?;
        sqlx::query(
            "UPDATE wallet_reservations SET consumed=consumed-$2,status='active',updated_at=now()
             WHERE id=$1",
        )
        .bind(intent.reservation)
        .bind(intent.coins)
        .execute(&mut *db)
        .await?;
    } else {
        // A previously cancelled offer stays closed. Return the actual funding
        // of this fill through the maturity and debt journal.
        // The buyer's allocations use the same operation, so use a distinct
        // journal position for the seller's returned lots.
        maturity::restore(
            db,
            intent.seller,
            operation,
            intent.key,
            intent.coins,
            0,
            now,
        )
        .await?;
    }
    maturity::snapshot(db, operation, intent.buyer, Some(now)).await?;
    maturity::snapshot(db, operation, intent.seller, Some(now)).await?;
    Ok(restore_reservation)
}
