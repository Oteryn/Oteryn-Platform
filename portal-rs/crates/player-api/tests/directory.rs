use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use oteryn_characters::overview::Accounts;
use oteryn_gameauth::{
    devices::PlatformAuthority,
    oauth::{Client, Config},
};
use serde_json::Value;
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{process::Command, sync::Arc};
use tower::ServiceExt;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const PATH: &str = "/v1/client/directory";
const WORLD: &str = "019a5f4a-3000-7000-8000-000000000004";
const AUTHORITY: &str = "oteryn:character-authority:primary";
const ACCESS: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const ANONYMOUS: &str = include_str!(
    "../../../../docs/contracts/fixtures/client-directory-v1/directory-anonymous.json"
);
const OWNER: &str =
    include_str!("../../../../docs/contracts/fixtures/client-directory-v1/directory-owner.json");
/// Verbatim Game vectors pinned in `fixtures/game-client-directory-v1/SOURCE.md`.
const GAME_ANONYMOUS: &str =
    include_str!("fixtures/game-client-directory-v1/directory-anonymous.json");
const GAME_OWNER: &str = include_str!("fixtures/game-client-directory-v1/directory-owner.json");

#[test]
fn client_directory_fixture_pinned_to_game() -> TestResult {
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let platform = tests.join("../../../../docs/contracts/fixtures/client-directory-v1");
    let game = tests.join("fixtures/game-client-directory-v1");
    let manifest = json(&std::fs::read(platform.join("manifest.json"))?)?;
    for file in [
        "directory-anonymous.json",
        "directory-owner.json",
        "directory-rejected-route-key.json",
        "directory-unknown-pvp-type.json",
    ] {
        let pinned = std::fs::read(game.join(file))?;
        // The vectors the route test compares the response with are the Game bytes.
        assert_eq!(std::fs::read(platform.join(file))?, pinned, "{file}");
        let entry = manifest["files"]
            .as_array()
            .and_then(|files| files.iter().find(|entry| entry["file"] == file))
            .ok_or("missing manifest file entry")?;
        assert_eq!(entry["bytes"], pinned.len(), "{file}");
    }
    assert_eq!(ANONYMOUS, GAME_ANONYMOUS);
    assert_eq!(OWNER, GAME_OWNER);
    Ok(())
}

#[test]
fn directory_uses_native_factory() -> TestResult {
    const CHILD: &str = "TEST_NATIVE_DIRECTORY_CHILD";
    if let Ok(scenario) = std::env::var(CHILD) {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(check_factory(scenario == "enabled"));
    }

    // Configure the real factory in a separate process without changing shared test state.
    for (scenario, flag, environment) in [
        ("enabled", Some("true"), "testing"),
        ("default", None, "testing"),
        ("production", Some("true"), "production"),
    ] {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--exact", "directory_uses_native_factory", "--nocapture"])
            .env(CHILD, scenario)
            .env("OTERYN_ENV", environment)
            .env("OTERYN_LCFA_ENABLED", "true")
            .env("OTERYN_LCFA_SOURCE_AUTHORITY", AUTHORITY)
            .env_remove("PORTAL_GAME_TICKETS_ENABLED");
        if let Some(flag) = flag {
            command.env("PORTAL_GAME_TICKETS_ENABLED", flag);
        }
        assert!(
            command.status()?.success(),
            "native factory scenario {scenario}"
        );
    }
    Ok(())
}

