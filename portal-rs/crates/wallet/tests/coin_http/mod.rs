use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use oteryn_internal_api::{
    canonical::{self, Value},
    guard::{Binding, Identity, IdentityMap, VerifiedClient},
};
use oteryn_wallet::wire::{self, Flags};
use tower::ServiceExt;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../docs/contracts/fixtures/coin-wire-v1")
            .join(name),
    )
    .unwrap()
}
fn parse(raw: &[u8]) -> Value {
    canonical::decode(raw, 65536, 8).unwrap()
}
fn member<'a>(v: &'a Value, key: &str) -> &'a str {
    match v.get(key).unwrap() {
        Value::String(s) => s,
        _ => panic!("string"),
    }
}
fn set(v: &mut Value, key: &str, value: Value) {
    let Value::Object(m) = v else {
        panic!("object")
    };
    m.iter_mut().find(|(k, _)| k == key).unwrap().1 = value;
}
fn map() -> IdentityMap {
    IdentityMap::new(vec![Binding {
        identity: Identity::san("coins.test.invalid").unwrap(),
        group: "game-coins".into(),
    }])
    .unwrap()
}
pub(super) fn app(ledger: TestLedger, flags: Flags) -> Router {
    wire::router(ledger, flags, map())
}
pub(super) fn enabled() -> Flags {
    Flags {
        transfers: true,
        market: true,
    }
}
pub(super) async fn call(
    app: Router,
    path: &str,
    body: Option<Vec<u8>>,
    verified: bool,
) -> (StatusCode, Vec<u8>) {
    let mut req = if let Some(body) = body {
        Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    } else {
        Request::get(path).body(Body::empty()).unwrap()
    };
    if verified {
        req.extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(
                Identity::san("coins.test.invalid").unwrap(),
            ));
    }
    let response = app.oneshot(req).await.unwrap();
    let status = response.status();
    if status != StatusCode::UNAUTHORIZED {
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["content-type"], "application/json");
    }
    (
        status,
        to_bytes(response.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
}
fn ids() -> (Uuid, Uuid, Uuid, Uuid) {
    let t = parse(&fixture("transfers-request.json"));
    let o = parse(&fixture("offers-request.json"));
    (
        Uuid::parse_str(member(&t, "sender_account_id")).unwrap(),
        Uuid::parse_str(member(&t, "recipient_account_id")).unwrap(),
        Uuid::parse_str(member(&t, "operation_id")).unwrap(),
        Uuid::parse_str(member(&o, "operation_id")).unwrap(),
    )
}
/// One coin class (owner decision 2026-11-12): the coin-wire-v1 members stay,
/// the transferable member carries the fixture's whole balance (its
/// transferable plus non-transferable figure) and the non-transferable one is 0.
fn single_coin(v: &mut Value) {
    let Value::Object(m) = v else {
        return;
    };
    for (all, none) in [
        ("transferable", "non_transferable"),
        ("transferable_after", "non_transferable_after"),
    ] {
        let figure = |m: &[(String, Value)], key: &str| {
            m.iter().find(|(k, _)| k == key).map(|(_, v)| match v {
                Value::String(s) => s.parse::<i64>().unwrap(),
                _ => panic!("string"),
            })
        };
        if let (Some(t), Some(n)) = (figure(m, all), figure(m, none)) {
            set(v, all, Value::String((t + n).to_string()));
            set(v, none, Value::String("0".to_owned()));
            return;
        }
    }
    for (_, member) in m.iter_mut() {
        single_coin(member);
    }
}
fn normalize_receipt(expected: &mut Value, actual: &Value) {
    let actual = actual.get("receipt").unwrap();
    let Value::Object(m) = expected else {
        panic!("object")
    };
    let expected = &mut m.iter_mut().find(|(k, _)| k == "receipt").unwrap().1;
    set(
        expected,
        "occurred_at",
        actual.get("occurred_at").unwrap().clone(),
    );
}
#[tokio::test]
async fn fixtures_round_trip_real_wallet_handlers_for_every_route() {
    for route in [
        "transfers",
        "offers",
        "settlements",
        "cancellations",
        "operation",
        "balance",
        "history",
    ] {
        let Some(db) = Database::open().await else {
            return;
        };
        let (a, b, key, offer) = ids();
        let ledger = db.ledger(&[a, b]);
        fund(&ledger, a, 100).await;
        ledger
            .grant(id(), a, 5, id(), "Reward", GrantKind::Reward)
            .await
            .unwrap();
        if ["settlements", "cancellations"].contains(&route) {
            ledger.reserve_offer(offer, a, 30, 100).await.unwrap();
        }
        if route == "cancellations" {
            ledger.settle(id(), offer, b, 10).await.unwrap();
        }
        if ["operation", "balance", "history"].contains(&route) {
            ledger.transfer(key, a, b, 10).await.unwrap();
        }
        let (path, body) = match route {
            "operation" => (format!("/internal/v1/coins/operations/{key}"), None),
            "balance" => (format!("/internal/v1/coins/accounts/{a}/balance"), None),
            "history" => (
                format!("/internal/v1/coins/accounts/{a}/history?limit=1"),
                None,
            ),
            _ => (
                format!(
                    "/internal/v1/coins/{}{}",
                    if route == "transfers" { "" } else { "market/" },
                    route
                ),
                Some(fixture(&format!("{route}-request.json"))),
            ),
        };
        let router = app(ledger, enabled());
        let (status, bytes) = call(router.clone(), &path, body.clone(), true).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{route}: {}",
            String::from_utf8_lossy(&bytes)
        );
        let actual = parse(&bytes);
        let mut expected = parse(&fixture(&format!("{route}-ok.json")));
        single_coin(&mut expected);
        if ["balance", "history"].contains(&route) {
            if route == "history" {
                let Value::Array(actual_entries) = actual.get("entries").unwrap() else {
                    panic!("array")
                };
                let Value::Object(m) = &mut expected else {
                    panic!("object")
                };
                let Value::Array(entries) =
                    &mut m.iter_mut().find(|(k, _)| k == "entries").unwrap().1
                else {
                    panic!("array")
                };
                set(
                    &mut entries[0],
                    "entry_id",
                    actual_entries[0].get("entry_id").unwrap().clone(),
                );
                set(
                    &mut entries[0],
                    "occurred_at",
                    actual_entries[0].get("occurred_at").unwrap().clone(),
                );
                set(
                    &mut expected,
                    "next_cursor",
                    actual.get("next_cursor").unwrap().clone(),
                );
                let cursor = member(&actual, "next_cursor");
                let (status, next) = call(
                    router.clone(),
                    &format!("/internal/v1/coins/accounts/{a}/history?cursor={cursor}&limit=1"),
                    None,
                    true,
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_ne!(member(&parse(&next), "next_cursor"), cursor);
            }
        } else {
            normalize_receipt(&mut expected, &actual);
        }
        assert_eq!(canonical::encode(&expected).unwrap(), bytes, "{route}");
        if route == "cancellations" {
            let mut changed = parse(body.as_ref().unwrap());
            set(
                &mut changed,
                "reservation_id",
                Value::String(id().to_string()),
            );
            let (status, bytes) = call(
                router.clone(),
                &path,
                Some(canonical::encode(&changed).unwrap()),
                true,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(bytes, fixture("idempotency_conflict.json"));
        }
        if route == "transfers" {
            let (status, replay) = call(router, &path, body, true).await;
            assert_eq!(status, StatusCode::OK);
            let mut expected = parse(&fixture("replay.json"));
            single_coin(&mut expected);
            normalize_receipt(&mut expected, &parse(&replay));
            assert_eq!(canonical::encode(&expected).unwrap(), replay);
        }
        db.close().await;
    }
}
#[tokio::test]
async fn refusal_fixtures_and_invalid_inputs_use_exact_bodies() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b, _, _) = ids();
    let path = "/internal/v1/coins/transfers";
    let raw = fixture("transfers-request.json");
    let check = |code: &str, status: StatusCode, bytes: Vec<u8>| {
        assert_eq!(
            status,
            if ["invalid", "unknown_account"].contains(&code) {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::CONFLICT
            }
        );
        assert_eq!(bytes, fixture(&format!("{code}.json")));
    };
    let (s, r) = call(
        app(db.ledger(&[a, b]), enabled()),
        path,
        Some(raw.clone()),
        true,
    )
    .await;
    check("insufficient_transferable", s, r);
    let inactive = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        Inactive,
        Blocks {
            blocked: None,
            unknown: false,
        },
        Audit(true),
    )
    .with_coin_wire_v2_required(false);
    let (s, r) = call(
        wire::router(inactive, enabled(), map()),
        path,
        Some(raw.clone()),
        true,
    )
    .await;
    check("account_inactive", s, r);
    let (s, r) = call(
        app(db.ledger(&[a]), enabled()),
        path,
        Some(raw.clone()),
        true,
    )
    .await;
    check("unknown_account", s, r);
    fund(&db.ledger(&[a, b]), a, 100).await;
    let blocked = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        Accounts(vec![a, b]),
        Blocks {
            blocked: Some(a),
            unknown: false,
        },
        Audit(true),
    )
    .with_coin_wire_v2_required(false);
    let (s, r) = call(app(blocked, enabled()), path, Some(raw.clone()), true).await;
    check("transfer_blocked", s, r);
    let router = app(db.ledger(&[a, b]), enabled());
    assert_eq!(
        call(router.clone(), path, Some(raw), true).await.0,
        StatusCode::OK
    );
    let mut changed = parse(&fixture("transfers-request.json"));
    set(&mut changed, "amount", Value::String("11".into()));
    let (s, r) = call(
        router.clone(),
        path,
        Some(canonical::encode(&changed).unwrap()),
        true,
    )
    .await;
    check("idempotency_conflict", s, r);
    let mut absent_recipient = parse(&fixture("transfers-request.json"));
    set(
        &mut absent_recipient,
        "recipient_account_id",
        Value::String(id().to_string()),
    );
    let (status, bytes) = call(
        router.clone(),
        path,
        Some(canonical::encode(&absent_recipient).unwrap()),
        true,
    )
    .await;
    check("idempotency_conflict", status, bytes);
    let unrelated = id();
    db.ledger(&[a, b]).reserve(unrelated, a, 1).await.unwrap();
    for route in ["settlements", "cancellations"] {
        let mut body = parse(&fixture(&format!("{route}-request.json")));
        set(&mut body, "operation_id", Value::String(id().to_string()));
        set(
            &mut body,
            "reservation_id",
            Value::String(unrelated.to_string()),
        );
        let (status, bytes) = call(
            router.clone(),
            &format!("/internal/v1/coins/market/{route}"),
            Some(canonical::encode(&body).unwrap()),
            true,
        )
        .await;
        check("invalid", status, bytes);
    }
    assert_eq!(db.ledger(&[a, b]).balance(a).await.unwrap().reserved, 1);
    for name in [
        "zero",
        "negative",
        "overflow",
        "same-account",
        "bad-key",
        "extra",
    ] {
        let p = if name == "extra" {
            "/internal/v1/coins/market/offers"
        } else {
            path
        };
        let (s, r) = call(
            router.clone(),
            p,
            Some(fixture(&format!("invalid-{name}.json"))),
            true,
        )
        .await;
        check("invalid", s, r);
    }
    for raw in [
        b"bad".to_vec(),
        b"{\"x\":1,\"x\":2}".to_vec(),
        vec![b'x'; 1025],
        b"{\"a\":[[[[]]]]}".to_vec(),
        b"{}\n".to_vec(),
    ] {
        let (s, r) = call(router.clone(), path, Some(raw), true).await;
        check("invalid", s, r);
    }
    for query in [
        "limit=0",
        "limit=101",
        "limit=01",
        "cursor=bad",
        "limit=1&limit=2",
        "extra=1",
    ] {
        let (s, r) = call(
            router.clone(),
            &format!("/internal/v1/coins/accounts/{a}/history?{query}"),
            None,
            true,
        )
        .await;
        check("invalid", s, r);
    }
    let (s, r) = call(
        router,
        &format!("/internal/v1/coins/operations/{}", id()),
        None,
        true,
    )
    .await;
    check("unknown_account", s, r);
    db.close().await;
}
#[tokio::test]
async fn internal_reservation_operations_are_excluded_from_coin_reconciliation() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (seller, buyer, fill, reserve) = ids();
    let release = id();
    let ledger = db.ledger(&[seller, buyer]);
    fund(&ledger, seller, 100).await;
    ledger.reserve(reserve, seller, 30).await.unwrap();
    ledger.settle(fill, reserve, buyer, 10).await.unwrap();
    ledger.release(release, seller, reserve).await.unwrap();
    let router = app(ledger, enabled());

    let mut cancellation = parse(&fixture("cancellations-request.json"));
    set(
        &mut cancellation,
        "operation_id",
        Value::String(release.to_string()),
    );
    let mut changed_cancellation = cancellation.clone();
    set(
        &mut changed_cancellation,
        "reservation_id",
        Value::String(id().to_string()),
    );
    let mut mutations = Vec::new();
    for (route, body) in [
        ("offers", fixture("offers-request.json")),
        ("settlements", fixture("settlements-request.json")),
        ("cancellations", canonical::encode(&cancellation).unwrap()),
        (
            "cancellations",
            canonical::encode(&changed_cancellation).unwrap(),
        ),
    ] {
        mutations.push(
            call(
                router.clone(),
                &format!("/internal/v1/coins/market/{route}"),
                Some(body),
                true,
            )
            .await,
        );
    }
    let mut lookups = Vec::new();
    for key in [reserve, fill, release] {
        lookups.push(
            call(
                router.clone(),
                &format!("/internal/v1/coins/operations/{key}"),
                None,
                true,
            )
            .await,
        );
    }
    db.close().await;
    let invalid = (StatusCode::UNPROCESSABLE_ENTITY, fixture("invalid.json"));
    let conflict = (StatusCode::CONFLICT, fixture("idempotency_conflict.json"));
    let unknown = (
        StatusCode::UNPROCESSABLE_ENTITY,
        fixture("unknown_account.json"),
    );
    assert_eq!(
        (mutations, lookups),
        (
            vec![conflict.clone(), invalid.clone(), invalid, conflict],
            vec![unknown; 3],
        ),
        "market offer collision, exact internal fill and release, changed release, and lookup"
    );
}

