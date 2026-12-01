use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use sqlx::postgres::PgConnectOptions;
use tower::ServiceExt;

const TEST: &str =
    "collection::tests::configured_router_tests::postgres_configured_collection_world_flags";
const SCHEMA: &str = "OTERYN_COLLECTION_TEST_SCHEMA";
const ORIGIN: &str = "https://portal.example.invalid";
const SOURCE: &str = "synthetic:collection";

#[tokio::test]
async fn postgres_configured_collection_world_flags()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    if let Ok(schema) = std::env::var(SCHEMA) {
        check_collection_routes(&schema).await;
        return Ok(());
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let card = Uuid::parse_str("019a0000-0000-7010-8000-000000000001").unwrap();
    let db = Database::with_card_id(card)
        .await
        .ok_or("PostgreSQL is required for the configured Collection regression")?;
    let world = Uuid::now_v7();
    seed_journal_ownership(&db, world, SOURCE).await;
    let stream = stage_journal_cut(&db, world, SOURCE).await;
    sqlx::query("UPDATE pd_streams SET published_through=1 WHERE stream_key=$1")
        .bind(stream)
        .execute(&db.pool)
        .await
        .unwrap();

    let staff = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
                 VALUES($1,'collection-staff@example.invalid','unused','active',now(),'en')",
    )
    .bind(staff)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
                 SELECT $1,id FROM roles WHERE key IN ('game_admin','platform_admin')",
    )
    .bind(staff)
    .execute(&db.pool)
    .await
    .unwrap();
    let grant = "7b".repeat(32);
    sqlx::query(
        "WITH enrollment AS (
             INSERT INTO account_mfa_totp(account_id,secret,confirmed)
             VALUES($1,decode('00','hex'),true) RETURNING generation
         )
         INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
         SELECT sha256(convert_to($2,'UTF8')),$1,enrollment.generation,
             sha256(convert_to(a.password_hash,'UTF8')),'grant',now()+interval '1 hour'
         FROM enrollment JOIN accounts a ON a.id=$1",
    )
    .bind(staff)
    .bind(&grant)
    .execute(&db.pool)
    .await
    .unwrap();
    let (cookie, csrf) = browser_identity(&db.pool, db.trust.account, None).await;
    let (staff_cookie, staff_csrf) = browser_identity(&db.pool, staff, Some(grant)).await;
    let deck = Uuid::now_v7();

    for (collection, primary, legacy, expected) in [
        (true, None, Some("1"), StatusCode::OK),
        (true, Some("true"), None, StatusCode::OK),
        (true, Some("true"), Some("1"), StatusCode::OK),
        (
            true,
            Some("true"),
            Some("0"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            true,
            Some("false"),
            Some("1"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (true, None, None, StatusCode::SERVICE_UNAVAILABLE),
        (false, None, Some("1"), StatusCode::NOT_FOUND),
        (true, None, Some("1"), StatusCode::OK),
    ] {
        // Configure a new process against the same committed rows and sessions.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", TEST, "--nocapture"])
            .env(SCHEMA, &db.schema)
            .env("OTERYN_COLLECTION_TEST_STATUS", expected.as_str())
            .env("OTERYN_COLLECTION_TEST_COOKIE", &cookie)
            .env("OTERYN_COLLECTION_TEST_CSRF", &csrf)
            .env("OTERYN_COLLECTION_TEST_STAFF_COOKIE", &staff_cookie)
            .env("OTERYN_COLLECTION_TEST_STAFF_CSRF", &staff_csrf)
            .env("OTERYN_COLLECTION_TEST_DECK", deck.to_string())
            .env("OTERYN_COLLECTION_ENABLED", collection.to_string())
            .env("OTERYN_COLLECTION_JOURNAL_READ_ENABLED", "true")
            .env("OTERYN_COLLECTION_PVP_ENABLED", "true")
            .env("OTERYN_COLLECTION_SETS_ENABLED", "false")
            .env(oteryn_playerdata::journal::PROGRESS_SOURCE, SOURCE)
            .env(oteryn_playerdata::journal::ITEMS_SOURCE, "synthetic:items")
            .env("OTERYN_ENV", "testing")
            .env("PORTAL_STAGING_SAMPLE_DATA", "true")
            .env("OTERYN_PUBLIC_ORIGIN", ORIGIN)
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env_remove("OTERYN_WORLD_ENABLED")
            .env_remove("PORTAL_WORLD_ENABLED");
        if let Some(value) = primary {
            child.env("OTERYN_WORLD_ENABLED", value);
        }
        if let Some(value) = legacy {
            child.env("PORTAL_WORLD_ENABLED", value);
        }
        let result = child.output().unwrap();
        if !result.status.success() || !String::from_utf8_lossy(&result.stdout).contains("1 passed")
        {
            db.close().await;
            return Err(format!(
                "configured Collection with collection={collection}, primary={primary:?}, legacy={legacy:?}\n{}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr),
            ).into());
        }
    }
    db.close().await;
    Ok(())
}

async fn check_collection_routes(schema: &str) {
    let options = std::env::var("PORTAL_TEST_DATABASE_URL")
        .unwrap()
        .parse::<PgConnectOptions>()
        .unwrap()
        .options([("search_path", schema)]);
    let pool = PgPoolOptions::new().connect_with(options).await.unwrap();
    let expected: StatusCode = std::env::var("OTERYN_COLLECTION_TEST_STATUS")
        .unwrap()
        .parse()
        .unwrap();
    let collection = expected != StatusCode::NOT_FOUND;
    let world = expected == StatusCode::OK;
    let cookie = std::env::var("OTERYN_COLLECTION_TEST_COOKIE").unwrap();
    let csrf = std::env::var("OTERYN_COLLECTION_TEST_CSRF").unwrap();
    let staff_cookie = std::env::var("OTERYN_COLLECTION_TEST_STAFF_COOKIE").unwrap();
    let staff_csrf = std::env::var("OTERYN_COLLECTION_TEST_STAFF_CSRF").unwrap();
    let deck: Uuid = std::env::var("OTERYN_COLLECTION_TEST_DECK")
        .unwrap()
        .parse()
        .unwrap();
    let (account, character): (Uuid, Uuid) =
        sqlx::query_as("SELECT account_id,character_id FROM account_characters")
            .fetch_one(&pool)
            .await
            .unwrap();
    let (card, sprite): (Uuid, Vec<u8>) = sqlx::query_as("SELECT id,sprite FROM collection_cards")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut battle: Option<Uuid> = sqlx::query_scalar("SELECT id FROM collection_battles")
        .fetch_optional(&pool)
        .await
        .unwrap();

    let app = crate::with_browser_deadlines(
        configured_router(pool.clone())
            .merge(crate::collection_pvp::http::configured_router(pool.clone())),
    );
    let mut nav = oteryn_ui::Registry::default();
    crate::navigation::register(&mut nav);
    for (lang, label, publication) in [("pl", "Lis", "Opublikowane"), ("en", "Fox", "Published")] {
        let root = format!("/{lang}/collection");
        let detail = format!("{root}/{character}");
        let image = format!("{detail}/cards/{card}/image");
        let save = format!("{detail}/decks");
        let start = format!("{root}/decks/{deck}/battle");
        let data = format!("name=Foxes&first={card}&id={deck}");

        let landing = html(get(&app, &root, &cookie, expected).await).await;
        assert_eq!(landing.contains(&format!("<li>{label}</li>")), world);
        assert_eq!(landing.contains(&format!("href=\"{detail}\"")), world);
        assert!(!landing.contains("id=\"operator-status\""));
        let chrome = nav.chrome(
            lang,
            "/",
            oteryn_ui::Account::SignedIn {
                csrf: csrf.clone(),
                passkeys_eligible: false,
            },
        );
        assert_eq!(
            chrome.entries.iter().any(|entry| entry.url == root),
            collection
        );
        let pvp = get(&app, &format!("{root}-pvp"), &cookie, StatusCode::OK).await;
        assert_eq!(
            html(pvp).await.contains(&format!("href=\"{root}\"")),
            collection
        );

        let anonymous_status = if collection {
            StatusCode::SEE_OTHER
        } else {
            expected
        };
        let anonymous = get(&app, &root, "", anonymous_status).await;
        if collection {
            assert_eq!(
                anonymous.headers()[header::LOCATION],
                format!("/{lang}/login")
            );
        }
        if world {
            let staff = html(get(&app, &root, &staff_cookie, StatusCode::OK).await).await;
            assert!(staff.contains("id=\"operator-status\""));
            assert!(staff.contains(&format!("<dd>{publication}</dd>")));
            get(&app, &image, &staff_cookie, StatusCode::FORBIDDEN).await;
            post(
                &app,
                &save,
                &staff_cookie,
                &format!("{data}&_csrf={staff_csrf}"),
                StatusCode::FORBIDDEN,
            )
            .await;
            post(&app, &save, &cookie, &data, StatusCode::FORBIDDEN).await;
            post(
                &app,
                &save,
                &cookie,
                &format!("name=Foxes&first=bad&_csrf={csrf}"),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
        }

        let detail_status = if collection { StatusCode::OK } else { expected };
        let page = html(get(&app, &detail, &cookie, detail_status).await).await;
        assert_eq!(page.contains(&format!("<h3>{label}</h3>")), world);
        assert_eq!(page.contains(&format!("src=\"{image}\"")), world);
        assert_eq!(page.contains(&format!("action=\"{save}\"")), world);
        assert_eq!(
            page.contains(&format!("action=\"{start}\"")),
            world && battle.is_some()
        );
        if let Some(id) = battle {
            assert_eq!(
                page.contains(&format!("href=\"{root}/battles/{id}\"")),
                world
            );
        }
        let response = get(&app, &image, &cookie, expected).await;
        if world {
            assert_eq!(response.headers()[header::CONTENT_TYPE], "image/webp");
            assert_eq!(
                to_bytes(response.into_body(), 4096).await.unwrap().as_ref(),
                sprite
            );
        }

        let write_status = if world {
            StatusCode::SEE_OTHER
        } else {
            expected
        };
        post(
            &app,
            &save,
            &cookie,
            &format!("{data}&_csrf={csrf}"),
            write_status,
        )
        .await;
        let start_status = if world && battle.is_some() {
            StatusCode::CONFLICT
        } else {
            write_status
        };
        let started = post(
            &app,
            &start,
            &cookie,
            &format!("_csrf={csrf}"),
            start_status,
        )
        .await;
        if start_status == StatusCode::SEE_OTHER {
            let location = started.headers()[header::LOCATION].to_str().unwrap();
            battle = Some(location.rsplit('/').next().unwrap().parse().unwrap());
        }

        let page_path = format!("{root}/battles/{}", battle.unwrap());
        let page = get(&app, &page_path, &cookie, expected).await;
        let turn = "expected=0&action=strike";
        if world {
            assert!(
                html(page)
                    .await
                    .contains(&format!("action=\"{page_path}\""))
            );
            post(&app, &page_path, &cookie, turn, StatusCode::FORBIDDEN).await;
            post(
                &app,
                &page_path,
                &staff_cookie,
                &format!("{turn}&_csrf={staff_csrf}"),
                StatusCode::FORBIDDEN,
            )
            .await;
        }
        post(
            &app,
            &page_path,
            &cookie,
            &format!("{turn}&_csrf={csrf}"),
            write_status,
        )
        .await;
        if !collection {
            for path in [
                format!("{page_path}/forfeit"),
                format!("{root}/decks/{deck}/delete"),
            ] {
                post(
                    &app,
                    &path,
                    &cookie,
                    &format!("_csrf={csrf}"),
                    StatusCode::NOT_FOUND,
                )
                .await;
            }
        }
    }

    let decks: Vec<(Uuid, Uuid, Uuid, String, Vec<Uuid>)> =
        sqlx::query_as("SELECT id,account_id,character_id,name,cards FROM collection_decks")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        decks,
        [(deck, account, character, "Foxes".into(), vec![card])]
    );
    let battles: Vec<(Uuid, Uuid, Uuid, sqlx::types::Json<Battle>)> =
        sqlx::query_as("SELECT id,account_id,deck_id,state FROM collection_battles")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(battles.len(), 1);
    assert_eq!(
        (battles[0].0, battles[0].1, battles[0].2),
        (battle.unwrap(), account, deck)
    );
    assert_eq!(battles[0].3.turn, 1);
}

async fn get(app: &Router, path: &str, cookie: &str, expected: StatusCode) -> Response {
    let request = Request::get(path)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected, "GET {path}");
    response
}

async fn post(
    app: &Router,
    path: &str,
    cookie: &str,
    body: &str,
    expected: StatusCode,
) -> Response {
    let request = Request::post(path)
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected, "POST {path}");
    response
}

async fn html(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}
