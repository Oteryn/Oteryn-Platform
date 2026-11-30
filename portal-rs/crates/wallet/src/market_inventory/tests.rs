use super::*;

const BASE: &str = "/internal/v2/coins/market";
const HOLD_DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const GAME_DIGEST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Market {
    db: Fixture,
    router: Router,
    reservation: Uuid,
    offer: Uuid,
}

impl Market {
    async fn open(manual_buy: bool) -> TestResult<Self> {
        let db = Fixture::open().await?;
        provision_scope(&db).await?;
        let router = db.router(true, true)?;
        let reservation = Uuid::now_v7();
        let offer = if manual_buy {
            Uuid::now_v7()
        } else {
            reservation
        };
        if manual_buy {
            let admission = format!(
                r#"{{"parent_take_id":"{reservation}","offer_id":"{offer}","seller_account_id":"{}","quantity":"10","price":"15","generation":"1"}}"#,
                db.sender
            );
            let recorded = call(
                &router,
                &format!("{BASE}/inventory/reserve-take"),
                Some(&admission),
                true,
            )
            .await?;
            assert_eq!(recorded.0, StatusCode::OK, "{recorded:?}");
            assert_eq!(
                recorded,
                call(
                    &router,
                    &format!("{BASE}/inventory/reserve-take"),
                    Some(&admission),
                    true
                )
                .await?
            );
        }
        let session = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash,
                native_generation,game_generation)
             SELECT $1,id,'game','fixture',native_security_generation,game_auth_generation
             FROM accounts WHERE id=$2",
        )
        .bind(session)
        .bind(db.sender)
        .execute(&db.pool)
        .await?;
        let intent = Uuid::now_v7();
        let body = format!(
            r#"{{"operation_id":"{reservation}","seller_account_id":"{}","amount":"10","gold_price":"15","intent_id":"{intent}","session_id":"{session}"}}"#,
            db.sender
        );
        approve(
            &db,
            reservation,
            "market/offers",
            intent,
            Some(session),
            &body,
        )
        .await?;
        let reserved = call(&router, &format!("{BASE}/offers"), Some(&body), true).await?;
        assert_eq!(reserved.0, StatusCode::OK, "{reserved:?}");
        Ok(Self {
            db,
            router,
            reservation,
            offer,
        })
    }

    fn intent(&self, key: Uuid, coins: i64) -> Value {
        market_intent(&self.db, key, self.reservation, self.offer, coins)
    }

    async fn request(&self, path: &str, body: Option<&Value>) -> TestResult<(StatusCode, Value)> {
        let raw = body.map(json).transpose()?;
        let (status, bytes) = call(
            &self.router,
            &format!("{BASE}/{path}"),
            raw.as_deref(),
            true,
        )
        .await?;
        Ok((status, canonical::decode(&bytes, 65536, 16)?))
    }

    async fn ok(&self, path: &str, body: Option<&Value>) -> TestResult<Value> {
        let (status, value) = self.request(path, body).await?;
        assert_eq!(status, StatusCode::OK, "{path}: {value:?}");
        Ok(value)
    }

    async fn prepare(&self, key: Uuid, amount: i64) -> TestResult<Value> {
        let body = object([
            ("operation_id", text(key)),
            ("reservation_id", text(self.reservation)),
            ("buyer_account_id", text(self.db.buyer)),
            ("amount", text(amount)),
        ]);
        // The approval belongs to the seller whose reserve will be consumed.
        approve(
            &self.db,
            key,
            "market/settlements",
            Uuid::now_v7(),
            None,
            &json(&body)?,
        )
        .await?;
        Ok(body)
    }

    async fn commit_lost_response(&self, key: Uuid, amount: i64) -> TestResult<Value> {
        self.ok("inventory/gold-intent", Some(&self.intent(key, amount)))
            .await?;
        let body = self.prepare(key, amount).await?;
        self.drop_settlement_response(&body).await?;
        Ok(body)
    }

    async fn drop_settlement_response(&self, body: &Value) -> TestResult {
        // Run through the normal route and discard the response body.
        let mut request = Request::post(format!("{BASE}/settlements"))
            .header("content-type", "application/json")
            .body(Body::from(json(body)?))?;
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
                PEER,
            )?));
        let response = self.router.clone().oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::OK);
        drop(response);
        Ok(())
    }

    async fn fence(&self) -> TestResult<Value> {
        let accounts = lock_order(self.db.sender, self.db.buyer);
        self.ok(
            "inventory/fence",
            Some(&object([
                ("generation", text(2)),
                ("restored_generation", text(1)),
                (
                    "accounts",
                    Value::Array(accounts.into_iter().map(text).collect()),
                ),
            ])),
        )
        .await
    }

    async fn page(&self, generation: u8, limit: u8, cursor: &str) -> TestResult<Value> {
        self.ok(
            &format!("inventory?after={cursor}&limit={limit}&generation={generation}"),
            None,
        )
        .await
    }

    async fn assert_reopen_blocked(&self) -> TestResult {
        let (status, value) = self
            .request("inventory/reopen", Some(&reopen_body()))
            .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(field(&value, "result")?, "market_evidence_incomplete");
        Ok(())
    }
}

