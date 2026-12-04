#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use oteryn_gameauth::admission::route_revision;
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const WORLD: &str = "019a0000-0000-7000-8000-00000000e001";
const CHANNEL: &str = "019a0000-0000-7000-8000-00000000c001";

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
    actor: Uuid,
}
impl Database {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        let schema = format!("game_route_{}", Uuid::now_v7().simple());
        // Schema identifiers contain only a fixed prefix and generated UUID hex.
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let search_path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |connection, _| {
                let path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        let actor = Uuid::now_v7();
        account(&pool, actor, "active").await?;
        let role = Uuid::now_v7();
        sqlx::query("INSERT INTO roles (id,key,built_in) VALUES ($1,'world_operator',false)")
            .bind(role)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO role_permissions (role_id,permission) VALUES ($1,$2)")
            .bind(role)
            .bind(Permission::GameWorldAdmin.as_str())
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO account_roles (account_id,role_id) VALUES ($1,$2)")
            .bind(actor)
            .bind(role)
            .execute(&pool)
            .await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
            actor,
        }))
    }
    async fn count(&self, sql: &'static str) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await
    }
    async fn audits(&self) -> Result<i64, sqlx::Error> {
        self.count("SELECT count(*) FROM audit_log WHERE action='game.route.published'")
            .await
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        sqlx::query(AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        self.admin.close().await;
        Ok(())
    }
}

async fn account(pool: &PgPool, id: Uuid, status: &str) -> TestResult {
    sqlx::query("INSERT INTO accounts (id,email,password_hash,status,locale) VALUES ($1,$2,'test-only-hash',$3,'en')")
        .bind(id).bind(format!("{id}@example.invalid")).bind(status).execute(pool).await?;
    Ok(())
}

fn input() -> Value {
    json!({"worldId": WORLD, "name": "Oteryn", "region": "eu", "channelId": CHANNEL,
           "host": "game.oteryn.com", "port": 7172,
           "tlsServerName": "game.oteryn.com", "version": 1})
}

fn is_bad(result: &Result<Value, PublishError>) -> bool {
    matches!(result, Err(PublishError::Seed(SeedError::BadInput(_))))
}

#[test]
fn arguments_are_exactly_publish_actor_and_one_object() {
    let actor = Uuid::now_v7().to_string();
    let ok = parse_args(&[
        "publish".into(),
        "--actor".into(),
        actor.clone(),
        "{}".into(),
    ])
    .unwrap();
    assert_eq!(ok.0.to_string(), actor);
    for args in [
        vec![],
        vec!["publish".to_owned(), "--actor".to_owned(), actor.clone()],
        vec!["seed".into(), "--actor".into(), actor.clone(), "{}".into()],
        vec!["publish".into(), "--as".into(), actor.clone(), "{}".into()],
        vec![
            "publish".into(),
            "--actor".into(),
            "nope".into(),
            "{}".into(),
        ],
        vec![
            "publish".into(),
            "--actor".into(),
            Uuid::nil().to_string(),
            "{}".into(),
        ],
        vec![
            "publish".into(),
            "--actor".into(),
            actor.clone(),
            "{".into(),
        ],
        vec![
            "publish".into(),
            "--actor".into(),
            actor.clone(),
            "{}".into(),
            "{}".into(),
        ],
    ] {
        assert!(
            matches!(
                parse_args(&args),
                Err(PublishError::Seed(SeedError::BadInput(_)))
            ),
            "{args:?} was accepted"
        );
    }
}

