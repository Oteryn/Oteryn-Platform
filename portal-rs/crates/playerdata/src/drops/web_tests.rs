use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const AUTHORITY: &str = "game.test";
const SAN: &str = "sessions.oteryn.internal";
const GENERATION: &str = "019a5000-0000-7000-8000-000000000001";
type TestResult = Result<(), Box<dyn std::error::Error>>;

fn panel(pool: PgPool, read: bool, prices: impl Pricing + 'static) -> Router {
    mount(
        Journal {
            pool,
            source: AUTHORITY.into(),
        },
        None,
        Flags { read, party: false },
        Arc::new(prices),
    )
}

#[tokio::test]
async fn drops_panel_is_default_off() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://localhost:1/unreachable")?;
    let request =
        Request::get(format!("/en/account/hunts/journal/{}", Uuid::now_v7())).body(Body::empty())?;
    let response = panel(pool, false, Unpriced).oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    Ok(())
}

struct Prices;
impl Pricing for Prices {
    fn quote(&self, item: &str, _: Uuid) -> Option<super::super::Quote> {
        (item == "item:ruby").then(|| super::super::Quote {
            unit_gold: 13,
            provenance: "fixture:prices-v1".into(),
        })
    }
}

async fn exec(pool: &PgPool, sql: &'static str, params: &[&str]) -> Result<(), sqlx::Error> {
    let mut query = sqlx::query(sql);
    for param in params {
        query = query.bind(param);
    }
    query.execute(pool).await?;
    Ok(())
}