pub(super) async fn provision_scope(db: &Fixture) -> TestResult {
    let publisher = [vec![1, PEER.len().try_into()?], PEER.as_bytes().to_vec()].concat();
    sqlx::query(
        "INSERT INTO wallet_market_scopes(publisher,authority,world,generation)
         VALUES ($1,'game','world','00000000000000000001')",
    )
    .bind(publisher)
    .execute(&db.pool)
    .await?;
    Ok(())
}

pub(super) fn market_intent(
    db: &Fixture,
    key: Uuid,
    reservation: Uuid,
    offer: Uuid,
    coins: i64,
) -> Value {
    let manual_buy = reservation != offer;
    object([
        ("operation_id", text(key)),
        ("authority", text("game")),
        ("world", text("world")),
        ("generation", text(1)),
        ("seller_account_id", text(db.sender)),
        ("buyer_account_id", text(db.buyer)),
        ("seller_actor_id", text(123)),
        ("buyer_actor_id", text(456)),
        ("offer_id", text(offer)),
        ("reservation_id", text(reservation)),
        (
            "parent_take_id",
            if manual_buy {
                text(reservation)
            } else {
                Value::Null
            },
        ),
        ("quantity", text(coins)),
        ("price", text(15)),
        ("gold_amount", text(15 * coins)),
        (
            "hold_source",
            text(if manual_buy {
                "manual_buy"
            } else {
                "take_escrow"
            }),
        ),
        ("gold_debit", text(15 * coins + 1)),
        ("seller_gold_credit", text(15 * coins - 2)),
        ("fees", text(2)),
        ("price_improvement", text(1)),
        ("hold_evidence_digest", text(HOLD_DIGEST)),
    ])
}

pub(super) fn json(value: &Value) -> TestResult<String> {
    Ok(String::from_utf8(canonical::encode(value)?)?)
}

fn field<'a>(value: &'a Value, name: &str) -> TestResult<&'a str> {
    match value.get(name) {
        Some(Value::String(value)) => Ok(value),
        _ => Err(format!("missing {name} in {value:?}").into()),
    }
}

fn entries(page: &Value) -> TestResult<&[Value]> {
    match page.get("entries") {
        Some(Value::Array(entries)) => Ok(entries),
        _ => Err(format!("invalid inventory page {page:?}").into()),
    }
}

fn tombstone_request(intent: Value) -> Value {
    object([("generation", text(2)), ("intent", intent)])
}

fn reopen_body() -> Value {
    object([
        ("generation", text(2)),
        ("game_checkpoint_digest", text(GAME_DIGEST)),
    ])
}

async fn digest_value(pool: &PgPool, value: &Value) -> TestResult<String> {
    Ok(sqlx::query_scalar("SELECT encode(sha256($1),'hex')")
        .bind(canonical::encode(value)?)
        .fetch_one(pool)
        .await?)
}

