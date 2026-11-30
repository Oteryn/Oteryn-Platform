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
                r#"{{"parent_take_id":"{reservation}","offer_id":"{offer}","seller_account_id":"{}","buyer_account_id":"{}","quantity":"10","price":"15","generation":"1"}}"#,
                db.sender, db.buyer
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

    fn prepare(&self, key: Uuid, amount: i64) -> Value {
        object([
            ("operation_id", text(key)),
            ("reservation_id", text(self.reservation)),
            ("buyer_account_id", text(self.db.buyer)),
            ("amount", text(amount)),
        ])
    }

    async fn commit_lost_response(&self, key: Uuid, amount: i64) -> TestResult<Value> {
        self.ok("inventory/gold-intent", Some(&self.intent(key, amount)))
            .await?;
        let body = self.prepare(key, amount);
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
    let request = market.prepare(key, 4);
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
    let settlement = market.prepare(fill, 3);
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
    let settlement = market.prepare(fill, 3);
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
    let settlement = json(&market.prepare(fill, 3))?;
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
    let settlement = market.prepare(child, 10);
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
        .ok("settlements", Some(&market.prepare(trade, 10)))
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

#[derive(Clone)]
struct IssuerAuth {
    session: native_intent::Session,
    expires_during_totp: Option<(Uuid, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
}

impl native_intent::Authenticator for IssuerAuth {
    async fn session(&self, bearer: &str) -> Option<native_intent::Session> {
        (bearer == "native-test").then_some(self.session)
    }

    async fn verify_totp(
        &self,
        db: &mut PgConnection,
        actor: Uuid,
        code: &str,
    ) -> Result<bool, sqlx::Error> {
        let Some((key, attempted)) = &self.expires_during_totp else {
            return Ok(false);
        };
        assert_eq!(code, "123456");
        let consumed = sqlx::query(
            "UPDATE account_mfa_totp SET last_step=42 WHERE account_id=$1 AND last_step<42",
        )
        .bind(actor)
        .execute(&mut *db)
        .await?
        .rows_affected();
        sqlx::query(
            "SELECT pg_sleep(greatest(0, extract(epoch FROM expires_at-clock_timestamp())) + 0.01)
             FROM wallet_coin_wire_intents WHERE operation_id=$1",
        )
        .bind(key)
        .execute(db)
        .await?;
        attempted.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(consumed == 1)
    }
}

async fn native_auth(db: &Fixture) -> TestResult<IssuerAuth> {
    let family = wire_session(db).await?;
    sqlx::query("UPDATE oauth_token_families SET scope='game:account-services' WHERE id=$1")
        .bind(family)
        .execute(&db.pool)
        .await?;
    Ok(IssuerAuth {
        session: native_intent::Session {
            account: db.sender,
            family,
        },
        expires_during_totp: None,
    })
}

fn issuer(db: &Fixture, enabled: bool, identities: IdentityMap, auth: IssuerAuth) -> Router {
    native_intent::coin_issuer(db.pool.clone(), enabled, identities, auth)
}

fn identities() -> TestResult<IdentityMap> {
    Ok(wire::identities(vec![(
        "PORTAL_GAME_COINS_IDENTITIES".into(),
        format!(r#"{{"{PEER}":[]}}"#),
    )])?)
}

async fn issue(app: &Router, envelope: Value) -> TestResult<(StatusCode, Value)> {
    let mut req = Request::post(native_intent::COIN_PATH)
        .header("content-type", "application/json")
        .header("authorization", "Bearer native-test")
        .body(Body::from(json(&envelope)?))?;
    req.extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
            PEER,
        )?));
    let response = app.clone().oneshot(req).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4096).await?;
    Ok((status, canonical::decode(&bytes, 4096, 8)?))
}

fn offer_request(db: &Fixture, key: Uuid) -> Value {
    object([
        ("operation_id", text(key)),
        ("seller_account_id", text(db.sender)),
        ("amount", text(10)),
        ("gold_price", text(15)),
    ])
}

fn fence_body(accounts: Vec<Uuid>) -> Value {
    object([
        ("generation", text(2)),
        ("restored_generation", text(1)),
        (
            "accounts",
            Value::Array(accounts.into_iter().map(text).collect()),
        ),
    ])
}