#[tokio::test]
async fn publishes_once_audits_changes_and_rotates() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let first = execute(&db.pool, db.actor, &input()).await?;
    let expected = route_revision(
        1,
        Uuid::parse_str(WORLD)?,
        Uuid::parse_str(CHANNEL)?,
        "game.oteryn.com",
        7172,
        "game.oteryn.com",
    )?;
    assert_eq!(first["routeRevision"], json!(expected));
    assert_eq!(first["nativeLoginEnabled"], true);
    assert_eq!(first["worldName"], "Oteryn");
    assert_eq!(db.audits().await?, 1);
    // The world, the channel and the route the issuer selects are stored.
    let (name, location): (String, String) =
        sqlx::query_as("SELECT name, location FROM world_status WHERE id=$1")
            .bind(Uuid::parse_str(WORLD)?)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!((name.as_str(), location.as_str()), ("Oteryn", "eu"));
    let stored: String = sqlx::query_scalar(
        "SELECT native_route_revision FROM game_channels WHERE native_login_enabled",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(stored, expected);
    // The audit row names the actor and the channel and carries no secret.
    let (actor, target, before, after): (Option<Uuid>, String, Value, Value) = sqlx::query_as(
        "SELECT actor, target, before, after FROM audit_log WHERE action='game.route.published'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(actor, Some(db.actor));
    assert_eq!(target, format!("game_channels:{WORLD}/{CHANNEL}"));
    assert_eq!(before["routeRevision"], Value::Null);
    assert_eq!(after["routeRevision"], json!(expected));
    // An identical rerun prints the same object and writes nothing.
    assert_eq!(execute(&db.pool, db.actor, &input()).await?, first);
    assert_eq!(db.audits().await?, 1);
    // A renamed world is a change and is audited; the route stays.
    let mut renamed = input();
    renamed["name"] = json!("Oteryn Prime");
    let out = execute(&db.pool, db.actor, &renamed).await?;
    assert_eq!(out["routeRevision"], json!(expected));
    assert_eq!(db.audits().await?, 2);
    // Same version with other values is a conflict and rolls back the world.
    let mut moved = renamed.clone();
    moved["port"] = json!(7173);
    moved["name"] = json!("Other");
    assert!(matches!(
        execute(&db.pool, db.actor, &moved).await,
        Err(PublishError::Seed(SeedError::Conflict(_)))
    ));
    assert_eq!(
        db.count("SELECT count(*) FROM world_status WHERE name='Other'")
            .await?,
        0
    );
    assert_eq!(db.audits().await?, 2);
    // A higher version rotates the record.
    moved["version"] = json!(2);
    let rotated = execute(&db.pool, db.actor, &moved).await?;
    assert!(
        rotated["routeRevision"]
            .as_str()
            .unwrap()
            .starts_with("rt.2.")
    );
    assert_eq!(db.audits().await?, 3);
    assert_eq!(db.count("SELECT count(*) FROM game_channels").await?, 1);
    db.close().await
}

#[tokio::test]
async fn refuses_actors_without_the_permission_and_bad_input() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let stranger = Uuid::now_v7();
    account(&db.pool, stranger, "active").await?;
    let closed = Uuid::now_v7();
    account(&db.pool, closed, "closed").await?;
    sqlx::query("INSERT INTO account_roles (account_id,role_id) SELECT $1,role_id FROM account_roles WHERE account_id=$2")
        .bind(closed)
        .bind(db.actor)
        .execute(&db.pool)
        .await?;
    for actor in [stranger, closed, Uuid::now_v7()] {
        assert_eq!(
            execute(&db.pool, actor, &input()).await,
            Err(PublishError::Denied)
        );
    }
    for (key, value) in [
        ("worldId", json!("not-a-uuid")),
        ("name", json!("")),
        ("name", json!("é".repeat(49))),
        ("name", json!("Control\u{0085}Name")),
        ("channelKey", json!("Invalid-Key")),
        ("channelKey", json!("-invalid")),
        ("directory", json!({"name":"Only a name"})),
        (
            "directory",
            json!({"name":"Main","pvpType":"UNKNOWN","region":"EU"}),
        ),
        (
            "directory",
            json!({"name":"Main","pvpType":"OPEN_PVP","region":"é".repeat(17)}),
        ),
        ("host", json!("bad host")),
        ("tlsServerName", json!("127.0.0.1")),
        ("port", json!(0)),
        ("version", json!(0)),
        ("nativeLoginEnabled", json!("yes")),
        ("channelId", json!(WORLD)),
        ("routeRevision", json!("rt.1.00")),
    ] {
        let mut bad_input = input();
        bad_input[key] = value;
        assert!(
            is_bad(&execute(&db.pool, db.actor, &bad_input).await),
            "{key} was accepted"
        );
    }
    assert_eq!(db.count("SELECT count(*) FROM world_status").await?, 0);
    assert_eq!(db.count("SELECT count(*) FROM game_channels").await?, 0);
    assert_eq!(db.audits().await?, 0);
    db.close().await
}

