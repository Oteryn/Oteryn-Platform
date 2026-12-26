use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use tower::ServiceExt;

const SELL: &str = "/en/account/bazaar/sell";

async fn browser(
    app: &Router,
    token: &str,
    path: &str,
    form: Option<&str>,
) -> (StatusCode, String) {
    let request = if form.is_some() {
        Request::post(path)
    } else {
        Request::get(path)
    };
    let mut request = request
        .header(
            "cookie",
            format!("{}={token}", oteryn_web::session::COOKIE_NAME),
        )
        .header("origin", "https://portal.test")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form.map_or_else(Body::empty, |form| {
            Body::from(format!("_csrf={}&{form}", "c".repeat(64)))
        }))
        .unwrap();
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            12345,
        ))));
    let response = app.clone().oneshot(request).await.unwrap();
    (
        response.status(),
        String::from_utf8(
            to_bytes(response.into_body(), 256 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap(),
    )
}

async fn seller_session(db: &BrowserFixture, token: &str, sudo: bool) {
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                     idle_expires_at,absolute_expires_at,sudo_until,authorization_generation)
                 SELECT $1,id,repeat('c',64),'fixture',now()+interval '1 hour',now()+interval '1 day',
                      CASE WHEN $3 THEN now()+interval '15 minutes' END,native_security_generation
                 FROM accounts WHERE id=$2")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(uid("11")).bind(sudo)
        .execute(&db.pool).await.unwrap();
}

async fn quoted_form(app: &Router, token: &str) -> String {
    let (status, html) = browser(app, token, SELL, None).await;
    assert_eq!(status, StatusCode::OK);
    let mut form = auction(uid("31"));
    form.request_id = html
        .split_once("name=\"request_id\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    serde_urlencoded::to_string(form).unwrap()
}

async fn effects(db: &BrowserFixture) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM bazaar_listings WHERE kind='character'),
        (SELECT count(*) FROM wallet_operations WHERE reason='bazaar-listing-deposit'),
        (SELECT count(*) FROM bazaar_game_outbox WHERE command='LockBazaarCharacter')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn mounted_create_requires_complete_form_and_seller_checks() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let mut db = fixture(100).await;
    std::sync::Arc::make_mut(&mut db.runtime.config).free_first_listing = false;
    let app = db.runtime.browser_router();
    for (i, change) in [
        "UPDATE accounts SET email_verified_at=NULL WHERE id=$1",
        "UPDATE accounts SET email_verified_at=now() WHERE id=$1",
        "DELETE FROM account_mfa_totp WHERE account_id=$1",
    ]
    .into_iter()
    .enumerate()
    {
        sqlx::query(change)
            .bind(uid("11"))
            .execute(&db.pool)
            .await
            .unwrap();
        let token = format!("{:064x}", i + 1);
        seller_session(&db, &token, i != 1).await;
        let form = quoted_form(&app, &token).await;
        assert_eq!(
            browser(&app, &token, SELL, Some(&form)).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(effects(&db).await, (0, 0, 0));
        assert_eq!(portfolio(&db, uid("11")).await, (100, 0));
    }
    db.end().await;
}