#[tokio::test]
async fn legacy_publisher_fence_blocks_fresh_fill_with_no_fenced_wallets() -> TestResult {
    let db = Fixture::open().await?;
    provision_scope(&db).await?;
    let router = db.router(false, true)?;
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
    let settle = |key| {
        json(&object([
            ("operation_id", text(key)),
            ("reservation_id", text(reservation)),
            ("buyer_account_id", text(db.buyer)),
            ("amount", text(3)),
        ]))
    };
    let endpoint = "/internal/v1/coins/market/settlements";
    let original = settle(Uuid::now_v7())?;
    let committed = call(&router, endpoint, Some(&original), true).await?;
    assert_eq!(committed.0, StatusCode::OK);
    assert_eq!(
        call(
            &router,
            &format!("{BASE}/inventory/fence"),
            Some(&json(&fence_body(vec![]))?),
            true
        )
        .await?
        .0,
        StatusCode::OK
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_market_fences")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    assert_eq!(
        call(&router, endpoint, Some(&settle(Uuid::now_v7())?), true).await?,
        (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.to_vec())
    );
    let replay = call(&router, endpoint, Some(&original), true).await?;
    assert_eq!(replay.0, StatusCode::OK);
    assert_eq!(
        canonical::decode(&committed.1, 4096, 8)?.get("receipt"),
        canonical::decode(&replay.1, 4096, 8)?.get("receipt")
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT consumed FROM wallet_reservations WHERE id=$1")
            .bind(reservation)
            .fetch_one(&db.pool)
            .await?,
        3
    );
    db.close().await
}

#[tokio::test]
async fn committed_parent_is_listed_and_blocks_reopen_without_a_child() -> TestResult {
    let market = Market::open(true).await?;
    market.fence().await?;
    let page = market.page(2, 1, "0").await?;
    let [parent] = entries(&page)? else {
        return Err("missing committed take".into());
    };
    assert_eq!(field(parent, "state")?, "reserved");
    assert_eq!(
        field(parent, "parent_take_id")?,
        market.reservation.to_string()
    );
    assert_eq!(
        field(parent, "buyer_account_id")?,
        market.db.buyer.to_string()
    );
    assert_eq!(
        field(
            parent
                .get("platform_receipt")
                .ok_or("missing reserve receipt")?,
            "operation_id"
        )?,
        market.reservation.to_string()
    );
    market.assert_reopen_blocked().await?;
    let child = Uuid::now_v7();
    market
        .ok(
            "inventory/no-settlement",
            Some(&tombstone_request(market.intent(child, 10))),
        )
        .await?;
    market.assert_reopen_blocked().await?;
    let page = market.page(2, 1, "0").await?;
    let [row] = entries(&page)? else {
        return Err("missing child disposition".into());
    };
    let ack = outcome(&market, row, "no_settlement", 2).await?;
    market.ok("inventory/gold-outcome", Some(&ack)).await?;
    market.ok("inventory/reopen", Some(&reopen_body())).await?;
    market.db.close().await
}