#[tokio::test]
async fn publishes_and_withdraws_channel_metadata_on_existing_route() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let first = execute(&db.pool, db.actor, &input()).await?;
    let mut decorated = input();
    decorated["channelKey"] = json!("antica");
    decorated["directory"] = json!({
        "name": "Antica", "pvpType": "OPEN_PVP", "region": "EU",
    });
    let stranger = Uuid::now_v7();
    account(&db.pool, stranger, "active").await?;
    assert_eq!(
        execute(&db.pool, stranger, &decorated).await,
        Err(PublishError::Denied)
    );

    let after = execute(&db.pool, db.actor, &decorated).await?;
    assert_eq!(after["routeRevision"], first["routeRevision"]);
    assert_eq!(after["channelKey"], "antica");
    assert_eq!(after["directory"], decorated["directory"]);
    assert_eq!(execute(&db.pool, db.actor, &input()).await?, after);
    assert_eq!(db.audits().await?, 2);
    assert_eq!(db.count("SELECT count(*) FROM game_channels WHERE channel_key='antica' AND directory_name='Antica' AND directory_pvp_type='OPEN_PVP' AND directory_region='EU'").await?, 1);
    assert_eq!(db.count("SELECT count(*) FROM audit_log WHERE before->'channelKey'='null' AND after->>'channelKey'='antica' AND after->'directory'->>'name'='Antica'").await?, 1);

    let mut duplicate = decorated.clone();
    duplicate["channelId"] = json!(Uuid::now_v7());
    assert!(matches!(
        execute(&db.pool, db.actor, &duplicate).await,
        Err(PublishError::Seed(SeedError::Conflict(_)))
    ));
    assert_eq!(db.count("SELECT count(*) FROM game_channels").await?, 1);
    assert_eq!(db.audits().await?, 2);

    decorated["channelKey"] = Value::Null;
    decorated["directory"] = Value::Null;
    let withdrawn = execute(&db.pool, db.actor, &decorated).await?;
    assert_eq!(withdrawn, first);
    assert_eq!(db.count("SELECT count(*) FROM game_channels WHERE channel_key IS NULL AND directory_name IS NULL AND directory_pvp_type IS NULL AND directory_region IS NULL").await?, 1);
    assert_eq!(db.audits().await?, 3);
    db.close().await
}

#[tokio::test]
async fn publish_qualifies_legacy_channel_with_registry_key() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let legacy = execute(&db.pool, db.actor, &input()).await?;
    let mut qualified = input();
    qualified["channelKey"] = json!("registry-eu-1");
    let denied = Uuid::now_v7();
    account(&db.pool, denied, "active").await?;
    assert_eq!(
        execute(&db.pool, denied, &qualified).await,
        Err(PublishError::Denied)
    );

    let mut bad = qualified.clone();
    bad["channelKey"] = json!("Registry/EU-1");
    assert!(is_bad(&execute(&db.pool, db.actor, &bad).await));
    assert_eq!(db.audits().await?, 1);

    let record = execute(&db.pool, db.actor, &qualified).await?;
    assert_eq!(record["routeRevision"], legacy["routeRevision"]);
    assert_eq!(record["channelKey"], "registry-eu-1");
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT channel_key FROM game_channels")
            .fetch_one(&db.pool)
            .await?,
        "registry-eu-1"
    );
    let audited: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM audit_log WHERE action='game.route.published' AND after->>'channelKey'='registry-eu-1')")
        .fetch_one(&db.pool).await?;
    assert!(audited);
    assert_eq!(execute(&db.pool, db.actor, &qualified).await?, record);
    assert_eq!(execute(&db.pool, db.actor, &input()).await?, record);

    let mut duplicate = qualified.clone();
    duplicate["channelId"] = json!(Uuid::now_v7());
    for candidate in [duplicate, {
        let mut rename = qualified;
        rename["channelKey"] = json!("other");
        rename
    }] {
        assert!(matches!(
            execute(&db.pool, db.actor, &candidate).await,
            Err(PublishError::Seed(SeedError::Conflict(_)))
        ));
    }
    assert_eq!(db.count("SELECT count(*) FROM game_channels").await?, 1);
    assert_eq!(db.audits().await?, 2);
    db.close().await
}