#[tokio::test]
async fn mounted_create_resume_reauthorizes_once_then_publishes() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let mut db = fixture(100).await;
    std::sync::Arc::make_mut(&mut db.runtime.config).free_first_listing = false;
    let app = db.runtime.browser_router();
    let first = "a".repeat(64);
    seller_session(&db, &first, true).await;
    let form = quoted_form(&app, &first).await;
    for invalid in [
        form.replace("quantity=1", "quantity=bad"),
        form.replace("&publish_snapshot=true", ""),
    ] {
        assert_eq!(
            browser(&app, &first, SELL, Some(&invalid)).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(effects(&db).await, (0, 0, 0));
        assert_eq!(available(&db).await, 100);
    }
    assert_eq!(
        browser(&app, &first, SELL, Some(&form)).await.0,
        StatusCode::SEE_OTHER
    );
    let listing: Uuid = sqlx::query_scalar("SELECT id FROM bazaar_listings WHERE kind='character'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let path = format!("/en/account/bazaar/{listing}/control");
    let resume = format!("action=resume&request_id={}", Uuid::now_v7());
    sqlx::query("UPDATE web_sessions SET sudo_until=NULL WHERE account_id=$1")
        .bind(uid("11"))
        .execute(&db.pool)
        .await
        .unwrap();
    authorize_buyer(&db).await;
    for token in [&first[..], BUYER_SESSION_TOKEN] {
        assert_eq!(
            browser(&app, token, &path, Some(&resume)).await.0,
            StatusCode::FORBIDDEN
        );
    }
    let owner = "b".repeat(64);
    seller_session(&db, &owner, true).await;
    assert_eq!(
        browser(&app, &owner, &path, Some("action=resume&request_id=bad"))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM bazaar_authority_browser_requests")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    let submit = || browser(&app, &owner, &path, Some(&resume));
    let (a, b) = tokio::join!(submit(), submit());
    assert_eq!((a.0, b.0), (StatusCode::SEE_OTHER, StatusCode::SEE_OTHER));
    assert_eq!(
        browser(
            &app,
            &owner,
            &path,
            Some(&resume.replace("resume", "cancel"))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let stored: Vec<u8> =
        sqlx::query_scalar("SELECT session_hash FROM bazaar_authority_assets WHERE listing_id=$1")
            .bind(listing)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(stored, Sha256::digest(owner.as_bytes()).to_vec());
    activate(&db, listing).await;
    assert_eq!(submit().await.0, StatusCode::SEE_OTHER);
    assert_eq!(effects(&db).await, (1, 1, 1));
    assert_eq!(available(&db).await, 50);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM bazaar_authority_browser_requests WHERE action='resume'"
        )
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        1
    );
    db.end().await;
}

#[tokio::test]
async fn item_policy_checks_fresh_escrow_and_preserves_return() {
    use crate::moderation::{StaffCommand, execute_staff};
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = fixture(100).await;
    let mut tx = db.pool.begin().await.unwrap();
    let items = db.runtime.item_catalogue(&mut tx, uid("12")).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].revision, 4);
    assert!(items[0].tradeable);
    assert!(db.runtime.item_catalogue(&mut tx, uid("13")).await.is_err());
    tx.commit().await.unwrap();
    let mut input = auction(uid("21"));
    input.kind = "item".into();
    input.asset_id = uid("71");
    input.definition_key = items[0].key.clone();
    let restrict = async |denied, minimum_value| {
        let mut tx = db.pool.begin().await.unwrap();
        execute_staff(
            &mut tx,
            uid("81"),
            &StaffCommand::RestrictItem {
                id: Uuid::now_v7(),
                world: uid("12"),
                family: "item".into(),
                production_key: input.definition_key.clone(),
                revision_ref: "v1".into(),
                minimum_value,
                denied,
                reason: "Reviewed item trading rules".into(),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    };
    for (deny, minimum) in [(true, 1), (false, 101)] {
        restrict(deny, minimum).await;
        assert!(matches!(
            create(&db, input.clone()).await,
            Err(Error::Denied)
        ));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM bazaar_authority_assets WHERE asset_id=$1"
            )
            .bind(input.asset_id)
            .fetch_one(&db.pool)
            .await
            .unwrap(),
            0
        );
    }
    restrict(false, 1).await;
    let listing = create(&db, input.clone()).await.unwrap();
    restrict(true, 1).await;
    assert_eq!(create(&db, input.clone()).await.unwrap(), listing);
    db.runtime
        .control(uid("11"), [1; 32], uid("20"), Uuid::now_v7(), "cancel")
        .await
        .unwrap();
    db.runtime.advance(uid("20")).await.unwrap();
    assert_eq!(item_command_count(&db, Command::Return).await, 1);
    db.end().await;
}

fn composed(db: &BrowserFixture) -> Router {
    db.runtime
        .browser_router()
        .merge(oteryn_store::web::configured_router_with_topups_from(
            db.pool.clone(),
            None,
            Default::default(),
            |name| (name == "OTERYN_PUBLIC_ORIGIN").then(|| "https://portal.test".into()),
        ))
}