async fn outcome(market: &Market, row: &Value, status: &str, generation: u8) -> TestResult<Value> {
    let intent = row.get("intent").ok_or("inventory intent")?;
    let terminal_disposition = matches!(status, "no_settlement" | "reversed");
    let platform_digest = if terminal_disposition {
        digest_value(
            &market.db.pool,
            row.get("disposition").ok_or("disposition")?,
        )
        .await?
    } else {
        field(row, "platform_receipt_digest")?.to_owned()
    };
    let release = match row.get("release_receipt") {
        Some(receipt) if *receipt != Value::Null => {
            text(digest_value(&market.db.pool, receipt).await?)
        }
        _ => Value::Null,
    };
    Ok(object([
        ("operation_id", text(field(intent, "operation_id")?)),
        ("generation", text(generation)),
        ("state", text(status)),
        ("intent_digest", text(field(row, "intent_digest")?)),
        ("platform_receipt_digest", text(platform_digest)),
        ("evidence_digest", text(GAME_DIGEST)),
        (
            "hold_disposition_digest",
            if terminal_disposition {
                text(HOLD_DIGEST)
            } else {
                Value::Null
            },
        ),
        (
            "parent_receipt_digest",
            if release != Value::Null {
                text(HOLD_DIGEST)
            } else {
                Value::Null
            },
        ),
        ("release_receipt_digest", release),
        (
            "gold_no_execution_digest",
            if status == "gold_absent" {
                text(HOLD_DIGEST)
            } else {
                Value::Null
            },
        ),
    ]))
}