#[tokio::test]
async fn sell_offer_receipts_replay_and_remain_visible_after_the_hold_closes() {
    for cancel_remainder in [false, true] {
        let Some(db) = Database::open().await else {
            return;
        };
        let (seller, buyer, _, _) = ids();
        let ledger = db.ledger(&[seller, buyer]);
        fund(&ledger, seller, 100).await;
        let router = app(db.ledger(&[seller, buyer]), enabled());
        let mut offer = parse(&fixture("offers-request.json"));
        let fill = parse(&fixture("settlements-request.json"));
        if !cancel_remainder {
            set(&mut offer, "amount", fill.get("amount").unwrap().clone());
        }
        let mut requests = vec![("offers", offer), ("settlements", fill)];
        if cancel_remainder {
            let mut cancellation = parse(&fixture("cancellations-request.json"));
            set(
                &mut cancellation,
                "operation_id",
                Value::String(id().to_string()),
            );
            requests.push(("cancellations", cancellation));
        }

        let mut committed = Vec::new();
        for (route, request) in requests {
            let path = format!("/internal/v1/coins/market/{route}");
            let key = member(&request, "operation_id").to_owned();
            let body = canonical::encode(&request).unwrap();
            let (status, first) = call(router.clone(), &path, Some(body.clone()), true).await;
            assert_eq!(status, StatusCode::OK, "{route}");
            assert_eq!(member(&parse(&first), "result"), "ok");
            committed.push((path, key, body, first));
        }
        let seller_after = ledger.balance(seller).await.unwrap();
        let buyer_after = ledger.balance(buyer).await.unwrap();
        assert_eq!(seller_after.reserved, 0);
        for (path, key, body, first) in committed {
            let lookup = format!("/internal/v1/coins/operations/{key}");
            assert_eq!(
                call(router.clone(), &lookup, None, true).await,
                (StatusCode::OK, first.clone()),
                "{path} lookup",
            );
            let mut expected = parse(&first);
            set(&mut expected, "result", Value::String("replay".into()));
            assert_eq!(
                call(router.clone(), &path, Some(body), true).await,
                (StatusCode::OK, canonical::encode(&expected).unwrap()),
                "{path} replay",
            );
        }
        assert_eq!(ledger.balance(seller).await.unwrap(), seller_after);
        assert_eq!(ledger.balance(buyer).await.unwrap(), buyer_after);
        db.close().await;
    }
}