async fn email_code(db: &BrowserFixture, operation: Uuid) -> String {
    sqlx::query_scalar(
        "SELECT split_part(text_body,'Code: ',2) FROM email_outbox
        WHERE account_id=$1 AND text_body LIKE '%'||$2::uuid::text||'%'",
    )
    .bind(uid("13"))
    .bind(operation)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn approve(
    app: &Router,
    token: &str,
    path: &str,
    form: &str,
    proof: &str,
    destination: &str,
) {
    let (status, html) = browser(app, token, path, Some(&format!("{form}&proof={proof}"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(&format!("action=\"{destination}\"")));
    assert_eq!(html.contains("name=\"proof\""), path == destination);
    for field in form.split('&') {
        if field == "action=bid" && destination.ends_with("/bids") {
            assert!(!html.contains("name=\"action\""));
        } else {
            let (name, value) = field.split_once('=').unwrap();
            assert!(html.contains(&format!("name=\"{name}\" value=\"{value}\"")));
        }
    }
}

#[tokio::test]
async fn mounted_scoped_bid_and_winner_payment() {
    // Isolate the process-wide rollout and the synthetic MFA encryption key.
    if std::env::var_os("BAZAAR_MOUNTED_CHILD").is_none() {
        let module = module_path!().split_once("::").unwrap().1;
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::mounted_scoped_bid_and_winner_payment"),
            ])
            .env("BAZAAR_MOUNTED_CHILD", "1")
            .env("OTERYN_MFA_KEY", "ab".repeat(32))
            .env("OTERYN_COIN_OP_AUTH_ENABLED", "true")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("running 1 test"),
            "{stdout}"
        );
        return;
    }
    assert!(oteryn_wallet::op_auth::enabled());
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    for expires in [false, true] {
        let (db, listing, _) = tibia_fixture(true, false).await;
        let buyer = uid("13");
        let token = BUYER_SESSION_TOKEN;
        let app = composed(&db);
        if !expires {
            let password = Uuid::now_v7().to_string();
            sqlx::query("UPDATE accounts SET password_hash=$1 WHERE id=$2")
                .bind(oteryn_identity::password::hash(&password).unwrap())
                .bind(buyer)
                .execute(&db.pool)
                .await
                .unwrap();
            oteryn_identity::mfa::Mfa::configured(db.pool.clone())
                .unwrap()
                .enroll_with_secret(buyer, &password, [7; 20])
                .await
                .unwrap()
                .unwrap();
            sqlx::query("UPDATE account_mfa_totp SET confirmed=true WHERE account_id=$1")
                .bind(buyer)
                .execute(&db.pool)
                .await
                .unwrap();
        }
        issue_buyer_session(&db, token, false).await.unwrap();
        fund(&db, buyer, 13).await;
        let auth = format!("/en/shop/authorize-auction/{listing}");
        let bids = format!("/en/account/bazaar/{listing}/bids");
        let control = format!("/en/account/bazaar/{listing}/control");
        let bid = Uuid::now_v7();
        let fields = format!(
            "request_id={bid}&maximum=121&buyer_character_id={}",
            uid("14")
        );
        let begin = format!("action=bid&{fields}");
        approve(&app, token, &auth, &begin, "bad", &auth).await;
        assert_eq!(
            browser(&app, token, &bids, Some(&fields)).await.0,
            StatusCode::FORBIDDEN
        );
        let proof = if expires {
            email_code(&db, bid).await
        } else {
            // Independent test authenticator using only the standard library.
            let result = std::process::Command::new("python3")
                .args([
                    "-c",
                    r#"
import hmac,time
counter = (int(time.time()) // 30).to_bytes(8,'big')
digest = hmac.digest(bytes([7])*20,counter,'sha1')
offset = digest[-1] & 15
print(f'{(int.from_bytes(digest[offset:offset+4],"big") & 0x7fffffff) % 1000000:06d}')
"#,
                ])
                .output()
                .unwrap();
            assert!(result.status.success());
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        approve(&app, token, &auth, &begin, &proof, &bids).await;
        for changed in [
            fields.replace("maximum=121", "maximum=122"),
            fields.replace(&uid("14").to_string(), &uid("15").to_string()),
        ] {
            assert_eq!(
                browser(&app, token, &bids, Some(&changed)).await.0,
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(portfolio(&db, buyer).await, (13, 0));
        for _ in 0..2 {
            assert_eq!(
                browser(&app, token, &bids, Some(&fields)).await.0,
                StatusCode::SEE_OTHER
            );
        }
        assert_eq!(portfolio(&db, buyer).await, (0, 13));
        let end = close(&db, listing, if expires { 72 * 3600 - 2 } else { 1 }).await;
        assert!(awaiting_payment(&db, listing).await);
        fund(&db, buyer, 87).await;
        sqlx::query("DELETE FROM account_mfa_totp WHERE account_id=$1")
            .bind(buyer)
            .execute(&db.pool)
            .await
            .unwrap();
        let winner = "f".repeat(64);
        issue_buyer_session(&db, &winner, false).await.unwrap();
        let seller = "a".repeat(64);
        seller_session(&db, &seller, true).await;
        let pay = Uuid::now_v7();
        let form = format!("action=pay&request_id={pay}");
        for path in [&auth, &control] {
            assert_eq!(
                browser(&app, &seller, path, Some(&form)).await.0,
                StatusCode::FORBIDDEN
            );
        }
        approve(
            &app,
            &winner,
            &auth,
            &form,
            &Uuid::now_v7().to_string(),
            &auth,
        )
        .await;
        assert_eq!(
            browser(&app, &winner, &control, Some(&form)).await.0,
            StatusCode::FORBIDDEN
        );
        approve(
            &app,
            &winner,
            &auth,
            &form,
            &email_code(&db, pay).await,
            &control,
        )
        .await;
        let other = form.replace(&pay.to_string(), &Uuid::now_v7().to_string());
        assert_eq!(
            browser(&app, &winner, &control, Some(&other)).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(portfolio(&db, buyer).await, (87, 13));
        let post = || browser(&app, &winner, &control, Some(&form));
        if expires {
            wait_for_deadline(&db, end).await;
            let (result, expiry) = tokio::join!(post(), db.runtime.advance(listing));
            expiry.unwrap();
            assert_eq!(result.0, StatusCode::FORBIDDEN);
            assert_eq!(portfolio(&db, buyer).await, (87, 0));
        } else {
            let (a, b) = tokio::join!(post(), post());
            assert_eq!((a.0, b.0), (StatusCode::SEE_OTHER, StatusCode::SEE_OTHER));
            assert_eq!(
                listing_state(&db, listing).await,
                crate::State::AwaitingDelivery
            );
            assert_eq!(portfolio(&db, buyer).await, (0, 100));
        }
        let evidence:(bool,bool,bool,bool,bool)=sqlx::query_as(
            "SELECT deadline=$2,
                (SELECT consumed_at IS NOT NULL FROM wallet_op_authorizations WHERE operation_id=$3),
                EXISTS(SELECT FROM bazaar_settlements WHERE listing_id=$1),
                EXISTS(SELECT FROM bazaar_auction_annulments WHERE listing_id=$1),
                EXISTS(SELECT FROM bazaar_game_outbox WHERE listing_id=$1 AND command='UnlockBazaarCharacter')
             FROM bazaar_auction_payment_windows WHERE listing_id=$1")
            .bind(listing).bind(end+time::Duration::hours(72)).bind(pay).fetch_one(&db.pool).await.unwrap();
        assert_eq!(evidence, (true, !expires, !expires, expires, false));
        db.end().await;
    }
}

#[tokio::test]
async fn stored_bid_proof_applies_across_rollout() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    assert!(!oteryn_wallet::op_auth::enabled());
    for ambiguous in [false, true] {
        let (db, listing, _) = tibia_fixture(true, false).await;
        let buyer = uid("13");
        let hash = issue_buyer_session(&db, BUYER_SESSION_TOKEN, false)
            .await
            .unwrap();
        fund(&db, buyer, 150).await;
        let bid = Uuid::now_v7();
        let character = uid("14");
        let binding = oteryn_wallet::op_auth::Binding {
            operation: bid,
            effect: oteryn_wallet::op_auth::Effect::BazaarBid,
            sender: buyer,
            recipient: uid("11"),
            amount: 121,
            context: &format!("{listing}:{character}"),
        };
        confirm(&db.pool, &binding, &hash).await.unwrap();
        let app = composed(&db);
        let path = format!("/en/account/bazaar/{listing}/bids");
        let form = format!("request_id={bid}&maximum=121&buyer_character_id={character}");
        assert_eq!(
            browser(
                &app,
                BUYER_SESSION_TOKEN,
                &path,
                Some(&form.replace("maximum=121", "maximum=122"))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(portfolio(&db, buyer).await, (150, 0));
        if ambiguous {
            accept_legacy_core_bid(&db, listing, buyer, bid)
                .await
                .unwrap();
        } else {
            assert_eq!(
                browser(&app, BUYER_SESSION_TOKEN, &path, Some(&form))
                    .await
                    .0,
                StatusCode::SEE_OTHER
            );
        }
        close(&db, listing, 1).await;
        assert_eq!(awaiting_payment(&db, listing).await, ambiguous);
        assert_eq!(
            portfolio(&db, buyer).await,
            if ambiguous { (137, 13) } else { (50, 100) }
        );
        db.end().await;
    }
}

#[tokio::test]
async fn stored_payment_proof_applies_to_legacy_window() {
    use oteryn_wallet::op_auth::{self, Binding, Challenge, Effect};
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    let buyer = uid("13");
    authorize_buyer(&db).await;
    fund(&db, buyer, 13).await;
    coin_bid(&db, listing, buyer, 121).await.unwrap();
    close(&db, listing, 1).await;
    fund(&db, buyer, 87).await;
    let request = Uuid::now_v7();
    let mut tx = db.pool.begin().await.unwrap();
    let context:String=sqlx::query_scalar(
        "SELECT concat(listing_id,':',reservation,':',price) FROM bazaar_auction_payment_windows WHERE listing_id=$1"
    ).bind(listing).fetch_one(&mut *tx).await.unwrap();
    let binding = Binding {
        operation: request,
        effect: Effect::BazaarPayment,
        sender: buyer,
        recipient: uid("11"),
        amount: 87,
        context: &context,
    };
    assert_eq!(
        op_auth::prepare_in(&mut tx, &binding, &buyer_session_hash())
            .await
            .unwrap(),
        Challenge::Totp
    );
    tx.commit().await.unwrap();
    let app = composed(&db);
    let path = format!("/en/account/bazaar/{listing}/control");
    let form = format!("action=pay&request_id={request}");
    assert_eq!(
        browser(&app, BUYER_SESSION_TOKEN, &path, Some(&form))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(portfolio(&db, buyer).await, (87, 13));
    assert!(awaiting_payment(&db, listing).await);
    db.end().await;
}