#[tokio::test]
async fn inventory_row_committed_with_settlement() -> TestResult {
    let market = Market::open(false).await?;
    let key = Uuid::now_v7();
    let request = market.prepare(key, 4).await?;
    let (status, value) = market.request("settlements", Some(&request)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(field(&value, "result")?, "market_evidence_incomplete");
    market
        .ok("inventory/gold-intent", Some(&market.intent(key, 4)))
        .await?;
    market.drop_settlement_response(&request).await?;
    let page = market.page(1, 20, "0").await?;
    let [row] = entries(&page)? else {
        return Err("expected one Wallet commit".into());
    };
    assert_eq!(field(row, "state")?, "committed");
    assert_eq!(row.get("intent"), Some(&market.intent(key, 4)));
    assert_eq!(
        field(row, "intent_digest")?,
        digest_value(&market.db.pool, &market.intent(key, 4)).await?
    );
    let receipt = row.get("platform_receipt").ok_or("Wallet receipt")?;
    assert_eq!(
        field(row, "platform_receipt_digest")?,
        digest_value(&market.db.pool, receipt).await?
    );
    assert_eq!(
        market
            .ok("settlements", Some(&request))
            .await?
            .get("receipt"),
        Some(receipt)
    );
    let balance = sqlx::query_scalar::<_, i64>(
        "SELECT sum(available_delta)::bigint FROM wallet_entries WHERE account_id=$1",
    )
    .bind(market.db.buyer)
    .fetch_one(&market.db.pool)
    .await?;
    assert_eq!(balance, 4);
    market.db.close().await
}

#[tokio::test]
async fn gold_intent_exact_retry_and_conflict() -> TestResult {
    let market = Market::open(false).await?;
    let key = Uuid::now_v7();
    let intent = market.intent(key, 4);
    let reply = market.ok("inventory/gold-intent", Some(&intent)).await?;
    assert_eq!(
        market.ok("inventory/gold-intent", Some(&intent)).await?,
        reply
    );
    assert_eq!(
        market
            .request("inventory/gold-intent", Some(&market.intent(key, 5)))
            .await?
            .0,
        StatusCode::CONFLICT
    );
    let disabled = market.db.router(true, false)?;
    let path = format!("{BASE}/inventory?limit=10&generation=1");
    assert_eq!(
        call(&disabled, &path, None, true).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        call(&market.router, &path, None, false).await?.0,
        StatusCode::UNAUTHORIZED
    );
    market.db.close().await
}

#[tokio::test]
async fn gold_outcome_requires_commit_and_exact_retry() -> TestResult {
    let market = Market::open(false).await?;
    let key = Uuid::now_v7();
    market
        .ok("inventory/gold-intent", Some(&market.intent(key, 4)))
        .await?;
    let premature = object([
        ("operation_id", text(key)),
        ("generation", text(1)),
        ("state", text("committed")),
        ("intent_digest", text(HOLD_DIGEST)),
        ("platform_receipt_digest", text(HOLD_DIGEST)),
        ("evidence_digest", text(GAME_DIGEST)),
        ("hold_disposition_digest", Value::Null),
        ("parent_receipt_digest", Value::Null),
        ("release_receipt_digest", Value::Null),
        ("gold_no_execution_digest", Value::Null),
    ]);
    assert_eq!(
        market
            .request("inventory/gold-outcome", Some(&premature))
            .await?
            .0,
        StatusCode::CONFLICT
    );
    market.commit_lost_response(key, 4).await?;
    let page = market.page(1, 20, "0").await?;
    let body = outcome(&market, &entries(&page)?[0], "committed", 1).await?;
    let receipt = market.ok("inventory/gold-outcome", Some(&body)).await?;
    assert_eq!(
        market.ok("inventory/gold-outcome", Some(&body)).await?,
        receipt
    );
    let Value::Object(mut fields) = body else {
        return Err("outcome object".into());
    };
    fields[5].1 = text(HOLD_DIGEST);
    assert_eq!(
        market
            .request("inventory/gold-outcome", Some(&Value::Object(fields)))
            .await?
            .0,
        StatusCode::CONFLICT
    );
    market.db.close().await
}

#[tokio::test]
async fn inventory_pages_are_stable_and_complete() -> TestResult {
    let market = Market::open(false).await?;
    let [tombstone, interrupted, committed] = std::array::from_fn(|_| Uuid::now_v7());
    market.commit_lost_response(committed, 2).await?;
    let page = market.page(1, 10, "0").await?;
    let ack = outcome(&market, &entries(&page)?[0], "committed", 1).await?;
    market.ok("inventory/gold-outcome", Some(&ack)).await?;
    market
        .ok(
            "inventory/gold-intent",
            Some(&market.intent(interrupted, 2)),
        )
        .await?;
    market.fence().await?;
    let first = market.page(2, 1, "0").await?;
    market
        .ok(
            "inventory/no-settlement",
            Some(&tombstone_request(market.intent(tombstone, 2))),
        )
        .await?;
    assert_eq!(market.page(2, 1, "0").await?, first);
    let second = market.page(2, 1, field(&first, "next_cursor")?).await?;
    let third = market.page(2, 1, field(&second, "next_cursor")?).await?;
    for (page, expected, key) in [
        (&first, "committed", committed),
        (&second, "interrupted", interrupted),
        (&third, "no_settlement", tombstone),
    ] {
        let [row] = entries(page)? else {
            return Err("expected a single row".into());
        };
        assert_eq!(field(row, "state")?, expected);
        assert_eq!(
            field(row.get("intent").ok_or("intent")?, "operation_id")?,
            key.to_string()
        );
    }
    assert_eq!(third.get("next_cursor"), Some(&Value::Null));
    market.db.close().await
}

#[tokio::test]
async fn restore_fence_covers_fresh_debit_reserve_and_settlement_only_in_scope() -> TestResult {
    let market = Market::open(false).await?;
    let fill = Uuid::now_v7();
    let settlement = market.prepare(fill, 3).await?;
    market
        .ok("inventory/gold-intent", Some(&market.intent(fill, 3)))
        .await?;
    market.fence().await?;
    let ledger = Ledger::new(
        market.db.pool.clone(),
        WalletFlags { enabled: true },
        DatabasePolicy,
        DatabasePolicy,
        DatabasePolicy,
    )
    .with_coin_maturity(true);
    assert!(matches!(
        ledger.reserve(Uuid::now_v7(), market.db.sender, 1).await,
        Err(Error::Refused(Refusal::MarketRestoreFenced))
    ));
    let mut tx = market.db.pool.begin().await?;
    lock(&mut tx, market.db.sender).await?;
    assert!(matches!(
        entry(&mut tx, Uuid::now_v7(), market.db.sender, -1, 0).await,
        Err(Error::Refused(Refusal::MarketRestoreFenced))
    ));
    tx.rollback().await?;
    let (status, value) = market.request("settlements", Some(&settlement)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(field(&value, "result")?, "market_restore_fenced");
    let other = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,status,password_hash,locale) VALUES($1,$2,now(),'active','test','en')")
        .bind(other).bind(format!("coin-{other}@example.invalid")).execute(&market.db.pool).await?;
    let mut tx = market.db.pool.begin().await?;
    lock(&mut tx, other).await?;
    let key = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,10)",
    )
    .bind(key)
    .bind(other)
    .execute(&mut *tx)
    .await?;
    entry(&mut tx, key, other, 10, 0).await?;
    tx.commit().await?;
    assert_eq!(ledger.reserve(Uuid::now_v7(), other, 3).await?.amount, 3);
    market.db.close().await
}