#[tokio::test]
async fn flags_transport_and_peer_provenance_fail_closed_without_database() {
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(20))
        .connect_lazy("postgresql://127.0.0.1:1/unused")
        .unwrap();
    let make = || {
        Ledger::new(
            pool.clone(),
            WalletFlags { enabled: true },
            Accounts(vec![]),
            Blocks {
                blocked: None,
                unknown: false,
            },
            Audit(false),
        )
    };
    for path in [
        "transfers",
        "market/offers",
        "market/settlements",
        "market/cancellations",
        "operations/019a65f0-0000-7000-8000-000000000003",
        "accounts/019a65f0-0000-7000-8000-000000000001/balance",
        "accounts/019a65f0-0000-7000-8000-000000000001/history",
    ] {
        let read = path.starts_with("accounts/") || path.starts_with("operations/");
        let body = if read {
            None
        } else {
            Some(b"invalid".to_vec())
        };
        let path = format!("/internal/v1/coins/{path}");
        let (s, r) = call(app(make(), Flags::default()), &path, body.clone(), false).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(r, fixture("unavailable.json"));
        let (s, r) = call(app(make(), enabled()), &path, body, false).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert!(r.is_empty());
    }
    let (s, r) = call(
        app(make(), enabled()),
        "/internal/v1/coins/transfers",
        Some(fixture("transfers-request.json")),
        true,
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r, fixture("unavailable.json"));
    for (flags, path) in [
        (
            Flags {
                transfers: true,
                market: false,
            },
            "/internal/v1/coins/market/offers",
        ),
        (
            Flags {
                transfers: false,
                market: true,
            },
            "/internal/v1/coins/transfers",
        ),
    ] {
        let (status, bytes) =
            call(app(make(), flags), path, Some(b"invalid".to_vec()), false).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(bytes, fixture("unavailable.json"));
    }
    let mut request =
        Request::get("/internal/v1/coins/accounts/019a65f0-0000-7000-8000-000000000001/balance")
            .body(Body::from("x"))
            .unwrap();
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(
            Identity::san("coins.test.invalid").unwrap(),
        ));
    let response = app(make(), enabled()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        to_bytes(response.into_body(), 65536).await.unwrap(),
        fixture("invalid.json")
    );
    // A peer cannot delay an off/unauthenticated refusal by withholding a body.
    for (flags, expected) in [
        (Flags::default(), StatusCode::SERVICE_UNAVAILABLE),
        (enabled(), StatusCode::UNAUTHORIZED),
    ] {
        let request = Request::get(
            "/internal/v1/coins/accounts/019a65f0-0000-7000-8000-000000000001/balance",
        )
        .body(Body::from_stream(futures_util::stream::pending::<
            Result<axum::body::Bytes, std::io::Error>,
        >()))
        .unwrap();
        let response =
            tokio::time::timeout(Duration::from_secs(1), app(make(), flags).oneshot(request))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(response.status(), expected);
    }
    assert!(wire::identities(vec![]).is_err());
    assert!(
        wire::identities(vec![
            (
                "PORTAL_GAME_COINS_IDENTITIES".into(),
                "{\"coins.test.invalid\":[]}".into()
            ),
            (
                "GAME_AUTH_NATIVE_RECOVERY_LOCATOR_IDENTITIES".into(),
                "{\"coins.test.invalid\":[]}".into()
            ),
            ("OTERYN_ENV".into(), "testing".into()),
            ("PORTAL_NATIVE_PROTOCOL3_ENABLED".into(), "true".into()),
            ("PORTAL_NATIVE_RECOVERY_ENABLED".into(), "true".into()),
        ])
        .is_err()
    );
    assert!(
        wire::identities(vec![(
            "PORTAL_GAME_COINS_IDENTITIES".into(),
            "{\"coins.test.invalid\":[]}".into()
        )])
        .is_ok()
    );
    pool.close().await;
}