#[tokio::test]
async fn manual_buy_requires_matching_buyer_at_issue_reserve_and_fill() -> TestResult {
    let market = Market::open(true).await?;
    let app = issuer(
        &market.db,
        true,
        identities()?,
        native_auth(&market.db).await?,
    );
    let key = Uuid::now_v7();
    let request = offer_request(&market.db, key);
    let admit = |buyer| {
        object([
            ("parent_take_id", text(key)),
            ("offer_id", text(Uuid::now_v7())),
            ("seller_account_id", text(market.db.sender)),
            ("buyer_account_id", text(buyer)),
            ("quantity", text(10)),
            ("price", text(15)),
            ("generation", text(1)),
        ])
    };
    market
        .ok("inventory/reserve-take", Some(&admit(market.db.buyer)))
        .await?;
    let (status, body) = issue(&app, object([("request", request)])).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(field(&body, "result")?, "idempotency_conflict");
    let session = wire_session(&market.db).await?;
    let intent = Uuid::now_v7();
    let mut offer = offer_request(&market.db, key);
    let Value::Object(fields) = &mut offer else {
        return Err("offer fields".into());
    };
    fields.push(("intent_id".into(), text(intent)));
    fields.push(("session_id".into(), text(session)));
    let raw = json(&offer)?;
    // Inject a malformed but live historic authorization to test the first-effect check independently.
    sqlx::query("INSERT INTO wallet_coin_wire_intents
        (operation_id,intent_id,route,publisher,account_id,security_generation,session_id,request_digest,expires_at,market_generation)
        SELECT $1,$2,'market/offers',s.publisher,a.id,a.native_security_generation,$3,sha256($4),
               clock_timestamp()+interval '10 minutes',s.generation
        FROM accounts a CROSS JOIN wallet_market_scopes s WHERE a.id=$5")
        .bind(key).bind(intent).bind(session).bind(raw.as_bytes()).bind(market.db.sender).execute(&market.db.pool).await?;
    let (status, body) = market.request("offers", Some(&offer)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(field(&body, "result")?, "idempotency_conflict");

    let wrong_buyer = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,status,password_hash,locale)
                 VALUES($1,'wrong-buyer@invalid.test',now(),'active','test','en')",
    )
    .bind(wrong_buyer)
    .execute(&market.db.pool)
    .await?;
    let fill = Uuid::now_v7();
    let mut gold = market.intent(fill, 10);
    let Value::Object(fields) = &mut gold else {
        return Err("gold fields".into());
    };
    fields
        .iter_mut()
        .find(|(name, _)| name == "buyer_account_id")
        .ok_or("buyer field")?
        .1 = text(wrong_buyer);
    let (status, body) = market.request("inventory/gold-intent", Some(&gold)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(field(&body, "result")?, "market_evidence_incomplete");
    market.commit_lost_response(fill, 10).await?;
    market.db.close().await
}

#[tokio::test]
async fn inventory_ids_conflict_with_wallet_and_native_store_claims() -> TestResult {
    let market = Market::open(false).await?;
    let key = Uuid::now_v7();
    market
        .ok("inventory/gold-intent", Some(&market.intent(key, 3)))
        .await?;
    let auth = native_auth(&market.db).await?;
    let app = issuer(&market.db, true, identities()?, auth.clone());
    let transfer = canonical::decode(market.db.transfer(key, 3).as_bytes(), 4096, 4)?;
    for request in [transfer.clone(), offer_request(&market.db, key)] {
        let (status, body) = issue(&app, object([("request", request)])).await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(field(&body, "result")?, "idempotency_conflict");
    }
    let publisher_request = Request::post(native_intent::COIN_PATH)
        .header("content-type", "application/json")
        .header("authorization", "Bearer native-test")
        .body(Body::from(json(&object([("request", transfer.clone())]))?))?;
    let pool = market.db.pool.clone();
    let store = native_intent::issuer(
        native_intent::COIN_PATH,
        v2::GROUP,
        true,
        identities()?,
        auth,
        move |auth, req| {
            let pool = pool.clone();
            async move {
                let scope = native_intent::Scope {
                    route: native_intent::STORE_ROUTE,
                    operation: key,
                    account: req.session.account,
                    recipient: req.session.account,
                    amount: 3,
                };
                match req
                    .issue(&pool, auth, scope, "/internal/v2/store/purchases")
                    .await
                {
                    Ok(response) => response,
                    Err(error) => wire_error(error),
                }
            }
        },
    );
    let mut publisher_request = publisher_request;
    publisher_request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
            PEER,
        )?));
    assert_eq!(
        store.oneshot(publisher_request).await?.status(),
        StatusCode::CONFLICT
    );

    let legacy = market.db.router(false, false)?;
    let legacy_reserve = Uuid::now_v7();
    let legacy_offer = json(&offer_request(&market.db, legacy_reserve))?;
    assert_eq!(
        call(
            &legacy,
            "/internal/v1/coins/market/offers",
            Some(&legacy_offer),
            true
        )
        .await?
        .0,
        StatusCode::OK
    );
    let cancellation = json(&object([
        ("operation_id", text(key)),
        ("seller_account_id", text(market.db.sender)),
        ("reservation_id", text(legacy_reserve)),
    ]))?;
    for (path, request) in [
        ("/internal/v1/coins/transfers", json(&transfer)?),
        (
            "/internal/v1/coins/market/offers",
            json(&offer_request(&market.db, key))?,
        ),
        ("/internal/v1/coins/market/cancellations", cancellation),
    ] {
        assert_eq!(
            call(&legacy, path, Some(&request), true).await?.0,
            StatusCode::CONFLICT,
            "{path}"
        );
    }
    let ledger = Ledger::new(
        market.db.pool.clone(),
        WalletFlags { enabled: true },
        DatabasePolicy,
        DatabasePolicy,
        DatabasePolicy,
    )
    .with_adjustment_kind(AdjustmentKind::StorePurchase);
    let mut tx = market.db.pool.begin().await?;
    native_intent::lock_operation_in(&mut tx, key).await?;
    assert!(matches!(
        ledger
            .adjust_in(
                &mut tx,
                key,
                market.db.sender,
                -3,
                market.db.sender,
                &format!("store-purchase:{key}")
            )
            .await,
        Err(Error::Refused(Refusal::IdempotencyConflict))
    ));
    tx.rollback().await?;
    let refusal = sqlx::query("INSERT INTO store_purchase_requests(purchase_request_id,account_id,request_bytes,request_digest,result,answer_bytes)
                               VALUES($1,$2,'{}',repeat('a',64),'STALE_QUOTE','{}')")
        .bind(key).bind(market.db.sender).execute(&market.db.pool).await;
    assert_eq!(
        refusal
            .err()
            .ok_or("Store claimed a market operation ID")?
            .as_database_error()
            .and_then(|e| e.code())
            .as_deref(),
        Some("23505")
    );
    let settlement = market.prepare(key, 3);
    market.drop_settlement_response(&settlement).await?;
    market.db.close().await
}