#[tokio::test]
async fn no_settlement_tombstone_blocks_late_settlement() -> TestResult {
    let market = Market::open(false).await?;
    let fill = Uuid::now_v7();
    let settlement = market.prepare(fill, 3).await?;
    let request = tombstone_request(market.intent(fill, 3));
    assert_eq!(
        market
            .request("inventory/no-settlement", Some(&request))
            .await?
            .0,
        StatusCode::CONFLICT
    );
    market.fence().await?;
    let terminal = market.ok("inventory/no-settlement", Some(&request)).await?;
    assert_eq!(field(&terminal, "result")?, "no_settlement");
    assert_eq!(
        market.ok("inventory/no-settlement", Some(&request)).await?,
        terminal
    );
    assert_eq!(
        market
            .request(
                "inventory/no-settlement",
                Some(&tombstone_request(market.intent(fill, 4)))
            )
            .await?
            .0,
        StatusCode::CONFLICT
    );
    let page = market.page(2, 10, "0").await?;
    let ack = outcome(&market, &entries(&page)?[0], "no_settlement", 2).await?;
    market.ok("inventory/gold-outcome", Some(&ack)).await?;
    market.ok("inventory/reopen", Some(&reopen_body())).await?;
    assert_eq!(
        market.ok("inventory/no-settlement", Some(&request)).await?,
        terminal
    );
    let (status, value) = market.request("settlements", Some(&settlement)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(field(&value, "result")?, "no_settlement");
    let effects =
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_operations WHERE id=$1")
            .bind(fill)
            .fetch_one(&market.db.pool)
            .await?;
    assert_eq!(effects, 0);
    market.db.close().await
}

#[tokio::test]
async fn no_settlement_race_commit_wins() -> TestResult {
    let market = Market::open(false).await?;
    let fill = Uuid::now_v7();
    market
        .ok("inventory/gold-intent", Some(&market.intent(fill, 3)))
        .await?;
    let settlement = json(&market.prepare(fill, 3).await?)?;
    let request = json(&tombstone_request(market.intent(fill, 3)))?;
    let mut blocker = market.db.pool.begin().await?;
    lock(
        &mut blocker,
        lock_order(market.db.sender, market.db.buyer)[0],
    )
    .await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let router = market.router.clone();
    let settlement = tokio::spawn(async move {
        call(
            &router,
            &format!("{BASE}/settlements"),
            Some(&settlement),
            true,
        )
        .await
        .map_err(|e| e.to_string())
    });
    // Observe the real PostgreSQL wait graph before starting reconciliation.
    let settler_pid = wait_for_blocked(&market.db.pool, blocker_pid).await?;
    let router = market.router.clone();
    let reconcile = tokio::spawn(async move {
        call(
            &router,
            &format!("{BASE}/inventory/no-settlement"),
            Some(&request),
            true,
        )
        .await
        .map_err(|e| e.to_string())
    });
    wait_for_blocked(&market.db.pool, settler_pid).await?;
    blocker.commit().await?;
    assert_eq!(settlement.await??.0, StatusCode::OK);
    let (status, body) = reconcile.await??;
    assert_eq!(status, StatusCode::OK);
    let value = canonical::decode(&body, 8192, 8)?;
    assert_eq!(field(&value, "result")?, "committed");
    assert_eq!(
        field(value.get("receipt").ok_or("receipt")?, "operation_id")?,
        fill.to_string()
    );
    market.db.close().await
}

async fn wait_for_blocked(pool: &PgPool, blocker: i32) -> TestResult<i32> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(pid) = sqlx::query_scalar::<_, i32>(
                "SELECT pid FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) LIMIT 1",
            )
            .bind(blocker)
            .fetch_optional(pool)
            .await?
            {
                return Ok(pid);
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    })
    .await?
}