#[tokio::test]
async fn non_rfc_v7_identifiers_refuse_every_coin_route_before_writes() {
    let started = std::time::Instant::now();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let (a, b, _, _) = ids();
    let router = app(db.ledger(&[a, b]), enabled());
    for variant in ["0000", "c000", "e000"] {
        let invalid = format!("019a65f0-0000-7000-{variant}-000000000003");
        for route in ["transfers", "offers", "settlements", "cancellations"] {
            let original = parse(&fixture(&format!("{route}-request.json")));
            for field in ["operation_id", "reservation_id"] {
                if original.get(field).is_none() {
                    continue;
                }
                let mut value = original.clone();
                set(&mut value, field, Value::String(invalid.clone()));
                let path = format!(
                    "/internal/v1/coins/{}{route}",
                    if route == "transfers" { "" } else { "market/" }
                );
                let (status, bytes) = call(
                    router.clone(),
                    &path,
                    Some(canonical::encode(&value).unwrap()),
                    true,
                )
                .await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(bytes, fixture("invalid.json"));
            }
        }
        assert_eq!(
            call(
                router.clone(),
                &format!("/internal/v1/coins/operations/{invalid}"),
                None,
                true
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    for table in ["wallet_operations", "wallet_reservations", "wallet_entries"] {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(count, 0);
    }
    db.close().await;
    eprintln!(
        "PG non_rfc_v7_identifiers_refuse_every_coin_route_before_writes duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn legacy_excess_balance_is_readable_and_reducible_through_coin_dispatch() {
    let started = std::time::Instant::now();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let (a, b, _, _) = ids();
    let ledger = db.ledger(&[a, b]);
    let key = id();
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,$3)",
    )
    .bind(key)
    .bind(a)
    .bind(MAX_BALANCE + 1)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta) VALUES($1,$2,$3,$4,0)").bind(id()).bind(key).bind(a).bind(MAX_BALANCE + 1).execute(&db.pool).await.unwrap();
    let router = app(ledger.clone(), enabled());
    let (status, bytes) = call(
        router.clone(),
        &format!("/internal/v1/coins/accounts/{a}/balance"),
        None,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        member(&parse(&bytes), "transferable"),
        (MAX_BALANCE + 1).to_string()
    );
    let mut value = parse(&fixture("transfers-request.json"));
    set(&mut value, "amount", Value::String("1".into()));
    assert_eq!(
        call(
            router,
            "/internal/v1/coins/transfers",
            Some(canonical::encode(&value).unwrap()),
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(ledger.balance(a).await.unwrap().available, MAX_BALANCE);
    db.close().await;
    eprintln!(
        "PG legacy_excess_balance_is_readable_and_reducible_through_coin_dispatch duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
}

async fn money_state(db: &Database) -> String {
    sqlx::query_scalar("SELECT jsonb_build_array((SELECT jsonb_agg(to_jsonb(e) ORDER BY id) FROM wallet_entries e),(SELECT jsonb_agg(to_jsonb(h) ORDER BY id) FROM wallet_reservations h))::text")
        .fetch_one(&db.pool).await.unwrap()
}

async fn production_wallet(
    db: &Database,
) -> Ledger<wire::DatabasePolicy, wire::DatabasePolicy, wire::DatabasePolicy> {
    let (a, b, _, _) = ids();
    for account in [a, b] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$1::text||'@example.invalid','test','active',now(),'en')").bind(account).execute(&db.pool).await.unwrap();
    }
    fund(&db.ledger(&[a, b]), a, 1000).await;
    Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        wire::DatabasePolicy,
        wire::DatabasePolicy,
        wire::DatabasePolicy,
    )
    .with_coin_wire_v2_required(false)
}

#[tokio::test]
async fn l6_01_production_value_routes_restrict_sanctions_and_typed_bans() {
    let started = std::time::Instant::now();
    for restriction in ["sanction", "ban", "termination"] {
        for route in ["transfers", "offers", "settlements"] {
            for target in 0..2 {
                let Some(db) = Database::open().await else {
                    return;
                };
                let ledger = production_wallet(&db).await;
                let (a, b, _, offer) = ids();
                if route == "settlements" {
                    ledger.reserve_offer(offer, a, 100, 100).await.unwrap();
                }
                let account = if target == 0 { a } else { b };
                if route == "offers" && target == 1 {
                    db.close().await;
                    continue;
                }
                match restriction {
                    "sanction" => {
                        sqlx::query("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,'restriction','active','test',now()-interval '1 hour',now()+interval '1 day',$1)").bind(account).execute(&db.pool).await.unwrap();
                    }
                    "ban" => {
                        let sanction = id();
                        sqlx::query("INSERT INTO support_sanction_identities(sanction_id,account_id,kind) VALUES($1,$2,'ban')").bind(sanction).bind(account).execute(&db.pool).await.unwrap();
                        sqlx::query("INSERT INTO support_sanction_revisions(account_id,revision,sanction_id,intent,active,decision_at) VALUES($1,1,$2,'{}',true,now())").bind(account).bind(sanction).execute(&db.pool).await.unwrap();
                    }
                    _ => {
                        sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '14 days')").bind(account).execute(&db.pool).await.unwrap();
                    }
                }
                let before = money_state(&db).await;
                let router = wire::router(ledger, enabled(), map());
                let path = format!(
                    "/internal/v1/coins/{}{}",
                    if route == "transfers" { "" } else { "market/" },
                    route
                );
                let (_, body) = call(
                    router,
                    &path,
                    Some(fixture(&format!("{route}-request.json"))),
                    true,
                )
                .await;
                assert_eq!(
                    member(&parse(&body), "result"),
                    "transfer_blocked",
                    "{restriction} {route}: {}",
                    String::from_utf8_lossy(&body)
                );
                let after = money_state(&db).await;
                assert_eq!(before, after);
                db.close().await;
            }
        }
    }
    eprintln!(
        "PG l6_01_production_value_routes_restrict_sanctions_and_typed_bans {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn l6_02_production_value_replays_check_current_transfer_permission() {
    let started = std::time::Instant::now();
    for route in ["transfers", "offers", "settlements"] {
        let Some(db) = Database::open().await else {
            return;
        };
        let ledger = production_wallet(&db).await;
        let (a, _, _, offer) = ids();
        if route == "settlements" {
            ledger.reserve_offer(offer, a, 100, 100).await.unwrap();
        }
        let router = wire::router(ledger, enabled(), map());
        let path = format!(
            "/internal/v1/coins/{}{}",
            if route == "transfers" { "" } else { "market/" },
            route
        );
        let payload = fixture(&format!("{route}-request.json"));
        let (status, body) = call(router.clone(), &path, Some(payload.clone()), true).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        if route != "settlements" {
            sqlx::query("WITH quote AS (
                INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,consumed_at)
                VALUES(uuidv7(),$1,uuidv7(),10,100,'EUR',2,'testing',now(),now())
                RETURNING id,package_id
            ), purchase AS (
                INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,code,review_required)
                SELECT uuidv7(),$1,uuidv7(),id,package_id,10,100,'EUR',2,'testing',uuidv7(),'processing','review',true FROM quote
                RETURNING id
            ) INSERT INTO coin_purchase_holds(account_id,order_id,reason)
              SELECT $1,id,'reversal_insufficient_balance' FROM purchase")
                .bind(a).execute(&db.pool).await.unwrap();
            let before = money_state(&db).await;
            let (status, _) = call(router.clone(), &path, Some(payload.clone()), true).await;
            assert_eq!(status, StatusCode::OK, "{route} replay");
            let mut fresh = parse(&payload);
            set(&mut fresh, "operation_id", Value::String(id().to_string()));
            let (_, response) = call(
                router.clone(),
                &path,
                Some(canonical::encode(&fresh).unwrap()),
                true,
            )
            .await;
            assert_eq!(
                member(&parse(&response), "result"),
                "transfer_blocked",
                "{route} new debit"
            );
            assert_eq!(money_state(&db).await, before);
            sqlx::query("DELETE FROM coin_purchase_holds WHERE account_id=$1")
                .bind(a)
                .execute(&db.pool)
                .await
                .unwrap();
        }
        let before = money_state(&db).await;
        sqlx::query(
            "UPDATE accounts SET email_change_blocked_until=now()+interval '1 day' WHERE id=$1",
        )
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
        let (_, body) = call(router, &path, Some(payload), true).await;
        assert_eq!(
            member(&parse(&body), "result"),
            "transfer_blocked",
            "{route}: {}",
            String::from_utf8_lossy(&body)
        );
        let after = money_state(&db).await;
        assert_eq!(before, after);
        db.close().await;
    }
    eprintln!(
        "PG l6_02_production_value_replays_check_current_transfer_permission {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn sw3_02_suspended_seller_cancels_through_coin_router() {
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("real PostgreSQL required");
    let seller = id();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$1::text||'@example.invalid','test','active',now(),'en')").bind(seller).execute(&db.pool).await.unwrap();
    fund(&db.ledger(&[seller]), seller, 1000).await;
    let ledger = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        wire::DatabasePolicy,
        wire::DatabasePolicy,
        wire::DatabasePolicy,
    )
    .with_coin_wire_v2_required(false);
    let reservation = id();
    ledger
        .reserve_offer(reservation, seller, 200, 100)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(seller)
        .execute(&db.pool)
        .await
        .unwrap();
    let app = wire::router(ledger, enabled(), map());
    let mut body = parse(&fixture("cancellations-request.json"));
    set(&mut body, "operation_id", Value::String(id().to_string()));
    set(
        &mut body,
        "seller_account_id",
        Value::String(seller.to_string()),
    );
    set(
        &mut body,
        "reservation_id",
        Value::String(reservation.to_string()),
    );
    let other = id();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$1::text||'@example.invalid','test','active',now(),'en')").bind(other).execute(&db.pool).await.unwrap();
    for (seller, refusal) in [(id(), "unknown_account"), (other, "invalid")] {
        let mut invalid = body.clone();
        set(
            &mut invalid,
            "seller_account_id",
            Value::String(seller.to_string()),
        );
        let response = call(
            app.clone(),
            "/internal/v1/coins/market/cancellations",
            Some(canonical::encode(&invalid).unwrap()),
            true,
        )
        .await;
        assert_eq!(member(&parse(&response.1), "result"), refusal);
    }
    let lookup = format!(
        "/internal/v1/coins/operations/{}",
        member(&body, "operation_id")
    );
    let body = canonical::encode(&body).unwrap();
    let first = call(
        app.clone(),
        "/internal/v1/coins/market/cancellations",
        Some(body.clone()),
        true,
    )
    .await;
    assert_eq!(first.0, StatusCode::OK, "{:?}", first);
    let found = call(app.clone(), &lookup, None, true).await;
    assert_eq!(found.0, StatusCode::OK);
    assert_eq!(found.1, first.1);
    let replay = call(
        app,
        "/internal/v1/coins/market/cancellations",
        Some(body),
        true,
    )
    .await;
    assert_eq!(replay.0, StatusCode::OK);
    let mut expected = parse(&first.1);
    set(&mut expected, "result", Value::String("replay".into()));
    assert_eq!(canonical::encode(&expected).unwrap(), replay.1);
    let totals: (i64,i64) = sqlx::query_as("SELECT sum(available_delta)::bigint,sum(reserved_delta)::bigint FROM wallet_entries WHERE account_id=$1").bind(seller).fetch_one(&db.pool).await.unwrap();
    assert_eq!(totals, (1000, 0));
    db.close().await;
    eprintln!(
        "PG sw3_02_suspended_seller_cancels_through_coin_router {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn a3_l6_04_cancellation_returns_suspended_holder_once() {
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("PostgreSQL required");
    let ledger = production_wallet(&db).await;
    let (a, _, _, offer) = ids();
    ledger.reserve_offer(offer, a, 100, 100).await.unwrap();
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    let router = wire::router(ledger, enabled(), map());
    for _ in 0..2 {
        let (status, body) = call(
            router.clone(),
            "/internal/v1/coins/market/cancellations",
            Some(fixture("cancellations-request.json")),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    }
    let reserved: i64 = sqlx::query_scalar(
        "SELECT sum(reserved_delta)::bigint FROM wallet_entries WHERE account_id=$1",
    )
    .bind(a)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(reserved, 0);
    let releases: i64 =
        sqlx::query_scalar("SELECT count(*) FROM wallet_operations WHERE kind='release'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(releases, 1);
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    let (_, body) = call(
        router,
        "/internal/v1/coins/market/cancellations",
        Some(fixture("cancellations-request.json")),
        true,
    )
    .await;
    assert_eq!(member(&parse(&body), "result"), "account_inactive");
    let mut absent = parse(&fixture("cancellations-request.json"));
    set(
        &mut absent,
        "operation_id",
        Value::String(Uuid::now_v7().to_string()),
    );
    set(
        &mut absent,
        "seller_account_id",
        Value::String(Uuid::now_v7().to_string()),
    );
    let missing_router = wire::router(
        Ledger::new(
            db.pool.clone(),
            WalletFlags { enabled: true },
            wire::DatabasePolicy,
            wire::DatabasePolicy,
            wire::DatabasePolicy,
        ),
        enabled(),
        map(),
    );
    let (_, body) = call(
        missing_router,
        "/internal/v1/coins/market/cancellations",
        Some(canonical::encode(&absent).unwrap()),
        true,
    )
    .await;
    assert_eq!(member(&parse(&body), "result"), "unknown_account");
    db.close().await;
    eprintln!(
        "PG a3_l6_04_cancellation_returns_suspended_holder_once {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[test]
fn recovery_locator_metadata_does_not_disable_coins() {
    assert!(
        wire::identities(vec![
            (
                "PORTAL_GAME_COINS_IDENTITIES".into(),
                r#"{"coins.oteryn.internal":[]}"#.into()
            ),
            (
                "GAME_AUTH_NATIVE_RECOVERY_LOCATOR_IDENTITIES".into(),
                r#"{"locator.oteryn.internal":["019c0000-0000-7000-8000-000000000001/019c0000-0000-7000-8000-000000000002"]}"#.into()
            ),
            (
                "PORTAL_NATIVE_RECOVERY_LOCATOR_IDENTITIES".into(),
                r#"{"locator.oteryn.internal":"game-node-1"}"#.into()
            ),
        ])
        .is_ok()
    );
}

#[tokio::test]
async fn postgres_legacy_market_fences_new_seller_reserves() {
    if !op_auth::enabled() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "coin_http::postgres_legacy_market_fences_new_seller_reserves",
            ])
            .env("OTERYN_COIN_OP_AUTH_ENABLED", "true")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{stdout}"
        );
        return;
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL is required");
    let (seller, buyer, transfer, reservation) = ids();
    let ledger = db.ledger(&[seller, buyer]).with_coin_maturity(true);
    fund(&ledger, seller, 100).await;
    ledger.transfer(transfer, seller, buyer, 10).await.unwrap();
    ledger
        .reserve_offer(reservation, seller, 30, 100)
        .await
        .unwrap();
    let router = app(ledger.clone(), enabled());
    for (path, raw) in [
        (
            "/internal/v1/coins/transfers",
            fixture("transfers-request.json"),
        ),
        (
            "/internal/v1/coins/market/offers",
            fixture("offers-request.json"),
        ),
    ] {
        let mut fresh = parse(&raw);
        set(&mut fresh, "operation_id", Value::String(id().to_string()));
        assert_eq!(
            call(
                router.clone(),
                path,
                Some(canonical::encode(&fresh).unwrap()),
                true
            )
            .await,
            (StatusCode::SERVICE_UNAVAILABLE, fixture("unavailable.json")),
            "{path} fresh operation",
        );
        let (status, replay) = call(router.clone(), path, Some(raw), true).await;
        assert_eq!(status, StatusCode::OK);
        let lookup = format!(
            "/internal/v1/coins/operations/{}",
            member(parse(&replay).get("receipt").unwrap(), "operation_id")
        );
        let (_, first) = call(router.clone(), &lookup, None, true).await;
        let mut expected = parse(&first);
        set(&mut expected, "result", Value::String("replay".into()));
        assert_eq!(replay, canonical::encode(&expected).unwrap());
    }
    assert_eq!(ledger.balance(seller).await.unwrap().reserved, 30);
    for route in ["settlements", "cancellations"] {
        let path = format!("/internal/v1/coins/market/{route}");
        let mut request = parse(&fixture(&format!("{route}-request.json")));
        set(
            &mut request,
            "operation_id",
            Value::String(id().to_string()),
        );
        let raw = canonical::encode(&request).unwrap();
        let (status, first) = call(router.clone(), &path, Some(raw.clone()), true).await;
        assert_eq!(status, StatusCode::OK, "{route}");
        let mut expected = parse(&first);
        set(&mut expected, "result", Value::String("replay".into()));
        assert_eq!(
            call(router.clone(), &path, Some(raw), true).await,
            (StatusCode::OK, canonical::encode(&expected).unwrap()),
        );
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_v1_market_receipts_survive_pending_inventory_and_rollback() {
    use super::maturity::{maturity_clock, maturity_db, seed_purchase};

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    for issuance in [true, false] {
        let db = maturity_db().await.expect("PostgreSQL is required");
        let (seller, buyer, _, _) = ids();
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale)
             VALUES($1,'seller@example.test','fixture','active','en')",
        )
        .bind(seller)
        .execute(&db.pool)
        .await
        .unwrap();
        let legacy = db.ledger(&[seller, buyer]);
        fund(&legacy, seller, 100).await;
        assert_eq!(
            call(
                app(legacy.clone(), enabled()),
                "/internal/v1/coins/market/offers",
                Some(fixture("offers-request.json")),
                true,
            )
            .await
            .0,
            StatusCode::OK
        );
        let purchased_at = maturity_clock(&db).await;
        let purchase_id = id();
        seed_purchase(
            &db,
            &legacy,
            seller,
            40,
            oteryn_wallet::PurchaseCapture {
                purchase_id,
                provider: "fixture",
                capture_id: &purchase_id.to_string(),
                method_code: "fixture:card",
                purchased_at,
                sandbox: false,
            },
            oteryn_wallet::PurchasePolicy {
                revision: "fixture",
                hold_days: 30,
                trust_age_days: 90,
                trust_purchases: 3,
                method_allows_trust: false,
                trusted_at_quote: false,
            },
        )
        .await;
        let router = app(legacy.clone().with_coin_maturity(issuance), enabled());
        let mut committed = Vec::new();
        for (route, available, reserved) in
            [("settlements", "70", "20"), ("cancellations", "90", "0")]
        {
            let path = format!("/internal/v1/coins/market/{route}");
            let mut request = parse(&fixture(&format!("{route}-request.json")));
            let key = id();
            set(&mut request, "operation_id", Value::String(key.to_string()));
            let raw = canonical::encode(&request).unwrap();
            let (status, first) = call(router.clone(), &path, Some(raw.clone()), true).await;
            assert_eq!(status, StatusCode::OK, "{route}, issuance={issuance}");
            let parsed = parse(&first);
            let receipt = parsed.get("receipt").unwrap();
            assert_eq!(member(receipt, "transferable_after"), available);
            assert_eq!(member(receipt, "non_transferable_after"), "0");
            assert_eq!(member(receipt, "reserved_after"), reserved);
            // A node running the old code could already have retained a marker.
            sqlx::query("INSERT INTO wallet_coin_legacy_unavailable(operation_id) VALUES($1)")
                .bind(key)
                .execute(&db.pool)
                .await
                .unwrap();
            committed.push((path, key, raw, first));
        }
        sqlx::query("UPDATE test_maturity_clock SET ts=$1")
            .bind(purchased_at + time::Duration::days(31))
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(legacy.maturity_balance(seller).await.unwrap().pending, 0);
        for (path, key, raw, first) in committed {
            let lookup = format!("/internal/v1/coins/operations/{key}");
            assert_eq!(
                call(router.clone(), &lookup, None, true).await,
                (StatusCode::OK, first.clone()),
            );
            let mut expected = parse(&first);
            set(&mut expected, "result", Value::String("replay".into()));
            assert_eq!(
                call(router.clone(), &path, Some(raw), true).await,
                (StatusCode::OK, canonical::encode(&expected).unwrap()),
            );
        }
        assert_eq!(legacy.balance(seller).await.unwrap().available, 130);
        assert_eq!(legacy.balance(buyer).await.unwrap().available, 10);
        db.close().await;
    }
}

#[tokio::test]
async fn inactive_locator_settings_preserve_coin_guards() {
    let db = Database::open().await.expect("PostgreSQL required");
    let (account, _, _, _) = ids();
    let balance = format!("/internal/v1/coins/accounts/{account}/balance");
    for locator in ["{", r#"{"coins.test.invalid":[]}"#] {
        let mut vars = vec![
            (
                "PORTAL_GAME_COINS_IDENTITIES".into(),
                r#"{"coins.test.invalid":[]}"#.into(),
            ),
            ("OTERYN_ENV".into(), "testing".into()),
            ("PORTAL_NATIVE_PROTOCOL3_ENABLED".into(), "true".into()),
            (
                oteryn_internal_api::identity_config::RECOVERY_LOCATOR_IDENTITIES.into(),
                locator.into(),
            ),
        ];
        let app = wire::router(
            db.ledger(&[account]),
            enabled(),
            wire::identities(vars.clone()).unwrap(),
        );
        assert_eq!(
            call(app.clone(), &balance, None, false).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(
                app.clone(),
                "/internal/v1/coins/transfers",
                Some(b"{}".to_vec()),
                true
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(call(app, &balance, None, true).await.0, StatusCode::OK);
        vars.push(("PORTAL_NATIVE_RECOVERY_ENABLED".into(), "true".into()));
        assert!(wire::identities(vars).is_err());
    }
    db.close().await;
}