#[tokio::test]
async fn historical_receipt_requires_verified_adoption_before_reopen() -> TestResult {
    let market = Market::open(false).await?;
    let key = Uuid::now_v7();
    let request = market.commit_lost_response(key, 3).await?;
    let mut tx = market.db.pool.begin().await?;
    // Reproduce the upgrade state with real immutable Wallet and wire records.
    sqlx::raw_sql(
        "ALTER TABLE wallet_market_commits DISABLE TRIGGER wallet_market_commits_immutable;
        ALTER TABLE wallet_market_inventory DISABLE TRIGGER wallet_market_inventory_immutable",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM wallet_market_commits WHERE operation_id=$1")
        .bind(key)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM wallet_market_inventory WHERE operation_id=$1")
        .bind(key)
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql(
        "ALTER TABLE wallet_market_commits ENABLE TRIGGER wallet_market_commits_immutable;
        ALTER TABLE wallet_market_inventory ENABLE TRIGGER wallet_market_inventory_immutable",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    market.fence().await?;
    market.assert_reopen_blocked().await?;
    assert_eq!(
        market
            .request("inventory/gold-intent", Some(&market.intent(key, 4)))
            .await?
            .0,
        StatusCode::CONFLICT
    );
    let original = market.intent(key, 3);
    let adopted = market.ok("inventory/gold-intent", Some(&original)).await?;
    assert_eq!(
        market.ok("inventory/gold-intent", Some(&original)).await?,
        adopted
    );
    market.assert_reopen_blocked().await?;
    let page = market.page(2, 10, "0").await?;
    let [row] = entries(&page)? else {
        return Err("missing adopted receipt".into());
    };
    let replay = market.ok("settlements", Some(&request)).await?;
    assert_eq!(field(&replay, "result")?, "replay");
    assert_eq!(row.get("platform_receipt"), replay.get("receipt"));
    let ack = outcome(&market, row, "committed", 2).await?;
    market.ok("inventory/gold-outcome", Some(&ack)).await?;
    market.ok("inventory/reopen", Some(&reopen_body())).await?;
    market.db.close().await
}

#[tokio::test]
async fn matching_pending_historical_settlement_admission_can_commit() -> TestResult {
    let market = Market::open(false).await?;
    let fill = Uuid::now_v7();
    let settlement = market.prepare(fill, 3);
    approve(
        &market.db,
        fill,
        "market/settlements",
        Uuid::now_v7(),
        None,
        &json(&settlement)?,
    )
    .await?;
    assert_eq!(
        market
            .request("inventory/gold-intent", Some(&market.intent(fill, 4)))
            .await?
            .0,
        StatusCode::CONFLICT
    );
    market
        .ok("inventory/gold-intent", Some(&market.intent(fill, 3)))
        .await?;
    market.drop_settlement_response(&settlement).await?;
    let consumed: bool = sqlx::query_scalar(
        "SELECT consumed_at IS NOT NULL FROM wallet_coin_wire_intents WHERE operation_id=$1",
    )
    .bind(fill)
    .fetch_one(&market.db.pool)
    .await?;
    assert!(consumed);
    assert_eq!(
        field(
            &market.ok("settlements", Some(&settlement)).await?,
            "result"
        )?,
        "replay"
    );
    market.db.close().await
}

#[tokio::test]
async fn fresh_offer_requires_provisioned_scope_and_current_generation() -> TestResult {
    let db = Fixture::open().await?;
    let router = db.router(true, true)?;
    let auth = native_auth(&db).await?;
    let app = issuer(&db, true, identities()?, auth.clone());
    let offer = |key| object([("request", offer_request(&db, key))]);
    let unprovisioned = Uuid::now_v7();
    let requested = issue(&app, offer(unprovisioned)).await?;
    assert_eq!(
        (requested.0, field(&requested.1, "result")?),
        (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    );
    let seller = db.sender;
    let prior = |key, intent| {
        format!(
            r#"{{"operation_id":"{key}","seller_account_id":"{}","amount":"10","gold_price":"15","intent_id":"{intent}","session_id":"{}"}}"#,
            seller, auth.session.family
        )
    };
    let proof = Uuid::now_v7();
    let raw = prior(unprovisioned, proof);
    approve(
        &db,
        unprovisioned,
        "market/offers",
        proof,
        Some(auth.session.family),
        &raw,
    )
    .await?;
    let endpoint = format!("{BASE}/offers");
    assert_eq!(
        call(&router, &endpoint, Some(&raw), true).await?,
        (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.to_vec())
    );

    provision_scope(&db).await?;
    let stale = Uuid::now_v7();
    let proof = Uuid::now_v7();
    let raw = prior(stale, proof);
    approve(
        &db,
        stale,
        "market/offers",
        proof,
        Some(auth.session.family),
        &raw,
    )
    .await?;
    let committed = Uuid::now_v7();
    let proof = Uuid::now_v7();
    let committed_raw = prior(committed, proof);
    approve(
        &db,
        committed,
        "market/offers",
        proof,
        Some(auth.session.family),
        &committed_raw,
    )
    .await?;
    assert_eq!(
        call(&router, &endpoint, Some(&committed_raw), true)
            .await?
            .0,
        StatusCode::OK
    );

    let market = Market {
        db,
        router,
        reservation: committed,
        offer: committed,
    };
    market.fence().await?;
    market.ok("inventory/reopen", Some(&reopen_body())).await?;
    assert_eq!(
        call(&market.router, &endpoint, Some(&raw), true).await?,
        (
            StatusCode::CONFLICT,
            br#"{"result":"idempotency_conflict"}"#.to_vec()
        )
    );
    assert_eq!(
        call(&market.router, &endpoint, Some(&committed_raw), true)
            .await?
            .0,
        StatusCode::OK
    );
    let fresh = Uuid::now_v7();
    let proof = Uuid::now_v7();
    let raw = prior(fresh, proof);
    approve(
        &market.db,
        fresh,
        "market/offers",
        proof,
        Some(auth.session.family),
        &raw,
    )
    .await?;
    assert_eq!(
        call(&market.router, &endpoint, Some(&raw), true).await?.0,
        StatusCode::OK
    );
    market.db.close().await
}

#[tokio::test]
async fn totp_step_rolls_back_when_confirmation_expires_during_verification() -> TestResult {
    let db = Fixture::open().await?;
    let key = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,'fixture',true)",
    )
    .bind(db.sender)
    .execute(&db.pool)
    .await?;
    let mut auth = native_auth(&db).await?;
    let attempted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    auth.expires_during_totp = Some((key, attempted.clone()));
    let app = issuer(&db, true, identities()?, auth.clone());
    let intent = Uuid::now_v7();
    let raw = v2_transfer(&db, key, 3, intent, auth.session.family);
    sqlx::query("INSERT INTO wallet_coin_wire_intents
        (operation_id,intent_id,route,publisher,account_id,security_generation,session_id,request_digest,expires_at,native_factor)
        SELECT $1,$2,'transfers',$3,id,native_security_generation,$4,sha256($5),clock_timestamp()+interval '4 seconds','totp'
        FROM accounts WHERE id=$6")
        .bind(key).bind(intent).bind([vec![1, PEER.len().try_into()?], PEER.as_bytes().to_vec()].concat())
        .bind(auth.session.family).bind(raw.as_bytes()).bind(db.sender).execute(&db.pool).await?;
    let original = canonical::decode(db.transfer(key, 3).as_bytes(), 4096, 4)?;
    let (status, answer) = issue(
        &app,
        object([("request", original), ("confirmation", text("123456"))]),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(field(&answer, "result")?, "outgoing_confirmation_required");
    let (last_step, confirmed, expired): (i64, bool, bool) = sqlx::query_as(
        "SELECT m.last_step, i.confirmed_at IS NOT NULL, i.expires_at<=clock_timestamp()
         FROM account_mfa_totp m JOIN wallet_coin_wire_intents i USING(account_id) WHERE i.operation_id=$1")
        .bind(key).fetch_one(&db.pool).await?;
    assert!(attempted.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!((last_step, confirmed, expired), (-1, false, true));
    db.close().await
}

#[tokio::test]
async fn all_new_merged_coin_routes_return_canonical_unavailable() -> TestResult {
    let db = Fixture::open().await?;
    let auth = native_auth(&db).await?;
    for (enabled, map) in [(false, identities()?), (true, IdentityMap::default())] {
        let ledger = Ledger::new(
            db.pool.clone(),
            WalletFlags { enabled: true },
            DatabasePolicy,
            DatabasePolicy,
            DatabasePolicy,
        );
        let app = ledger.coin_v2_router(enabled, map.clone()).merge(issuer(
            &db,
            enabled,
            map,
            auth.clone(),
        ));
        let expected = (
            StatusCode::SERVICE_UNAVAILABLE,
            v2_fixture("unavailable.json")?.into_bytes(),
        );
        assert_eq!(
            call(&app, native_intent::COIN_PATH, Some("{}"), true).await?,
            expected
        );
        assert_eq!(
            call(&app, &format!("{BASE}/inventory"), None, true).await?,
            expected
        );
        for route in [
            "gold-intent",
            "reserve-take",
            "gold-outcome",
            "fence",
            "reopen",
            "no-settlement",
            "reverse",
        ] {
            assert_eq!(
                call(&app, &format!("{BASE}/inventory/{route}"), Some("{}"), true).await?,
                expected,
                "{route}"
            );
        }
    }
    db.close().await
}

#[tokio::test]
async fn fence_request_cannot_block_a_wallet_outside_its_market_scope() -> TestResult {
    let market = Market::open(false).await?;
    // The seller has a persisted offer under the publisher. The buyer has no
    // scoped offer or fill yet, even though both UUIDs appear in the request.
    market.fence().await?;
    let affected: Vec<Uuid> =
        sqlx::query_scalar("SELECT account_id FROM wallet_market_fences ORDER BY account_id")
            .fetch_all(&market.db.pool)
            .await?;
    assert_eq!(affected, vec![market.db.sender]);
    let mut tx = market.db.pool.begin().await?;
    lock(&mut tx, market.db.buyer).await?;
    market_inventory::check_account(&mut tx, market.db.buyer).await?;
    tx.rollback().await?;
    market.db.close().await
}

#[test]
fn game_handoff_points_to_current_wallet_paths_and_qualification() -> TestResult {
    let handoff = include_str!("../../../../docs/gaps/GAME_HANDOFF.md");
    for (label, path, source, symbol) in [
        (
            "Wallet issuance",
            "native_intent.rs",
            include_str!("../native_intent.rs"),
            "fn issue_coin(",
        ),
        (
            "Atomic proof consumption",
            "ledger.rs",
            include_str!("../ledger.rs"),
            "fn consume_coin_proof(",
        ),
        (
            "Operation record",
            "ledger.rs",
            include_str!("../ledger.rs"),
            "fn record_wire_operation(",
        ),
        (
            "Reserve authorization",
            "ledger.rs",
            include_str!("../ledger.rs"),
            "fn check_settlement_scope(",
        ),
    ] {
        let prefix = format!("[{label}](../../crates/wallet/src/{path}#L");
        let line: usize = handoff
            .split_once(&prefix)
            .ok_or("missing handoff link")?
            .1
            .split_once(')')
            .ok_or("missing link delimiter")?
            .0
            .parse()?;
        assert!(
            source
                .lines()
                .nth(line - 1)
                .ok_or("invalid handoff line")?
                .contains(symbol),
            "{label} at {line}"
        );
    }
    assert!(handoff.contains("Store capability enforcement, delivery-version isolation and typed refusal replay remain open."));
    assert!(handoff.contains("Fresh fills check the world restore fence"));
    assert!(handoff.contains("Reopen requires terminal Game evidence"));
    Ok(())
}