#[tokio::test]
async fn round2_directory_publication_refuses_world_and_channel_overflow() -> TestResult {
    let db = Database::new().await?.ok_or("test PostgreSQL required")?;
    sqlx::query(
        "INSERT INTO world_status(id,name)
        SELECT uuidv7(),'Existing World' FROM generate_series(1,$1)",
    )
    .bind(i32::from(oteryn_player_api::MAX_DIRECTORY_WORLDS) - 1)
    .execute(&db.pool)
    .await?;
    let mut last = input();
    let metadata = json!({"name":"Main","pvpType":"OPEN_PVP","region":"EU"});
    last["directory"] = metadata.clone();
    execute(&db.pool, db.actor, &last).await?;
    let world = Uuid::parse_str(WORLD)?;
    sqlx::query("INSERT INTO game_channels(world_id,channel_id,directory_name,directory_pvp_type,directory_region)
        SELECT $1,uuidv7(),'Existing Channel','OPEN_PVP','EU' FROM generate_series(1,$2)")
        .bind(world).bind(i32::from(oteryn_player_api::MAX_DIRECTORY_CHANNELS) - 1)
        .execute(&db.pool).await?;
    let before: i64 = sqlx::query_scalar("SELECT revision FROM client_directory_epoch")
        .fetch_one(&db.pool)
        .await?;
    let mut extra_channel = last.clone();
    extra_channel["channelId"] = json!(Uuid::now_v7());
    let mut extra_world = extra_channel.clone();
    extra_world["worldId"] = json!(Uuid::now_v7());
    for candidate in [&extra_channel, &extra_world] {
        assert!(matches!(
            execute(&db.pool, db.actor, candidate).await,
            Err(PublishError::Seed(SeedError::Conflict(_)))
        ));
    }
    assert_eq!(
        db.count("SELECT count(*) FROM world_status").await?,
        i64::from(oteryn_player_api::MAX_DIRECTORY_WORLDS)
    );
    assert_eq!(
        db.count("SELECT count(*) FROM game_channels").await?,
        i64::from(oteryn_player_api::MAX_DIRECTORY_CHANNELS)
    );
    assert_eq!(
        db.count("SELECT revision FROM client_directory_epoch")
            .await?,
        before
    );
    assert_eq!(db.audits().await?, 1);
    assert_eq!(
        execute(&db.pool, db.actor, &last).await?["directory"],
        metadata
    );
    db.close().await
}

#[tokio::test]
async fn postgres_publication_preserves_directory_wire_budget() -> TestResult {
    let db = Database::new().await?.ok_or("test PostgreSQL required")?;
    // With JSON escaping, 2,943 channels bring 24 worlds close to the public
    // ceiling while each individual world stays within its channel cap.
    sqlx::raw_sql(
        "INSERT INTO world_status(id,name)
           SELECT uuidv7(),'World' FROM generate_series(1,24);
         INSERT INTO game_channels(world_id,channel_id,directory_name,directory_pvp_type,directory_region)
           SELECT id,uuidv7(),repeat(chr(34),96),'OPTIONAL_PVP',repeat(chr(92),32)
           FROM (
             SELECT w.id FROM world_status w CROSS JOIN generate_series(1,123)
             ORDER BY w.id LIMIT 2943
           ) c;",
    )
    .execute(&db.pool)
    .await?;
    let mut last = input();
    last["directory"] = json!({
        "name": "\"".repeat(96),
        "region": "\\".repeat(32),
        "pvpType": "OPTIONAL_PVP",
    });
    execute(&db.pool, db.actor, &last).await?;
    let max = oteryn_player_api::MAX_PUBLIC_DIRECTORY_BYTES;
    let size = {
        let mut conn = db.pool.acquire().await?;
        oteryn_player_api::public_directory_size(&mut conn).await?
    };
    assert!(size <= max && max - size < 100);
    let revision = db
        .count("SELECT revision FROM client_directory_epoch")
        .await?;

    let mut extra = last.clone();
    extra["channelId"] = json!(Uuid::now_v7());
    assert!(matches!(
        execute(&db.pool, db.actor, &extra).await,
        Err(PublishError::Seed(SeedError::Conflict(reason)))
            if reason == "client directory response size limit reached"
    ));
    let mut extra_world = input();
    extra_world["worldId"] = json!(Uuid::now_v7());
    extra_world["channelId"] = json!(Uuid::now_v7());
    extra_world["name"] = json!("\\".repeat(96));
    assert!(matches!(
        execute(&db.pool, db.actor, &extra_world).await,
        Err(PublishError::Seed(SeedError::Conflict(reason)))
            if reason == "client directory response size limit reached"
    ));

    assert_eq!(db.count("SELECT count(*) FROM world_status").await?, 25);
    assert_eq!(db.count("SELECT count(*) FROM game_channels").await?, 2944);
    assert_eq!(
        db.count("SELECT revision FROM client_directory_epoch")
            .await?,
        revision
    );
    assert_eq!(db.audits().await?, 1);
    assert_eq!(
        execute(&db.pool, db.actor, &last).await?["directory"],
        last["directory"]
    );
    last["directory"] = Value::Null;
    execute(&db.pool, db.actor, &last).await?;
    execute(&db.pool, db.actor, &extra).await?;
    assert_eq!(db.audits().await?, 3);
    db.close().await
}