async fn publish(app: &Router, body: String) -> TestResult {
    let mut request = Request::post(crate::sessions::RECORDS)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, body.len())
        .body(Body::from(body))?;
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
            SAN,
        )?));
    assert_eq!(app.clone().oneshot(request).await?.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn drops_panel_reads_only_qualified_owner_history() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("PostgreSQL drops panel test skipped: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("drops_panel_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await?;
    exec(
        &pool,
        "SELECT set_config('search_path',$1,false)",
        &[&schema],
    )
    .await?;
    oteryn_db::migrate(&pool).await?;
    let result = exercise_panel(&pool).await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await?;
    pool.close().await;
    result
}

async fn exercise_panel(pool: &PgPool) -> TestResult {
    let owner = Uuid::now_v7().to_string();
    let buyer = Uuid::now_v7().to_string();
    let character = Uuid::now_v7().to_string();
    let world = Uuid::now_v7().to_string();
    for (account, token) in [(&owner, "a".repeat(64)), (&buyer, "b".repeat(64))] {
        exec(pool, "INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1::uuid,$1||'@example.test','x','active','en')", &[account]).await?;
        exec(pool, "INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1::uuid,'test','1','12',0,decode(repeat('00',32),'hex'))", &[account]).await?;
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2::uuid,$3,'test',now()+interval '1 hour',now()+interval '1 hour')")
            .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind("c".repeat(64))
            .execute(pool).await?;
    }
    exec(pool, "INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1::uuid,$2::uuid,$3::uuid,'Hero','AVAILABLE')", &[&owner, &character, &world]).await?;
    exec(pool, "INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at) VALUES($1::uuid,$2::uuid,$3::uuid,1,1,1,1,3,now()-interval '1 hour')", &[&character, &owner, &world]).await?;
    exec(pool, "INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted,recovery_generation) VALUES('game.test',$1::uuid,$2::uuid,true,3)", &[&owner, GENERATION]).await?;
    exec(pool, "UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='test',complete_through=extract(epoch FROM now())::bigint,observed_at=extract(epoch FROM now())::bigint WHERE id=1", &[]).await?;
    for key in ["vocation:knight", "place:cave", "item:ruby", "rarity:rare"] {
        exec(
            pool,
            "INSERT INTO pd_g9_catalogue_keys VALUES('game.test','fixture.v1',$1)",
            &[key],
        )
        .await?;
    }
    let app = crate::sessions::router_with_party(
        pool.clone(),
        crate::sessions::Settings {
            ingest: true,
            commands: false,
            source: AUTHORITY.into(),
        },
        Arc::new(IdentityMap::new(vec![Binding {
            identity: Identity::san(SAN)?,
            group: crate::sessions::GROUP.into(),
        }])?),
        false,
    );
    let end = now().map_err(|_| Error::Unavailable)? - 5;
    let fixtures = include_str!(
        "../../../../../docs/contracts/OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md"
    );
    let record = |kind| {
        fixtures
            .lines()
            .find(|line| line.starts_with('{') && line.contains(kind))
            .ok_or(Error::Unavailable)
            .map(|line| {
                line.replace("019a5000-0000-7000-8000-000000000002", &owner)
                    .replace("019a5000-0000-7000-8000-000000000005", &character)
                    .replace("019a5000-0000-7000-8000-000000000006", &world)
                    .replace("1793836800", &(end - 60).to_string())
                    .replace("1793836830", &(end - 30).to_string())
                    .replace("1793836860", &end.to_string())
            })
    };
    let request = |app: Router, cookie: Option<char>, path: String| async move {
        let mut request = Request::get(path);
        if let Some(token) = cookie {
            request = request.header(
                header::COOKIE,
                format!(
                    "{}={}",
                    oteryn_web::session::COOKIE_NAME,
                    token.to_string().repeat(64)
                ),
            );
        }
        let response = app.oneshot(request.body(Body::empty())?).await?;
        let private = response.headers().get(header::CACHE_CONTROL).cloned();
        let (status, body) = (
            response.status(),
            to_bytes(response.into_body(), 1024 * 1024).await?,
        );
        assert_eq!(
            private.as_ref().and_then(|value| value.to_str().ok()),
            Some("private, no-store")
        );
        Ok::<_, Box<dyn std::error::Error>>((status, String::from_utf8(body.to_vec())?))
    };
    let read = |app, cookie, character| {
        request(
            app,
            cookie,
            format!("/en/account/hunts/journal/{character}"),
        )
    };
    let unpriced = panel(pool.clone(), true, Unpriced);
    let priced = panel(pool.clone(), true, Prices);
    assert_eq!(
        read(unpriced.clone(), None, character.clone()).await?.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        read(unpriced.clone(), Some('a'), Uuid::nil().to_string())
            .await?
            .0,
        StatusCode::BAD_REQUEST
    );
    let segment = record(r#""record_kind":"HUNT_SEGMENT""#)?;
    publish(&app, segment.clone()).await?;
    let (status, html) = read(unpriced.clone(), Some('a'), character.clone()).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(html, "Unavailable");

    publish(&app, record(r#""record_kind":"RARE_DROP""#)?).await?;
    let (status, html) = read(unpriced.clone(), Some('a'), character.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("item:ruby"));
    assert!(html.contains("<dt>Best experience per hour</dt><dd>6000</dd>"));
    assert!(html.contains("<dt>Longest active session in seconds</dt><dd>60</dd>"));
    assert!(html.contains("<dt>Quantity</dt><dd>1</dd>"));
    assert!(html.contains("<h3>Largest loot</h3><p>Unavailable</p>"));
    assert!(html.contains("<h3>Best profit per hour</h3><p>Unavailable</p>"));
    assert!(html.contains("/en/account/hunts/019a5000-0000-7000-8000-000000000003"));
    let (status, html) = read(priced, Some('a'), character.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<p>13</p>"));
    assert!(html.contains("<p>780</p>"));
    assert!(html.replace("<wbr>", "").contains("fixture:prices-v1"));
    assert!(!html.contains("<p>26</p>"));
    assert_eq!(
        read(unpriced.clone(), Some('b'), character.clone())
            .await?
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let empty_segment = segment
        .replace(r#""source_revision":"1""#, r#""source_revision":"3""#)
        .replace(
            "019a5000-0000-7000-8000-000000000003",
            &Uuid::now_v7().to_string(),
        )
        .replace(
            "019a5000-0000-7000-8000-000000000004",
            &Uuid::now_v7().to_string(),
        )
        .replace(r#""rare_drop_count":1"#, r#""rare_drop_count":0"#);
    publish(&app, empty_segment).await?;
    let session = "019a5000-0000-7000-8000-000000000003";
    let comparison = sqlx::query_scalar::<_, Uuid>(
        "SELECT session_id FROM pd_g9_records WHERE source_revision=3",
    )
    .fetch_one(pool)
    .await?;
    for lang in ["en", "pl"] {
        let list = format!("/{lang}/account/hunts");
        let detail = format!("{list}/{session}");
        let compare = format!("{list}/compare?ids={session},{comparison}");
        let link = format!("{detail}/share");
        for path in [
            list,
            detail.clone(),
            compare,
            format!("/{lang}/account/hunts/journal/{character}"),
        ] {
            let (status, html) = request(unpriced.clone(), Some('a'), path.clone()).await?;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(
                html.contains(session) || html.contains("item:ruby"),
                "{path}"
            );
            assert_eq!(
                request(panel(pool.clone(), false, Unpriced), Some('a'), path)
                    .await?
                    .0,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        let response = unpriced
            .clone()
            .oneshot(
                Request::get(&link)
                    .header(
                        header::COOKIE,
                        format!("{}={}", oteryn_web::session::COOKIE_NAME, "a".repeat(64)),
                    )
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], detail);
        assert_ne!(
            request(unpriced.clone(), Some('b'), link).await?.0,
            StatusCode::SEE_OTHER
        );
    }
    exec(
        pool,
        "UPDATE pd_g9_records SET expires_at=0 WHERE source_revision<=2",
        &[],
    )
    .await?;
    let (status, html) = read(unpriced.clone(), Some('a'), character.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("No confirmed drops"));
    assert!(!html.contains("item:ruby"));

    let operation = Uuid::now_v7().to_string();
    let receipt = serde_json::json!({
        "contract_version": 1, "operation": "CharacterCommandReceiptV1", "source_authority": "test",
        "command": "TransferCharacterOwnership", "operation_id": operation, "outcome": "COMMITTED",
        "result_code": "CHAR_CMD_OK", "character_id": character, "from_account_id": owner,
        "to_account_id": buyer, "character_revision": "2", "projection_epoch": "1",
        "from_projection_revision": "12", "to_projection_revision": "12",
        "recovery_generation": "3", "decided_at": (end + 1).to_string()
    });
    exec(pool, "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json,receipt_json,state) VALUES($1::uuid,$1::uuid,$1,'TransferCharacterOwnership',$2::uuid,$3::uuid,json_build_object('character_id',$4)::text,'',$5,'TERMINAL')", &[&operation, &owner, &buyer, &character, &receipt.to_string()]).await?;
    exec(
        pool,
        "UPDATE account_characters SET account_id=$2::uuid WHERE character_id=$1::uuid",
        &[&character, &buyer],
    )
    .await?;
    let (status, html) = read(unpriced, Some('a'), character).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!html.contains("6000"));
    Ok(())
}