#[tokio::test]
async fn manual_buy_release_is_exact_and_requires_the_dedicated_reserve() -> TestResult {
    let market = Market::open(true).await?;
    let child = Uuid::now_v7();
    let settlement = market.prepare(child, 10).await?;
    market.fence().await?;
    let request = tombstone_request(market.intent(child, 10));
    let terminal = market.ok("inventory/no-settlement", Some(&request)).await?;
    assert_eq!(
        market.ok("inventory/no-settlement", Some(&request)).await?,
        terminal
    );
    let release = terminal.get("release_receipt").ok_or("release")?;
    assert_eq!(
        field(release, "parent_take_id")?,
        market.reservation.to_string()
    );
    assert_eq!(field(release, "child_settlement_id")?, child.to_string());
    assert_eq!(
        field(release, "tombstone_digest")?,
        digest_value(&market.db.pool, terminal.get("receipt").ok_or("tombstone")?).await?
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wallet_operations WHERE kind='release' AND reference_id=$1",
    )
    .bind(market.reservation)
    .fetch_one(&market.db.pool)
    .await?;
    assert_eq!(count, 1);
    let (state, consumed): (String, i64) =
        sqlx::query_as("SELECT status,consumed FROM wallet_reservations WHERE id=$1")
            .bind(market.reservation)
            .fetch_one(&market.db.pool)
            .await?;
    assert_eq!((state.as_str(), consumed), ("released", 0));
    market.assert_reopen_blocked().await?;
    let page = market.page(2, 10, "0").await?;
    let ack = outcome(&market, &entries(&page)?[0], "no_settlement", 2).await?;
    market.ok("inventory/gold-outcome", Some(&ack)).await?;
    market.ok("inventory/reopen", Some(&reopen_body())).await?;
    assert_eq!(
        market.ok("inventory/no-settlement", Some(&request)).await?,
        terminal
    );
    let (status, response) = market.request("settlements", Some(&settlement)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(field(&response, "result")?, "no_settlement");
    market.db.close().await?;

    let market = Market::open(false).await?;
    market.fence().await?;
    for reservation in [market.reservation, Uuid::now_v7()] {
        let false_take = market_intent(&market.db, Uuid::now_v7(), reservation, Uuid::now_v7(), 10);
        let (status, value) = market
            .request(
                "inventory/no-settlement",
                Some(&tombstone_request(false_take)),
            )
            .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(field(&value, "result")?, "market_evidence_incomplete");
    }
    assert_eq!(entries(&market.page(2, 10, "0").await?)?.len(), 2);
    market.assert_reopen_blocked().await?;
    market.db.close().await
}

#[tokio::test]
async fn reversal_restores_seller_and_shortfall_keeps_fence() -> TestResult {
    let market = Market::open(false).await?;
    let fill = Uuid::now_v7();
    market.commit_lost_response(fill, 5).await?;
    market.fence().await?;
    let page = market.page(2, 10, "0").await?;
    let body = outcome(&market, &entries(&page)?[0], "gold_absent", 2).await?;
    let absent = market.ok("inventory/gold-outcome", Some(&body)).await?;
    let reverse = object([
        ("operation_id", text(fill)),
        ("generation", text(2)),
        (
            "gold_absence_digest",
            text(field(&absent, "evidence_digest")?),
        ),
    ]);
    let receipt = market.ok("inventory/reverse", Some(&reverse)).await?;
    assert_eq!(
        market.ok("inventory/reverse", Some(&reverse)).await?,
        receipt
    );
    let consumed: i64 = sqlx::query_scalar("SELECT consumed FROM wallet_reservations WHERE id=$1")
        .bind(market.reservation)
        .fetch_one(&market.db.pool)
        .await?;
    assert_eq!(consumed, 0);
    let (seller, buyer) = sqlx::query_as::<_, (i64, i64)>(
        "SELECT sum(reserved_delta) FILTER (WHERE account_id=$1)::bigint,
                sum(available_delta) FILTER (WHERE account_id=$2)::bigint FROM wallet_entries",
    )
    .bind(market.db.sender)
    .bind(market.db.buyer)
    .fetch_one(&market.db.pool)
    .await?;
    assert_eq!((seller, buyer), (10, 0));
    market.assert_reopen_blocked().await?;
    let page = market.page(2, 10, "0").await?;
    let ack = outcome(&market, &entries(&page)?[0], "reversed", 2).await?;
    market.ok("inventory/gold-outcome", Some(&ack)).await?;
    market.ok("inventory/reopen", Some(&reopen_body())).await?;
    // The original lot prefix is reusable after reversal.
    let trade = Uuid::now_v7();
    let mut intent = market.intent(trade, 10);
    let Value::Object(ref mut fields) = intent else {
        return Err("intent".into());
    };
    fields[3].1 = text(2);
    market.ok("inventory/gold-intent", Some(&intent)).await?;
    market
        .ok("settlements", Some(&market.prepare(trade, 10).await?))
        .await?;
    market.db.close().await?;

    let market = Market::open(false).await?;
    let fill = Uuid::now_v7();
    market.commit_lost_response(fill, 5).await?;
    let ledger = Ledger::new(
        market.db.pool.clone(),
        WalletFlags { enabled: true },
        DatabasePolicy,
        DatabasePolicy,
        DatabasePolicy,
    )
    .with_coin_maturity(true);
    ledger.reserve(Uuid::now_v7(), market.db.buyer, 1).await?;
    market.fence().await?;
    let page = market.page(2, 10, "0").await?;
    let body = outcome(&market, &entries(&page)?[0], "gold_absent", 2).await?;
    let absent = market.ok("inventory/gold-outcome", Some(&body)).await?;
    let reverse = object([
        ("operation_id", text(fill)),
        ("generation", text(2)),
        (
            "gold_absence_digest",
            text(field(&absent, "evidence_digest")?),
        ),
    ]);
    let (status, value) = market.request("inventory/reverse", Some(&reverse)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(field(&value, "result")?, "insufficient_transferable");
    let effects: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wallet_operations WHERE kind='market_reversal' AND reference_id=$1",
    )
    .bind(fill)
    .fetch_one(&market.db.pool)
    .await?;
    assert_eq!(effects, 0);
    market.assert_reopen_blocked().await?;
    market.db.close().await
}

#[tokio::test]
async fn reopen_requires_every_inventory_row_to_be_resolved() -> TestResult {
    let market = Market::open(false).await?;
    let [committed, interrupted] = std::array::from_fn(|_| Uuid::now_v7());
    market.commit_lost_response(committed, 3).await?;
    let intent = market.intent(interrupted, 2);
    market.ok("inventory/gold-intent", Some(&intent)).await?;
    market.fence().await?;
    let page = market.page(2, 10, "0").await?;
    let ack = outcome(&market, &entries(&page)?[0], "committed", 2).await?;
    market.ok("inventory/gold-outcome", Some(&ack)).await?;
    market.assert_reopen_blocked().await?;
    market
        .ok("inventory/no-settlement", Some(&tombstone_request(intent)))
        .await?;
    market.assert_reopen_blocked().await?;
    let page = market.page(2, 10, "0").await?;
    let ack = outcome(&market, &entries(&page)?[1], "no_settlement", 2).await?;
    market.ok("inventory/gold-outcome", Some(&ack)).await?;
    let reopened = market.ok("inventory/reopen", Some(&reopen_body())).await?;
    assert_eq!(
        market.ok("inventory/reopen", Some(&reopen_body())).await?,
        reopened
    );
    assert_eq!(entries(&market.page(2, 10, "0").await?)?.len(), 2);
    market.db.close().await
}

#[tokio::test]
async fn repeated_restore_requires_new_attestation_for_prior_reconciliation() -> TestResult {
    let market = Market::open(false).await?;
    let fill = Uuid::now_v7();
    market.commit_lost_response(fill, 3).await?;
    market.fence().await?;
    let page = market.page(2, 10, "0").await?;
    let ack = outcome(&market, &entries(&page)?[0], "committed", 2).await?;
    market.ok("inventory/gold-outcome", Some(&ack)).await?;
    market.ok("inventory/reopen", Some(&reopen_body())).await?;

    market
        .ok(
            "inventory/fence",
            Some(&object([
                ("generation", text(3)),
                ("restored_generation", text(2)),
                ("accounts", Value::Array(vec![])),
            ])),
        )
        .await?;
    let page = market.page(3, 10, "0").await?;
    let [row] = entries(&page)? else {
        return Err("previously reconciled fill".into());
    };
    assert_eq!(field(row, "state")?, "committed");
    assert_eq!(row.get("gold_outcome"), Some(&Value::Null));
    let reopen = object([
        ("generation", text(3)),
        ("game_checkpoint_digest", text(GAME_DIGEST)),
    ]);
    let (status, body) = market.request("inventory/reopen", Some(&reopen)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(field(&body, "result")?, "market_evidence_incomplete");
    let ack = outcome(&market, row, "committed", 3).await?;
    market.ok("inventory/gold-outcome", Some(&ack)).await?;
    market.ok("inventory/reopen", Some(&reopen)).await?;
    market.db.close().await
}

#[tokio::test]
async fn legacy_fresh_settlement_checks_recovery_under_wallet_lock() -> TestResult {
    let db = Fixture::open().await?;
    let ledger = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        DatabasePolicy,
        DatabasePolicy,
        DatabasePolicy,
    )
    .with_coin_maturity(false)
    .with_coin_wire_v2_required(false);
    let reservation = Uuid::now_v7();
    ledger.reserve_offer(reservation, db.sender, 10, 15).await?;
    let router = db.router(true, true)?;
    let endpoint = "/internal/v1/coins/market/settlements";
    let settlement = |key| {
        format!(
            r#"{{"operation_id":"{key}","reservation_id":"{reservation}","buyer_account_id":"{}","amount":"3"}}"#,
            db.buyer
        )
    };
    let original = settlement(Uuid::now_v7());
    let committed = call(&router, endpoint, Some(&original), true).await?;
    assert_eq!(committed.0, StatusCode::OK, "{committed:?}");
    let mut freeze = db.pool.begin().await?;
    lock(&mut freeze, db.sender).await?;
    let freeze_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *freeze)
        .await?;
    sqlx::query(
        "INSERT INTO wallet_outgoing_guards(account_id,frozen_by,frozen_at,freeze_reason_code,freeze_note)
         VALUES ($1,$2,clock_timestamp(),'test','test')",
    ).bind(db.sender).bind(db.buyer).execute(&mut *freeze).await?;
    let fresh = settlement(Uuid::now_v7());
    let app = router.clone();
    let attempted = tokio::spawn(async move {
        call(&app, endpoint, Some(&fresh), true)
            .await
            .map_err(|e| e.to_string())
    });
    wait_for_blocked(&db.pool, freeze_pid).await?;
    freeze.commit().await?;
    assert_eq!(
        attempted.await??,
        (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.to_vec())
    );
    let replay = call(&router, endpoint, Some(&original), true).await?;
    assert_eq!(replay.0, StatusCode::OK);
    let initial = canonical::decode(&committed.1, 8192, 8)?;
    let retry = canonical::decode(&replay.1, 8192, 8)?;
    assert_eq!(initial.get("receipt"), retry.get("receipt"));
    let consumed: i64 = sqlx::query_scalar("SELECT consumed FROM wallet_reservations WHERE id=$1")
        .bind(reservation)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(consumed, 3);
    db.close().await
}