async fn check_factory(enabled: bool) -> TestResult {
    let client = Uuid::now_v7();
    let authority = Arc::new(PlatformAuthority {
        oauth: Config {
            enabled: true,
            game_ticket_enabled: true,
            clients: vec![Client {
                client_id: client.to_string(),
                redirect_uris: vec!["http://127.0.0.1/callback".into()],
            }],
        },
        projection_authority: AUTHORITY.into(),
    });
    if !enabled {
        let pool = PgPoolOptions::new().connect_lazy("postgresql://localhost/unused")?;
        let app =
            oteryn_player_api::configured_router(pool.clone(), authority, Arc::new(Accounts(pool)));
        assert_eq!(call(&app, None, StatusCode::NOT_FOUND).await?, b"");
        return Ok(());
    }

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let admin = PgPool::connect(&url).await?;
    let schema = format!("directory_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |db, _| {
            let path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(db)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::MIGRATOR.run_to(20261201160000, &pool).await?;
    let legacy_world = Uuid::now_v7();
    let legacy_name = "é".repeat(49);
    sqlx::query("INSERT INTO world_status(id,name) VALUES($1,$2)")
        .bind(legacy_world)
        .bind(&legacy_name)
        .execute(&pool)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let app = oteryn_player_api::configured_router(
        pool.clone(),
        authority,
        Arc::new(Accounts(pool.clone())),
    );
    let snapshot = json(&call(&app, None, StatusCode::OK).await?)?;
    assert_eq!(snapshot["worlds"][0]["id"], legacy_world.to_string());
    assert_eq!(
        snapshot["worlds"][0]["name"],
        format!("World {legacy_world}")
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT name FROM world_status WHERE id=$1")
            .bind(legacy_world)
            .fetch_one(&pool)
            .await?,
        legacy_name
    );
    for name in ["é".repeat(49), "Inner\u{0085}Control".into()] {
        assert!(
            sqlx::query("UPDATE world_status SET name=$2 WHERE id=$1")
                .bind(legacy_world)
                .bind(name)
                .execute(&pool)
                .await
                .is_err()
        );
    }
    sqlx::query("UPDATE world_status SET name=$2 WHERE id=$1")
        .bind(legacy_world)
        .bind("é".repeat(48))
        .execute(&pool)
        .await?;
    let repaired = json(&call(&app, None, StatusCode::OK).await?)?;
    assert_eq!(repaired["worlds"][0]["name"], "é".repeat(48));
    assert!(repaired["epoch"].as_u64() > snapshot["epoch"].as_u64());
    sqlx::query("DELETE FROM world_status WHERE id=$1")
        .bind(legacy_world)
        .execute(&pool)
        .await?;
    assert_eq!(
        json(&call(&app, None, StatusCode::OK).await?)?["worlds"],
        serde_json::json!([])
    );
    public_vectors(&app, &pool).await?;
    fixtures(&app, &pool, client).await?;
    limits(&app, &pool).await?;
    unavailable_vector(&app, &pool).await?;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}

async fn request(
    app: &Router,
    path: &str,
    bearer: Option<&str>,
    body: Body,
) -> TestResultWith<Response> {
    let mut request = Request::builder()
        .uri(path)
        .header(header::COOKIE, "session=unused");
    if let Some(token) = bearer {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app.clone().oneshot(request.body(body)?).await?;
    Ok(response)
}

fn private_headers(response: &Response) {
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store, private"),
        "status {}",
        response.status()
    );
    assert_eq!(response.headers()[header::PRAGMA], "no-cache");
    assert_eq!(response.headers()[header::VARY], "Authorization");
}

type TestResultWith<T> = Result<T, Box<dyn std::error::Error>>;

async fn call(app: &Router, bearer: Option<&str>, status: StatusCode) -> TestResultWith<Vec<u8>> {
    let response = request(app, PATH, bearer, Body::empty()).await?;
    assert_eq!(response.status(), status);
    private_headers(&response);
    if status == StatusCode::OK {
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    }
    Ok(to_bytes(response.into_body(), 1_048_576).await?.to_vec())
}

fn json(body: &[u8]) -> TestResultWith<Value> {
    Ok(serde_json::from_slice(body)?)
}

fn fixture(body: &[u8], expected: &str) -> TestResultWith<u64> {
    let epoch = json(body)?["epoch"].as_u64().ok_or("missing epoch")?;
    let expected = expected
        .trim()
        .replacen("\"epoch\":7", &format!("\"epoch\":{epoch}"), 1);
    // Exact bytes also reject every unlisted key, including private route fields.
    assert_eq!(body, expected.as_bytes());
    Ok(epoch)
}

async fn public_vectors(app: &Router, pool: &PgPool) -> TestResult {
    assert_router_vector(app, pool, "directory-empty", StatusCode::OK).await?;
    let mut tx = pool.begin().await?;
    // The Game consumer's three-channel vector uses epoch 7. The Registry
    // triggers advance the seeded revision once for this transaction.
    sqlx::raw_sql(
        "UPDATE client_directory_epoch SET revision=6 WHERE id=1;
         INSERT INTO world_status(id,name) VALUES ('019a5f4a-3000-7000-8000-000000000004','Aurora');
         INSERT INTO game_channels(world_id,channel_id,directory_name,directory_pvp_type,directory_region)
         VALUES
           ('019a5f4a-3000-7000-8000-000000000004','019a5f4a-3000-7000-8000-000000000005','Antica','OPTIONAL_PVP','eu-central'),
           ('019a5f4a-3000-7000-8000-000000000004','019a5f4a-3000-7000-8000-000000000006','Obscura','OPEN_PVP','eu-central'),
           ('019a5f4a-3000-7000-8000-000000000004','019a5f4a-3000-7000-8000-000000000007','Pythera','OPTIONAL_PVP','eu-central')",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    assert_router_vector(app, pool, "directory-three-channels", StatusCode::OK).await?;
    sqlx::raw_sql("DELETE FROM game_channels; DELETE FROM world_status")
        .execute(pool)
        .await?;
    Ok(())
}

async fn unavailable_vector(app: &Router, pool: &PgPool) -> TestResult {
    // Removing the required singleton makes the Registry's read fail.
    sqlx::query("DELETE FROM client_directory_epoch WHERE id=1")
        .execute(pool)
        .await?;
    let response = request(app, "/v1/client/directory?unknown=1", None, Body::empty()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    private_headers(&response);
    assert_router_vector(
        app,
        pool,
        "directory-unavailable",
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await
}

async fn assert_router_vector(
    app: &Router,
    pool: &PgPool,
    case: &str,
    status: StatusCode,
) -> TestResult {
    let response = request(app, PATH, None, Body::empty()).await?;
    assert_eq!(response.status(), status);
    private_headers(&response);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    assert!(!response.headers().contains_key(header::ETAG));
    if status == StatusCode::SERVICE_UNAVAILABLE {
        assert_eq!(response.headers()[header::RETRY_AFTER], "60");
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../docs/contracts/fixtures/client-directory-v1");
    let file = format!("{case}.json");
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, 1_048_576).await?;
    assert_eq!(body.as_ref(), std::fs::read(root.join(&file))?);

    let manifest = json(&std::fs::read(root.join("manifest.json"))?)?;
    let entry = manifest["files"]
        .as_array()
        .and_then(|files| files.iter().find(|entry| entry["file"] == file))
        .ok_or("missing manifest file entry")?;
    let checksum: String = sqlx::query_scalar("SELECT encode(sha256($1::bytea),'hex')")
        .bind(body.as_ref())
        .fetch_one(pool)
        .await?;
    assert_eq!(entry["bytes"], body.len());
    assert_eq!(entry["sha256"], checksum);
    let exchange = manifest["cases"]
        .as_array()
        .and_then(|cases| cases.iter().find(|entry| entry["case"] == case))
        .ok_or("missing manifest case")?;
    assert_eq!(exchange["status"], parts.status.as_u16());
    assert_eq!(exchange["response"], file);
    for (name, value) in exchange["response_headers"]
        .as_object()
        .ok_or("missing manifest response headers")?
    {
        assert_eq!(parts.headers[name.as_str()].to_str()?, value);
    }
    Ok(())
}

async fn fixtures(app: &Router, pool: &PgPool, client: Uuid) -> TestResult {
    sqlx::raw_sql(
        "INSERT INTO world_status(id,name) VALUES ('019a5f4a-3000-7000-8000-000000000004','Aurora');
         INSERT INTO game_channels(world_id,channel_id,native_route_host,native_route_port,
             native_route_tls_server_name,native_route_version,native_route_revision,
             directory_name,directory_pvp_type,directory_region) VALUES
             ('019a5f4a-3000-7000-8000-000000000004','019a5f4a-4000-7000-8000-000000000001',
              'game.example.test',7172,'game.example.test',1,'test-route','Main','OPTIONAL_PVP','eu-central'),
             ('019a5f4a-3000-7000-8000-000000000004','019a5f4a-4000-7000-8000-000000000002',
              NULL,NULL,NULL,NULL,NULL,'Arena','OPEN_PVP','eu-central'),
             ('019a5f4a-3000-7000-8000-000000000004','019a5f4a-4000-7000-8000-000000000003',
              NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
         UPDATE account_character_feed SET highest_epoch='1', watermark_epoch='1',
             source_authority='oteryn:character-authority:primary',
             complete_through=extract(epoch FROM now())::bigint, observed_at=extract(epoch FROM now())::bigint"
    ).execute(pool).await?;
    let public = call(app, None, StatusCode::OK).await?;
    let public_epoch = fixture(&public, ANONYMOUS)?;
    assert_eq!(fixture(&public, GAME_ANONYMOUS)?, public_epoch);

    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,email_verified_at,status,locale)
         VALUES ('directory@example.test','test-only',now(),'active','en') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let verified: String =
        sqlx::query_scalar("SELECT email_verified_at::text FROM accounts WHERE id=$1")
            .bind(owner)
            .fetch_one(pool)
            .await?;
    let stamp = serde_json::to_string(&("test-only", "directory@example.test", verified))?;
    sqlx::query("INSERT INTO oauth_native_clients(client_id,enabled,first_party,public_client,native_ticket) VALUES ($1,true,true,true,true)")
        .bind(client).execute(pool).await?;
    let family: Uuid = sqlx::query_scalar(
        "INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash,game_generation,native_generation)
         SELECT uuidv7(),id,$2,sha256(convert_to($3,'UTF8')),game_auth_generation,native_security_generation
         FROM accounts WHERE id=$1 RETURNING id",
    ).bind(owner).bind(client.to_string()).bind(stamp).fetch_one(pool).await?;
    sqlx::query(
        "INSERT INTO oauth_tokens(id,family_id,access_hash,refresh_hash)
         VALUES (uuidv7(),$1,sha256(convert_to($2,'UTF8')),sha256('directory-refresh'))",
    )
    .bind(family)
    .bind(ACCESS)
    .execute(pool)
    .await?;

    let empty = call(app, Some(ACCESS), StatusCode::OK).await?;
    assert_eq!(fixture(&empty, ANONYMOUS)?, public_epoch);
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
                 SELECT id,$2,'1','1',0,sha256('directory-roster') FROM accounts WHERE id=$1")
        .bind(owner).bind(AUTHORITY).execute(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES
          ($1,'019a5f4a-5000-7000-8000-000000000001',$2::text::uuid,'Aldric','AVAILABLE'),
          ($1,'019a5f4a-5000-7000-8000-000000000002',$2::text::uuid,'Brenna','UNAVAILABLE'),
          (uuidv7(),'019a5f4a-5000-7000-8000-000000000003',$2::text::uuid,'Other account','AVAILABLE')",
    ).bind(owner).bind(WORLD).execute(&mut *tx).await?;
    tx.commit().await?;
    let owned = call(app, Some(ACCESS), StatusCode::OK).await?;
    let owner_epoch = fixture(&owned, OWNER)?;
    assert_eq!(fixture(&owned, GAME_OWNER)?, owner_epoch);
    assert!(owner_epoch > public_epoch);
    sqlx::raw_sql(
        "UPDATE account_character_snapshots SET projection_revision='2',content_digest=sha256('changed-roster');
         UPDATE account_characters SET name='Renamed' WHERE name='Aldric'",
    ).execute(pool).await?;
    let renamed = json(&call(app, Some(ACCESS), StatusCode::OK).await?)?;
    assert!(renamed["epoch"].as_u64().ok_or("missing owner epoch")? > owner_epoch);
    assert_eq!(renamed["worlds"][0]["characters"][0]["name"], "Renamed");
    sqlx::query(
        "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,
             target_account_id,binding_json,intent_json,receipt_json,state)
         SELECT uuidv7(),uuidv7(),'sale','TransferCharacterOwnership',account_id,uuidv7(),
             jsonb_build_object('character_id',character_id)::text,'{}',
             jsonb_build_object('character_id',character_id,'outcome','COMMITTED',
                 'from_account_id',account_id,'projection_epoch',1,'character_revision',3,'to_projection_revision',1)::text,
             'TERMINAL'
         FROM account_characters WHERE account_id=$1 AND name='Renamed'",
    )
    .bind(owner)
    .execute(pool)
    .await?;
    call(app, Some(ACCESS), StatusCode::SERVICE_UNAVAILABLE).await?;
    sqlx::raw_sql(
        "DELETE FROM account_characters WHERE name='Renamed';
         UPDATE account_character_snapshots SET projection_revision='3',content_digest=sha256('sold');",
    )
    .execute(pool)
    .await?;
    let sold = json(&call(app, Some(ACCESS), StatusCode::OK).await?)?;
    assert!(sold["epoch"].as_u64() > renamed["epoch"].as_u64());
    assert_eq!(
        sold["worlds"][0]["characters"],
        serde_json::json!([{"id":"019a5f4a-5000-7000-8000-000000000002","name":"Brenna"}])
    );
    assert_eq!(
        fixture(&call(app, None, StatusCode::OK).await?, ANONYMOUS)?,
        public_epoch
    );

    sqlx::query("UPDATE game_channels SET native_route_host='new.example.test' WHERE native_route_host IS NOT NULL")
        .execute(pool).await?;
    assert_eq!(
        fixture(&call(app, None, StatusCode::OK).await?, ANONYMOUS)?,
        public_epoch
    );
    sqlx::query("UPDATE game_channels SET directory_region='eu-west' WHERE directory_name='Main'")
        .execute(pool)
        .await?;
    let body = json(&call(app, None, StatusCode::OK).await?)?;
    assert!(body["epoch"].as_u64().ok_or("missing changed epoch")? > public_epoch);
    assert_eq!(body["worlds"][0]["channels"][0]["region"], "eu-west");
    assert_eq!(body, json(&call(app, None, StatusCode::OK).await?)?);

    let unauthenticated = br#"{"error":"unauthenticated"}"#;
    assert_eq!(
        call(app, Some("unknown"), StatusCode::UNAUTHORIZED).await?,
        unauthenticated
    );
    for mutation in [
        "UPDATE oauth_tokens SET access_expires_at=now()-interval '1 second'",
        "UPDATE oauth_token_families SET revoked_at=now()",
        "UPDATE oauth_token_families SET scope='account:read'",
    ] {
        sqlx::raw_sql(
            "UPDATE oauth_tokens SET access_expires_at=now()+interval '5 minutes';
                       UPDATE oauth_token_families SET revoked_at=NULL,scope='game:ticket'",
        )
        .execute(pool)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(mutation))
            .execute(pool)
            .await?;
        assert_eq!(
            call(app, Some(ACCESS), StatusCode::UNAUTHORIZED).await?,
            unauthenticated
        );
    }
    sqlx::query("UPDATE oauth_token_families SET scope='game:ticket'")
        .execute(pool)
        .await?;
    sqlx::query("UPDATE account_character_feed SET complete_through=0")
        .execute(pool)
        .await?;
    assert_eq!(
        call(app, Some(ACCESS), StatusCode::SERVICE_UNAVAILABLE).await?,
        b""
    );

    for (path, body, status) in [
        (
            "/v1/client/directory?owner=other",
            Body::empty(),
            StatusCode::BAD_REQUEST,
        ),
        (PATH, Body::from("x"), StatusCode::BAD_REQUEST),
        (
            PATH,
            Body::from("x".repeat(2049)),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let response = request(app, path, None, body).await?;
        assert_eq!(response.status(), status);
        private_headers(&response);
    }
    Ok(())
}

async fn limits(app: &Router, pool: &PgPool) -> TestResult {
    let mut invalid = pool.begin().await?;
    assert!(
        sqlx::query(
            "UPDATE game_channels SET directory_name=repeat('é',49) WHERE directory_name='Main'"
        )
        .execute(&mut *invalid)
        .await
        .is_err()
    );
    invalid.rollback().await?;
    sqlx::query(
        "INSERT INTO game_channels(world_id,channel_id,directory_name,directory_pvp_type,directory_region)
         SELECT $1::text::uuid, uuidv7(),'Test','OPEN_PVP','Test' FROM generate_series(1,127)",
    ).bind(WORLD).execute(pool).await?;
    assert_eq!(call(app, None, StatusCode::SERVICE_UNAVAILABLE).await?, b"");
    sqlx::raw_sql(
        "DELETE FROM game_channels WHERE directory_name='Test';
         INSERT INTO world_status(id,name) SELECT uuidv7(),'Additional world' FROM generate_series(1,64);
         INSERT INTO game_channels(world_id,channel_id,directory_name,directory_pvp_type,directory_region)
         SELECT id,uuidv7(),repeat('c',96),'OPEN_PVP',repeat('r',32)
         FROM world_status CROSS JOIN generate_series(1,128) WHERE name='Additional world'",
    ).execute(pool).await?;
    assert_eq!(call(app, None, StatusCode::SERVICE_UNAVAILABLE).await?, b"");
    sqlx::raw_sql(
        "DELETE FROM game_channels WHERE directory_name=repeat('c',96);
         INSERT INTO world_status(id,name) SELECT uuidv7(),'Overflow world' FROM generate_series(1,192)",
    ).execute(pool).await?;
    assert_eq!(call(app, None, StatusCode::SERVICE_UNAVAILABLE).await?, b"");
    Ok(())
}
