use super::super::{Flags, configured_backend, router};
use super::{PgPool, Uuid};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use oteryn_db::test_support::{create_fixture_schema, drop_fixture_schema, global_lock_guard};
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn signed_in(pool: &PgPool) -> TestResult<(Uuid, String)> {
    let account = Uuid::now_v7();
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    sqlx::query(
        "WITH actor AS (
             INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
             VALUES ($1,$1::text||'@example.invalid','fixture','active','en',now())
             RETURNING id,native_security_generation
         )
         INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,
                                  idle_expires_at,absolute_expires_at,authorization_generation)
         SELECT $2,repeat('a',64),id,'test',now()+interval '30 minutes',
                now()+interval '1 day',native_security_generation FROM actor",
    )
    .bind(account)
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .execute(pool)
    .await?;
    Ok((
        account,
        format!("{}={token}", oteryn_web::session::COOKIE_NAME),
    ))
}

async fn get(app: &Router, path: &str, cookie: &str) -> TestResult<Response> {
    Ok(app
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?)
}

async fn html(response: Response) -> TestResult<String> {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 1_000_000).await?.to_vec(),
    )?)
}

#[tokio::test]
async fn postgres_redemption_history_owner_other_anonymous_empty_and_paging() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let _guard = global_lock_guard().await?;
    let admin = oteryn_db::lazy_pool(&url)?;
    let schema = format!("shop_redemptions_{}", Uuid::now_v7().simple());
    create_fixture_schema(&admin, &schema).await?;
    let options: PgConnectOptions = url.parse()?;
    let pool = PgPoolOptions::new()
        .connect_with(options.options([("search_path", schema.as_str())]))
        .await?;
    let result = check_redemption_history(&pool).await;
    pool.close().await;
    drop_fixture_schema(&admin, &schema).await?;
    result
}

async fn check_redemption_history(pool: &PgPool) -> TestResult {
    oteryn_db::migrate(pool).await?;
    let (owner, owner_cookie) = signed_in(pool).await?;
    let (other, other_cookie) = signed_in(pool).await?;
    let (_, empty_cookie) = signed_in(pool).await?;
    let app = router(
        pool.clone(),
        Flags {
            shop: true,
            ..Flags::default()
        },
        configured_backend(pool.clone(), None),
        vec!["https://portal.test".into()],
    );
    seed_redemptions(pool, owner, other).await?;

    let path = "/en/shop/history/redemptions";
    let response = get(&app, path, "").await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/en/login");

    let wallet = html(get(&app, "/en/shop/history", &owner_cookie).await?).await?;
    assert!(wallet.contains(path));
    let en = html(get(&app, path, &owner_cookie).await?).await?;
    assert!(en.contains("Code redemption history"));
    assert!(en.contains("Premium days × 7"));
    assert!(en.contains("Items × 3"));
    assert!(en.contains("Awaiting Game delivery"));
    assert!(en.contains("Granted"));
    assert!(!en.contains("Oteryn Coins × 12"));
    assert!(en.contains("2026-12-01"));
    assert!(en.contains("WNER-****-****-****"));
    assert!(!en.contains("WNER-ABCD-EFGH-JKLM"));
    assert!(!en.contains("FRGN"));
    assert_eq!(en.matches("WNER-****-****-****").count(), 25);

    let pl = html(get(&app, "/pl/shop/history/redemptions", &owner_cookie).await?).await?;
    assert!(pl.contains("Historia realizacji kodów"));
    assert!(pl.contains("Dni Premium × 7"));
    assert!(pl.contains("Przedmioty × 3"));
    assert!(pl.contains("Oczekuje na dostawę w grze"));
    assert!(pl.contains("Przyznano"));

    let older = en
        .split_once("/en/shop/history/redemptions?before=")
        .and_then(|(_, tail)| tail.split_once('"'))
        .map(|(cursor, _)| cursor)
        .ok_or("missing older page link")?;
    let older_path = format!("{path}?before={older}");
    let older_page = html(get(&app, &older_path, &owner_cookie).await?).await?;
    assert_eq!(older_page.matches("WNER-****-****-****").count(), 1);
    assert!(older_page.contains("Oteryn Coins × 12"));
    assert!(!older_page.contains("WNER-ABCD-EFGH-JKLM"));
    assert!(!older_page.contains("?before="));

    let other_page = html(get(&app, path, &other_cookie).await?).await?;
    assert!(other_page.contains("FRGN-****-****-****"));
    assert!(!other_page.contains("WNER"));
    let foreign_cursor = html(get(&app, &older_path, &other_cookie).await?).await?;
    assert!(!foreign_cursor.contains("WNER"));

    let empty = html(get(&app, path, &empty_cookie).await?).await?;
    assert!(empty.contains("No code redemptions."));
    assert!(!empty.contains("?before="));
    let malformed = get(&app, &format!("{path}?before=invalid"), &owner_cookie).await?;
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

async fn seed_redemptions(pool: &PgPool, owner: Uuid, other: Uuid) -> TestResult {
    sqlx::query(
        "WITH rewards(n,kind,amount) AS (
             SELECT n, CASE n WHEN 1 THEN 'coins' WHEN 2 THEN 'item_grant' ELSE 'premium_days' END,
                    CASE n WHEN 1 THEN 12 WHEN 2 THEN 3 ELSE 7 END
             FROM generate_series(1,27) AS n
         ), batches AS (
             INSERT INTO code_batches(id,kind,amount,max_per_code,max_per_account,
                                      valid_from,valid_until,created_by,note)
             SELECT uuidv7(),kind,amount,1,1,now()-interval '1 day',now()+interval '1 day',
                    $1,n::text FROM rewards RETURNING id,note,kind,amount
         ), codes AS (
             INSERT INTO gift_codes(id,batch_id,code_hash,support_prefix)
             SELECT uuidv7(),id,sha256(convert_to(
                    CASE note WHEN '1' THEN 'WNERABCDEFGHJKLM' ELSE note END,'UTF8')),
                    CASE note WHEN '27' THEN 'FRGN' ELSE 'WNER' END
             FROM batches RETURNING id,batch_id
         ), redemptions AS (
             INSERT INTO code_redemptions(id,code_id,account_id,character_ref,idempotency_key,created_at)
             SELECT ('019ad8ea-0000-7000-8000-'||lpad(note,12,'0'))::uuid,codes.id,
                    CASE note WHEN '27' THEN $2 ELSE $1 END,
                    CASE kind WHEN 'item_grant' THEN uuidv7() END,
                    uuidv7(),'2026-12-01 00:00:00+00'::timestamptz
             FROM codes JOIN batches ON batches.id=codes.batch_id
             RETURNING id,code_id,character_ref
         )
         INSERT INTO code_game_commands(redemption_id,character_ref,amount)
         SELECT redemptions.id,character_ref,amount FROM redemptions
         JOIN codes ON codes.id=redemptions.code_id JOIN batches ON batches.id=codes.batch_id
         WHERE kind='item_grant'",
    )
    .bind(owner)
    .bind(other)
    .execute(pool)
    .await?;
    Ok(())
}
