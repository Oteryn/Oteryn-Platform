//! The PostgreSQL admission authority against real ownership rows, through the
//! composed journal routes, with the contract fixtures byte for byte.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use crate::items::store::{Access, Evidence};
use crate::journal::{
    FAMILIES, ITEMS_ENABLED, ITEMS_GROUP, ITEMS_SOURCE, PROGRESS_ENABLED, PROGRESS_GROUP,
    PROGRESS_SOURCE, Settings, router_with,
};
use crate::logins::Authority as _;
use crate::store::{Consumer, Store, http};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
use std::{path::PathBuf, sync::Arc};
use tower::ServiceExt;

const ITEMS_SAN: &str = "journal-items.oteryn.internal";
const PROGRESS_SAN: &str = "journal-progress.oteryn.internal";
const ITEMS_AUTHORITY: &str = "OTERYN_GAME_JOURNAL";
const PROGRESS_AUTHORITY: &str = "oteryn:journal:primary";
/// G-11 §10 and G-10 goldens' fixed trusted clocks.
const PROGRESS_NOW: u64 = 1790000000000;
const ITEMS_NOW: u64 = 1793836800000 + 3600000;
/// Subjects of the G-11 goldens.
const SELLER: &str = "0190f2a1-3b4c-7d5e-8f60-718293a4b5c6";
const CHARACTER: &str = "01934f10-7c04-7001-805b-3b1122334401";
const WORLD: &str = "01934f10-7c04-7001-805b-3b1122334402";
const BUYER: &str = "0190f2a1-3b4c-7d5e-8f60-718293a4b5c7";

fn fixtures(dir: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../docs/contracts/fixtures")
        .join(dir)
}
fn fixture(dir: &str, name: &str) -> String {
    std::fs::read_to_string(fixtures(dir).join(name)).unwrap()
}
fn progress(name: &str) -> String {
    fixture("game-journal-progress-v1", name)
}
fn items(name: &str) -> String {
    fixture("game-journal-items-v1", name)
}

#[test]
fn fixtures_are_the_contract_goldens_byte_for_byte() {
    for (dir, contract, count) in [
        (
            "game-journal-items-v1",
            "OTERYN_V2_GAME_JOURNAL_ITEMS_CONTRACT_PROPOSAL.md",
            9,
        ),
        (
            "game-journal-progress-v1",
            "OTERYN_V2_GAME_JOURNAL_PROGRESS_CONTRACT_PROPOSAL.md",
            22,
        ),
    ] {
        let doc = std::fs::read_to_string(fixtures(dir).join("../..").join(contract)).unwrap();
        let goldens: Vec<&str> = doc
            .lines()
            .collect::<Vec<_>>()
            .windows(3)
            .filter(|w| w[0].trim() == "```json" && w[2].trim() == "```")
            .map(|w| w[1])
            .collect();
        let mut seen = 0;
        for entry in std::fs::read_dir(fixtures(dir)).unwrap() {
            let bytes = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            assert!(
                !bytes.ends_with('\n'),
                "{dir}: fixtures carry no trailing newline"
            );
            assert!(
                goldens.contains(&bytes.as_str()),
                "{dir}: {bytes} is not a contract golden"
            );
            seen += 1;
        }
        assert_eq!(seen, count, "{dir}");
    }
}

struct Db {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Db {
    async fn open() -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED T72 admission PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let admin = oteryn_db::lazy_pool(&url).unwrap();
        let schema = format!("pd_admission_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        Some(Self {
            pool,
            admin,
            schema,
        })
    }
    async fn exec(&self, sql: &str, binds: &[&str]) {
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()));
        for b in binds {
            q = q.bind(*b);
        }
        q.execute(&self.pool).await.unwrap();
    }
    async fn account(&self, id: &str, epoch: &str, revision: &str) {
        self.exec("UPDATE account_character_feed SET highest_epoch=$1,watermark_epoch=$1,source_authority='test',complete_through=floor(extract(epoch FROM statement_timestamp()))::bigint,observed_at=floor(extract(epoch FROM statement_timestamp()))::bigint WHERE id=1", &[epoch]).await;
        self.exec(
            "INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1::uuid,$1||'@example.test','x','active','en')",
            &[id],
        )
        .await;
        self.exec(
            "INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1::uuid,'test',$2,$3,0,decode(repeat('00',32),'hex'))",
            &[id, epoch, revision],
        )
        .await;
    }
    async fn character(&self, account: &str, character: &str, world: &str) {
        self.exec(
            "INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1::uuid,$2::uuid,$3::uuid,'Hero','AVAILABLE')",
            &[account, character, world],
        )
        .await;
    }
    /// An accepted initial-ownership baseline: (cr, from, to, epoch, recovery).
    async fn baseline(&self, account: &str, character: &str, world: &str, cut: [&str; 5]) {
        self.exec(
            "INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at) VALUES($2::uuid,$1::uuid,$3::uuid,$4::numeric,$5::numeric,$6::numeric,$7::numeric,$8::numeric,now()-interval '1 hour')",
            &[account, character, world, cut[0], cut[1], cut[2], cut[3], cut[4]],
        )
        .await;
    }
    async fn pending_transfer(&self, character: &str) -> Uuid {
        let id = Uuid::now_v7();
        self.exec(
            "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json) VALUES($1::uuid,$1::uuid,$1,'TransferCharacterOwnership',$2::uuid,$3::uuid,json_build_object('character_id',$4)::text,'')",
            &[&id.to_string(), SELLER, BUYER, character],
        )
        .await;
        id
    }
    /// Commits the transfer receipt and moves the projection row to the buyer.
    async fn commit_transfer(&self, id: Uuid, character: &str) {
        let receipt = format!(
            r#"{{"contract_version":1,"operation":"CharacterCommandReceiptV1","source_authority":"test","command":"TransferCharacterOwnership","operation_id":"{id}","outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":"{character}","from_account_id":"{SELLER}","to_account_id":"{BUYER}","character_revision":"10","projection_epoch":"1","from_projection_revision":"12","to_projection_revision":"13","recovery_generation":"3","decided_at":"1789999000"}}"#
        );
        self.exec(
            "UPDATE character_commands SET state='TERMINAL',receipt_json=$2 WHERE id=$1::uuid",
            &[&id.to_string(), &receipt],
        )
        .await;
        self.exec(
            "UPDATE account_characters SET account_id=$2::uuid WHERE character_id=$1::uuid",
            &[character, BUYER],
        )
        .await;
    }
    /// A committed `CreateCharacter` receipt at epoch 1, recovery 3:
    /// (character revision, projection revision, decided at seconds).
    async fn create(&self, account: &str, character: &str, world: &str, cut: [&str; 3]) {
        self.create_at_generation(account, character, world, cut, "3")
            .await;
    }
    async fn create_at_generation(
        &self,
        account: &str,
        character: &str,
        world: &str,
        cut: [&str; 3],
        generation: &str,
    ) {
        let id = Uuid::now_v7();
        let [cr, pr, at] = cut;
        let receipt = format!(
            r#"{{"contract_version":1,"operation":"PublishCharacterCommandReceiptV1","source_authority":"test","command":"CreateCharacter","operation_id":"{id}","outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":"{character}","account_id":"{account}","world_id":"{world}","name":"Hero","character_revision":"{cr}","projection_epoch":"1","projection_revision":"{pr}","recovery_generation":"{generation}","decided_at":"{at}"}}"#
        );
        self.exec(
            "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json,receipt_json,state) VALUES($1::uuid,$1::uuid,$1,'CreateCharacter',$2::uuid,'{}','',$3,'TERMINAL')",
            &[&id.to_string(), account, &receipt],
        )
        .await;
    }
    /// A committed transfer at epoch 1, recovery 3, moving the projection row:
    /// (character revision, from and to projection revision, decided at seconds).
    async fn transfer(&self, character: &str, from: &str, to: &str, cut: [&str; 4]) {
        let id = Uuid::now_v7();
        let [cr, fpr, tpr, at] = cut;
        let receipt = format!(
            r#"{{"contract_version":1,"operation":"PublishCharacterCommandReceiptV1","source_authority":"test","command":"TransferCharacterOwnership","operation_id":"{id}","outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":"{character}","from_account_id":"{from}","to_account_id":"{to}","character_revision":"{cr}","projection_epoch":"1","from_projection_revision":"{fpr}","to_projection_revision":"{tpr}","recovery_generation":"3","decided_at":"{at}"}}"#
        );
        self.exec(
            "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json,receipt_json,state) VALUES($1::uuid,$1::uuid,$1,'TransferCharacterOwnership',$2::uuid,$3::uuid,json_build_object('character_id',$4)::text,'',$5,'TERMINAL')",
            &[&id.to_string(), from, to, character, &receipt],
        )
        .await;
        self.exec(
            "UPDATE account_characters SET account_id=$2::uuid WHERE character_id=$1::uuid",
            &[character, to],
        )
        .await;
    }
    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    async fn close(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema)
            .await
            .unwrap();
    }
}

#[derive(Debug)]
struct FixedClock(u64);
impl http::Clock for FixedClock {
    fn trusted_time(&self) -> http::ClockFuture<'_> {
        let unix_ms = self.0;
        Box::pin(async move {
            Ok(TrustedTime {
                unix_ms,
                uncertainty_ms: 0,
            })
        })
    }
}
fn identities() -> Arc<IdentityMap> {
    Arc::new(
        IdentityMap::new(vec![
            Binding {
                identity: Identity::san(ITEMS_SAN).unwrap(),
                group: ITEMS_GROUP.into(),
            },
            Binding {
                identity: Identity::san(PROGRESS_SAN).unwrap(),
                group: PROGRESS_GROUP.into(),
            },
        ])
        .unwrap(),
    )
}
fn settings(on: bool) -> Settings {
    let flag = if on { "true" } else { "false" };
    let values: std::collections::BTreeMap<&str, &str> = [
        (ITEMS_ENABLED, flag),
        (PROGRESS_ENABLED, flag),
        (ITEMS_SOURCE, ITEMS_AUTHORITY),
        (PROGRESS_SOURCE, PROGRESS_AUTHORITY),
        (FAMILIES, "ITEMS,BANK,stamina,game_login"),
    ]
    .into_iter()
    .collect();
    Settings::from_lookup(|key| values.get(key).map(|v| (*v).to_owned()))
}
fn app(db: &Db, clock: Arc<dyn http::Clock>, on: bool) -> Router {
    let settings = settings(on);
    let consumers: Vec<Arc<dyn Consumer>> = vec![Arc::new(crate::journal::login_promoter(
        db.pool.clone(),
        &settings,
    ))];
    router_with(
        db.pool.clone(),
        Arc::new(DbAuthority),
        clock,
        consumers,
        &settings,
        identities(),
    )
}
async fn post(app: &Router, san: &str, path: &str, body: &str) -> (StatusCode, String) {
    let mut request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, body.len())
        .body(Body::from(body.to_owned()))
        .unwrap();
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(
            Identity::san(san).unwrap(),
        ));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}
async fn record(app: &Router, body: &str) -> (StatusCode, String) {
    post(app, PROGRESS_SAN, http::PROGRESS_RECORD_PATH, body).await
}
/// The seller owns the golden character at its cut (cr 9, projection 12).
async fn seller(db: &Db) {
    db.account(SELLER, "1", "12").await;
    db.account(BUYER, "1", "20").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    db.baseline(SELLER, CHARACTER, WORLD, ["9", "11", "12", "1", "3"])
        .await;
}
/// The golden stamina record at another revision and record id.
fn stamina_at(revision: &str, suffix: &str) -> String {
    progress("record-stamina.valid.json")
        .replace(
            "\"source_revision\":\"1\"",
            &format!("\"source_revision\":\"{revision}\""),
        )
        .replace("805b-3b1122334403", &format!("805b-3b11223344{suffix}"))
}

#[tokio::test]
async fn postgres_owner_is_admitted_replay_is_idempotent_and_conflict_is_409() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    seller(&db).await;
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    let stamina = progress("record-stamina.valid.json");
    let accepted = progress("response-accepted.valid.json");
    for _ in 0..2 {
        assert_eq!(
            across_restore(&db.pool, id(SELLER), record(&app, &stamina)).await,
            (StatusCode::OK, accepted.clone())
        );
    }
    let changed = stamina.replace("\"stamina_minutes\":2400", "\"stamina_minutes\":2401");
    assert_eq!(record(&app, &changed).await.0, StatusCode::CONFLICT);
    let watermark = progress("watermark-baseline.valid.json");
    let ok = across_restore(
        &db.pool,
        id(SELLER),
        post(
            &app,
            PROGRESS_SAN,
            http::PROGRESS_WATERMARK_PATH,
            &watermark,
        ),
    )
    .await;
    assert_eq!(ok.0, StatusCode::OK, "{}", ok.1);
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 1);
    db.close().await;
}

#[derive(Debug)]
struct AcceptedAchievementCatalog;

impl Authority for AcceptedAchievementCatalog {
    fn acquire<'a>(&'a self, _: &'a Scope) -> LeaseFuture<'a> {
        Box::pin(async { Ok(Box::new(Self) as Box<dyn Lease>) })
    }
}

impl Lease for AcceptedAchievementCatalog {
    fn fence<'a>(&'a self, tx: &'a mut PgConnection, scope: &'a Scope) -> FenceFuture<'a> {
        DbLease.fence(tx, scope)
    }

    fn validate(&self, record: &Record) -> Result<()> {
        if record.scope.family == "achievement" && record.kind == "REMOVE" {
            Ok(())
        } else {
            DbLease.validate(record)
        }
    }
}

fn achievement_app(db: &Db, on: bool) -> Router {
    let mut settings = settings(on);
    settings.families.insert("achievement".into());
    crate::journal::router(
        db.pool.clone(),
        Arc::new(AcceptedAchievementCatalog),
        Arc::new(FixedClock(PROGRESS_NOW)),
        &settings,
        identities(),
    )
}

fn achievement_remove(account_scope: bool) -> String {
    let mut body = progress("record-stamina.valid.json")
        .replace(r#""family":"stamina""#, r#""family":"achievement""#)
        .replace(
            r#""entity_key":"stamina""#,
            r#""entity_key":"oteryn:achievement/example""#,
        )
        .replace(r#""record_kind":"UPSERT""#, r#""record_kind":"REMOVE""#);
    let payload = body.find(r#""payload":"#).unwrap();
    body.replace_range(payload.., r#""payload":null}"#);
    if account_scope {
        for (key, value) in [
            ("character_id", CHARACTER),
            ("world_id", WORLD),
            ("character_revision", "9"),
            ("projection_revision", "12"),
        ] {
            body = body.replace(
                &format!(r#""{key}":"{value}""#),
                &format!(r#""{key}":null"#),
            );
        }
    }
    body
}

async fn legacy_achievement_binding(db: &Db, current: &str) -> String {
    let legacy = current.replace("oteryn:achievement/example", "example");
    // Recreate the durable binding the old codec wrote. The canonical request
    // is retained only by the producer, including for a content-free refusal.
    db.exec(
        "UPDATE pd_records SET digest=sha256(convert_to($1,'UTF8')),
         entity_key=CASE WHEN kind='REMOVE' THEN 'example' ELSE entity_key END",
        &[&legacy],
    )
    .await;
    legacy
}

#[tokio::test]
async fn postgres_legacy_account_achievement_remove_replays_concurrently_after_restart() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let current = achievement_remove(true);
    let legacy = current.replace("oteryn:achievement/example", "example");
    let app = achievement_app(&db, true);
    assert_eq!(record(&app, &legacy).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(db.count("SELECT count(*) FROM pd_streams").await, 0);
    let accepted = (StatusCode::OK, progress("response-accepted.valid.json"));
    assert_eq!(record(&app, &current).await, accepted);
    let legacy = legacy_achievement_binding(&db, &current).await;
    drop(app);

    let restarted = achievement_app(&db, true);
    let worker = achievement_app(&db, true);
    let (first, second) = tokio::join!(record(&restarted, &legacy), record(&worker, &legacy));
    assert_eq!(first, accepted);
    assert_eq!(second, accepted);
    let changed_legacy = legacy.replace(r#""entity_key":"example""#, r#""entity_key":"other""#);
    assert_eq!(
        record(&restarted, &changed_legacy).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(record(&restarted, &current).await.0, StatusCode::CONFLICT);
    let next = legacy
        .replace(r#""source_revision":"1""#, r#""source_revision":"2""#)
        .replace("805b-3b1122334403", "805b-3b11223344b3");
    assert_eq!(record(&restarted, &next).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 1);
    assert_eq!(
        db.count("SELECT applied_through::bigint FROM pd_streams")
            .await,
        1
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_conflicts").await, 1);
    assert_eq!(
        record(
            &restarted,
            &next.replace(
                r#""entity_key":"example""#,
                r#""entity_key":"oteryn:achievement/example""#
            )
        )
        .await
        .0,
        StatusCode::OK
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_legacy_character_achievement_remove_replays_after_expiry_with_fences() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let current = achievement_remove(false);
    let app = achievement_app(&db, true);
    let accepted = record(&app, &current).await;
    assert_eq!(
        accepted,
        (StatusCode::OK, progress("response-accepted.valid.json"))
    );
    let legacy = legacy_achievement_binding(&db, &current).await;
    db.exec("UPDATE pd_records SET expires_ms=1", &[]).await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(
        db.count("SELECT count(*) FROM pd_records WHERE entity_key='' AND character_id IS NULL AND payload IS NULL AND occurred_ms=0").await,
        1
    );
    assert_eq!(
        record(&achievement_app(&db, false), &legacy).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        post(&app, ITEMS_SAN, http::PROGRESS_RECORD_PATH, &legacy)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(record(&app, &legacy).await, accepted);
    let wrong_owner = legacy.replace(SELLER, BUYER);
    assert_eq!(record(&app, &wrong_owner).await.0, StatusCode::CONFLICT);

    db.exec("INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation,acknowledged_at) VALUES(gen_random_uuid(),'{}','00000000000000000004',now())",&[]).await;
    assert_eq!(record(&app, &legacy).await.0, StatusCode::CONFLICT);
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 1);
    assert_eq!(
        db.count("SELECT recovery_high_water::bigint FROM pd_streams")
            .await,
        3
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_legacy_achievement_remove_replays_terminal_refusal() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    db.exec("INSERT INTO character_service_states(account_id,character_id,epoch,revision,character_revision,snapshot_json) VALUES($1::uuid,$2::uuid,1,1,'10','{\"lifecycle\":\"DELETED\"}')", &[SELLER, CHARACTER]).await;
    db.exec(
        "DELETE FROM account_characters WHERE character_id=$1::uuid",
        &[CHARACTER],
    )
    .await;
    let app = achievement_app(&db, true);
    let current = achievement_remove(false);
    let refused = (
        StatusCode::OK,
        progress("response-character-scope-deleted.json"),
    );
    assert_eq!(record(&app, &current).await, refused);
    let legacy = legacy_achievement_binding(&db, &current).await;
    assert_eq!(record(&app, &legacy).await, refused);
    let legacy_next = legacy
        .replace(r#""source_revision":"1""#, r#""source_revision":"2""#)
        .replace("805b-3b1122334403", "805b-3b11223344b3");
    assert_eq!(record(&app, &legacy_next).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        db.count("SELECT count(*) FROM pd_records WHERE kind='CHARACTER_SCOPE_DELETED' AND entity_key='' AND payload IS NULL").await,
        1
    );
    assert_eq!(
        db.count("SELECT stored_through::bigint FROM pd_streams")
            .await,
        1
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_journal_cursor_and_owner_read_wait_for_restore() {
    use crate::store::{Actor, Flags};

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    let progress_app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    let body = progress("record-stamina.valid.json");
    assert_eq!(record(&progress_app, &body).await.0, StatusCode::OK);
    assert_eq!(
        post(
            &progress_app,
            PROGRESS_SAN,
            http::PROGRESS_WATERMARK_PATH,
            &progress("watermark-baseline.valid.json")
        )
        .await
        .0,
        StatusCode::OK
    );
    let scope = oteryn_internal_api::playerdata::progress(body.as_bytes())
        .unwrap()
        .scope;
    let store = Store::new(
        db.pool.clone(),
        Arc::new(DbAuthority),
        Flags {
            progress_ingest: true,
            progress_read: true,
            families: ["stamina".into()].into(),
            ..Flags::default()
        },
    );
    let bank = items("record-bank-entry.valid.json");
    let cursor = items("cursor-request.valid.json");
    let bank_account = "019a0000-0000-7000-8000-000000000001";
    db.account(bank_account, "1", "1").await;
    let bank_app = app(&db, Arc::new(FixedClock(ITEMS_NOW)), true);
    for _ in 0..2 {
        assert_eq!(
            across_restore(
                &db.pool,
                id(bank_account),
                post(&bank_app, ITEMS_SAN, http::RECORDS_PATH, &bank),
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    let (status, body) = across_restore(
        &db.pool,
        id(bank_account),
        post(&bank_app, ITEMS_SAN, http::CURSOR_PATH, &cursor),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#""after_source_revision":"1""#));
    assert_eq!(
        post(&bank_app, PROGRESS_SAN, http::CURSOR_PATH, &cursor)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&bank_app, ITEMS_SAN, http::CURSOR_PATH, "{}").await.0,
        StatusCode::BAD_REQUEST
    );
    let time = TrustedTime {
        unix_ms: PROGRESS_NOW,
        uncertainty_ms: 0,
    };
    let view = across_restore(
        &db.pool,
        id(SELLER),
        store.read(&Actor::Owner(SELLER.into()), &scope, time),
    )
    .await
    .unwrap();
    assert_eq!(view.through, 1);
    assert_eq!(view.records.len(), 1);
    for actor in [Actor::Owner(BUYER.into()), Actor::Anonymous, Actor::Staff] {
        assert!(matches!(
            store.read(&actor, &scope, time).await,
            Err(Error::Denied)
        ));
    }
    let disabled = Store::new(db.pool.clone(), Arc::new(DbAuthority), Flags::default());
    assert!(matches!(
        disabled.cursor(&scope).await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        disabled
            .read(&Actor::Owner(SELLER.into()), &scope, time)
            .await,
        Err(Error::Unavailable)
    ));
    db.close().await;
}

#[tokio::test]
async fn postgres_wrong_owner_unproven_owner_and_closed_account_are_refused() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    seller(&db).await;
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    // The buyer never owned the character: 409, nothing stored.
    let stranger = progress("record-stamina.valid.json").replace(SELLER, BUYER);
    assert_eq!(record(&app, &stranger).await.0, StatusCode::CONFLICT);
    // A stale cut of the real owner is a fence too.
    let stale = progress("record-stamina.valid.json").replace(
        "\"projection_revision\":\"12\"",
        "\"projection_revision\":\"11\"",
    );
    assert_eq!(record(&app, &stale).await.0, StatusCode::CONFLICT);
    // Without a receipt or an accepted baseline nothing proves ownership: 503.
    db.exec("DELETE FROM pd_ownership_baselines", &[]).await;
    let stamina = progress("record-stamina.valid.json");
    assert_eq!(
        record(&app, &stamina).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // A closed account is a fence.
    db.baseline(SELLER, CHARACTER, WORLD, ["9", "11", "12", "1", "3"])
        .await;
    db.exec(
        "UPDATE accounts SET status='closed' WHERE id=$1::uuid",
        &[SELLER],
    )
    .await;
    assert_eq!(record(&app, &stamina).await.0, StatusCode::CONFLICT);
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 0);
    db.close().await;
}

#[tokio::test]
async fn postgres_pending_transfer_then_committed_transfer_moves_every_read() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    seller(&db).await;
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    let stamina = progress("record-stamina.valid.json");
    let accepted = record(&app, &stamina).await;
    assert_eq!(accepted.0, StatusCode::OK);
    let transfer = db.pending_transfer(CHARACTER).await;
    // Pending: ambiguous, denied for everyone, nothing stored.
    assert_eq!(
        record(&app, &stamina_at("2", "b3")).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let login = JournalLoginAuthority {
        source: PROGRESS_AUTHORITY.into(),
    };
    let evidence = JournalEvidence {
        source: ITEMS_AUTHORITY.into(),
    };
    let (seller_id, buyer_id, character, world) = (
        Uuid::parse_str(SELLER).unwrap(),
        Uuid::parse_str(BUYER).unwrap(),
        Uuid::parse_str(CHARACTER).unwrap(),
        Uuid::parse_str(WORLD).unwrap(),
    );
    let mut tx = db.pool.begin().await.unwrap();
    assert!(
        evidence
            .resolve(&mut tx, seller_id, world, Some(character), "ITEMS")
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();

    db.commit_transfer(transfer, CHARACTER).await;
    // An exact retained receipt replays after the cut. Changed bytes still conflict
    // and a fresh record receives the terminal refusal for the closed scope.
    assert_eq!(record(&app, &stamina).await, accepted);
    let changed = stamina.replace("805b-3b1122334403", "805b-3b11223344b3");
    assert_ne!(changed, stamina);
    assert_eq!(record(&app, &changed).await.0, StatusCode::CONFLICT);
    let (status, body) = record(&app, &stamina_at("2", "b3")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("\"result\":\"refused\"") && body.contains("CHARACTER_SCOPE_DELETED"),
        "{body}"
    );
    assert_eq!(
        record(&app, &stamina_at("2", "b3")).await,
        (status, body),
        "terminal retry"
    );
    // The buyer is admitted at the new cut only.
    let buyer = |pr: &str, cr: &str| {
        progress("record-stamina.valid.json")
            .replace(SELLER, BUYER)
            .replace(
                "\"projection_revision\":\"12\"",
                &format!("\"projection_revision\":\"{pr}\""),
            )
            .replace(
                "\"character_revision\":\"9\"",
                &format!("\"character_revision\":\"{cr}\""),
            )
            .replace("805b-3b1122334403", "805b-3b11223344c3")
    };
    assert_eq!(
        record(&app, &buyer("12", "9")).await.0,
        StatusCode::CONFLICT
    );
    let (status, body) = record(&app, &buyer("13", "10")).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut tx = db.pool.begin().await.unwrap();
    assert!(matches!(
        login.current(&mut tx, seller_id, Some(character)).await,
        Err(crate::logins::Error::Denied)
    ));
    let err = evidence
        .resolve(&mut tx, seller_id, world, Some(character), "ITEMS")
        .await
        .unwrap_err();
    assert!(matches!(err, crate::items::Error::Denied));
    let scope = evidence
        .resolve(&mut tx, buyer_id, world, Some(character), "ITEMS")
        .await
        .unwrap();
    let cut = scope.cut.clone().unwrap();
    assert_eq!(
        (
            cut.character_revision.as_str(),
            cut.to_projection_revision.as_str()
        ),
        ("10", "13")
    );
    // The seller's old cut is no longer current for anyone.
    let mut old = scope.clone();
    old.cut.as_mut().unwrap().to_projection_revision = "12".into();
    assert!(matches!(
        evidence
            .authorize(&mut tx, &old, Access::Read(buyer_id))
            .await,
        Err(crate::items::Error::Denied)
    ));
    assert!(matches!(
        evidence
            .authorize(&mut tx, &scope, Access::Read(seller_id))
            .await,
        Err(crate::items::Error::Denied)
    ));
    // The current owner is proven, yet without a verified G-10 baseline: 503.
    assert!(matches!(
        evidence
            .authorize(&mut tx, &scope, Access::Read(buyer_id))
            .await,
        Err(crate::items::Error::Unavailable)
    ));
    tx.rollback().await.unwrap();
    db.close().await;
}

#[tokio::test]
async fn postgres_deleted_scope_gets_the_revision_4_refusal() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    seller(&db).await;
    let store = Store::new(
        db.pool.clone(),
        Arc::new(DbAuthority),
        settings(true).flags(),
    );
    store
        .erase_character(
            SELLER,
            CHARACTER,
            TrustedTime {
                unix_ms: PROGRESS_NOW,
                uncertainty_ms: 0,
            },
        )
        .await
        .unwrap();
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    let refused = progress("response-character-scope-deleted.json");
    for _ in 0..2 {
        assert_eq!(
            record(&app, &progress("record-stamina.valid.json")).await,
            (StatusCode::OK, refused.clone())
        );
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_clock_uncertainty_and_disabled_flag_store_nothing() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    seller(&db).await;
    let stamina = progress("record-stamina.valid.json");
    // A local clock 10 s away from the database exceeds the 5 s G-11 bound.
    let skewed = app(
        &db,
        Arc::new(DbClock::skewed(db.pool.clone(), 10_000)),
        true,
    );
    assert_eq!(
        record(&skewed, &stamina).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let time = DbClock::new(db.pool.clone()).trusted_time().await.unwrap();
    assert!(time.uncertainty_ms <= 5000, "{}", time.uncertainty_ms);
    let off = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), false);
    assert_eq!(
        record(&off, &stamina).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let production =
        crate::journal::configured_router(db.pool.clone(), &settings(false), identities());
    assert_eq!(
        record(&production, &stamina).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 0);
    db.close().await;
}

#[tokio::test]
async fn postgres_items_cut_must_equal_the_ownership_cut() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let (account, world, character) = (
        "019a0000-0000-7000-8000-000000000001",
        "019a0000-0000-7000-8000-000000000002",
        "019a0000-0000-7000-8000-000000000003",
    );
    db.account(account, "1", "1").await;
    db.character(account, character, world).await;
    let app = app(&db, Arc::new(FixedClock(ITEMS_NOW)), true);
    let begin = items("record-items-begin.valid.json");
    let ack = r#"{"contract_version":1,"result":"accepted"}"#;
    // No ownership evidence yet: 503.
    let none = post(&app, ITEMS_SAN, http::RECORDS_PATH, &begin).await;
    assert_eq!(none.0, StatusCode::SERVICE_UNAVAILABLE);
    // A baseline at another cut does not prove this one: 409.
    db.baseline(account, character, world, ["2", "1", "1", "1", "1"])
        .await;
    assert_eq!(
        post(&app, ITEMS_SAN, http::RECORDS_PATH, &begin).await.0,
        StatusCode::CONFLICT
    );
    db.exec(
        "UPDATE pd_ownership_baselines SET character_revision=1",
        &[],
    )
    .await;
    assert_eq!(
        post(&app, ITEMS_SAN, http::RECORDS_PATH, &begin).await,
        (StatusCode::OK, ack.into())
    );
    // The account bank stream needs no character cut.
    let bank = items("record-bank-entry.valid.json");
    assert_eq!(
        post(&app, ITEMS_SAN, http::RECORDS_PATH, &bank).await,
        (StatusCode::OK, ack.into())
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 2);
    use crate::items::model;
    let mut tx = db.pool.begin().await.unwrap();
    let foreign = oteryn_identity::accounts::Accounts::create(
        &mut tx,
        "inventory-foreign@example.invalid",
        "unused",
        "en",
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        oteryn_identity::accounts::Accounts::mark_verified(&mut tx, foreign.id)
            .await
            .unwrap()
    );
    tx.commit().await.unwrap();

    let evidence = super::JournalEvidence {
        source: ITEMS_AUTHORITY.into(),
    };
    let owner = account.parse().unwrap();
    let world = world.parse().unwrap();
    let character = Some(character.parse().unwrap());
    let mut tx = db.pool.begin().await.unwrap();
    for family in ["ITEMS", "MARKET", "PLAYER_TRADE"] {
        let scope = evidence
            .resolve(&mut tx, owner, world, character, family)
            .await
            .unwrap();
        assert_eq!(scope.account_id, account);
        assert!(matches!(
            evidence
                .resolve(&mut tx, foreign.id, world, character, family)
                .await,
            Err(model::Error::Denied)
        ));
        assert!(matches!(
            evidence
                .authorize(&mut tx, &scope, Access::Read(foreign.id))
                .await,
            Err(model::Error::Denied)
        ));
        assert!(matches!(
            evidence
                .authorize(&mut tx, &scope, Access::Read(owner))
                .await,
            Err(model::Error::Unavailable)
        ));
    }
    tx.rollback().await.unwrap();
    db.close().await;
}

#[tokio::test]
async fn postgres_game_login_is_promoted_by_a_baseline_watermark_only() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    seller(&db).await;
    let now: i64 =
        sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp())*1000)::bigint")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let event = "01934f10-7c04-7001-805b-3b1122334413";
    let payload = progress("payload-game-login.valid.json")
        .replace("1790000000000", &(now - 1000).to_string());
    let login = progress("record-stamina.valid.json")
        .replace("\"family\":\"stamina\"", "\"family\":\"game_login\"")
        .replace("\"entity_key\":\"stamina\"", &format!("\"entity_key\":\"{event}\""))
        .replace("\"occurred_at_unix_ms\":\"1790000000000\"", &format!("\"occurred_at_unix_ms\":\"{}\"", now - 1000))
        .replace(
            r#"{"stamina_minutes":2400,"content_revision":"9","build_occurrence_id":"01934f10-7c04-7001-805b-3b1122334411"}"#,
            &payload,
        );
    let watermark = |baseline: bool| {
        progress("watermark-baseline.valid.json")
            .replace("\"family\":\"stamina\"", "\"family\":\"game_login\"")
            .replace("1790000000000", &now.to_string())
            .replace(
                "\"baseline_complete\":true",
                &format!("\"baseline_complete\":{baseline}"),
            )
    };
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let (status, body) = record(&app, &login).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let logins = "SELECT count(*) FROM pd_game_logins";
    // Silence and an incomplete baseline promote nothing.
    assert_eq!(
        post(
            &app,
            PROGRESS_SAN,
            http::PROGRESS_WATERMARK_PATH,
            &watermark(false)
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(db.count(logins).await, 0);
    let (status, body) = post(
        &app,
        PROGRESS_SAN,
        http::PROGRESS_WATERMARK_PATH,
        &watermark(true),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(db.count(logins).await, 1);
    let mut tx = db.pool.begin().await.unwrap();
    let cut = JournalLoginAuthority {
        source: PROGRESS_AUTHORITY.into(),
    }
    .current(
        &mut tx,
        Uuid::parse_str(SELLER).unwrap(),
        Some(Uuid::parse_str(CHARACTER).unwrap()),
    )
    .await
    .unwrap();
    assert!(
        cut.baseline_complete && cut.complete_through == 1 && cut.projection_revision == Some(12)
    );
    tx.rollback().await.unwrap();

    // The mounted history reader must wait for restore before taking issuance.
    let mut disposition = db.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
        .execute(&mut *disposition)
        .await
        .unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *disposition)
        .await
        .unwrap();
    let release_restore = async {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                )
                .bind(blocker)
                .fetch_one(&db.pool)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("login history did not wait on restore");
        let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(22005160000)")
            .fetch_one(&mut *disposition)
            .await
            .unwrap();
        disposition.rollback().await.unwrap();
        assert!(available, "login history blocked exclusive issuance");
    };
    let (visible, ()) = tokio::join!(history(&db, SELLER), release_restore);
    assert_eq!(visible, [id(event)]);
    db.close().await;
}

/// Hold the disposition's first lock, then verify it can still acquire issuance
/// and the account locks before the journal operation resumes.
pub(crate) async fn across_restore<T>(
    pool: &PgPool,
    account: Uuid,
    call: impl std::future::Future<Output = T>,
) -> T {
    use std::time::Duration;

    let mut restore = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM character_restore_locks WHERE id=1 FOR UPDATE",
    )
    .fetch_one(&mut *restore)
    .await
    .unwrap();
    let (result, (issuance_free, advisory_free, account_free)) =
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(call, async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                         WHERE wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid)))",
                    )
                    .bind(blocker)
                    .fetch_one(pool)
                    .await
                    .unwrap();
                    if waiting {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let issuance_free: bool =
                    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(22005160000)")
                        .fetch_one(&mut *restore)
                        .await
                        .unwrap();
                let advisory_free: bool =
                    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1,73))")
                        .bind(account.to_string())
                        .fetch_one(&mut *restore)
                        .await
                        .unwrap();
                let account_free =
                    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE NOWAIT")
                        .bind(account)
                        .fetch_one(&mut *restore)
                        .await;
                restore.rollback().await.unwrap();
                (issuance_free, advisory_free, account_free)
            })
        })
        .await
        .expect("journal caller did not finish after restore released its locks");
    assert!(
        issuance_free,
        "journal caller held issuance while waiting for restore"
    );
    assert!(
        advisory_free,
        "journal caller held the account fence while waiting for restore"
    );
    account_free.expect("journal caller held the account row while waiting for restore");
    result
}

/// Another account and a second character of the seller.
const OTHER: &str = "0190f2a1-3b4c-7d5e-8f60-718293a4b5c8";
const KEPT: &str = "01934f10-7c04-7001-805b-3b11223344a5";

fn id(s: &str) -> Uuid {
    Uuid::parse_str(s).unwrap()
}
async fn proof(db: &Db, account: &str, character: &str) -> Result<Ownership> {
    let mut tx = db.pool.begin().await.unwrap();
    let proof = ownership(&mut tx, id(account), id(character)).await;
    tx.rollback().await.unwrap();
    proof
}
/// The seller's create cut as the authority reads it.
fn created(cr: u64, decided_at: u64) -> OwnershipCut {
    OwnershipCut {
        account: id(SELLER),
        world: id(WORLD),
        character_revision: cr,
        from_projection_revision: 12,
        to_projection_revision: 12,
        epoch: 1,
        recovery: 3,
        decided_at,
    }
}
/// The golden stamina record of the buyer at its transfer cut (pr 13, cr 10).
fn buyer_stamina() -> String {
    progress("record-stamina.valid.json")
        .replace(SELLER, BUYER)
        .replace(
            "\"projection_revision\":\"12\"",
            "\"projection_revision\":\"13\"",
        )
        .replace(
            "\"character_revision\":\"9\"",
            "\"character_revision\":\"10\"",
        )
}

#[tokio::test]
async fn postgres_create_receipt_is_the_initial_cut_and_its_absence_is_503() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    db.account(SELLER, "1", "12").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    let stamina = progress("record-stamina.valid.json");
    // No create receipt and no baseline: unavailable, never a default owner.
    assert!(matches!(
        proof(&db, SELLER, CHARACTER).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        record(&app, &stamina).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // Another character's creation proves nothing about this one.
    db.character(SELLER, KEPT, WORLD).await;
    db.create(SELLER, KEPT, WORLD, ["9", "12", "1789990000"])
        .await;
    assert_eq!(
        record(&app, &stamina).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    db.create(SELLER, CHARACTER, WORLD, ["9", "12", "1789990000"])
        .await;
    assert_eq!(
        proof(&db, SELLER, CHARACTER).await.unwrap(),
        Ownership::Owner(created(9, 1789990000))
    );
    assert_eq!(
        proof(&db, BUYER, CHARACTER).await.unwrap(),
        Ownership::Stranger
    );
    assert_eq!(
        record(&app, &stamina).await,
        (StatusCode::OK, progress("response-accepted.valid.json"))
    );
    // A second creation of the same character is ambiguous.
    db.create(OTHER, CHARACTER, WORLD, ["9", "12", "1789990000"])
        .await;
    assert!(matches!(
        proof(&db, SELLER, CHARACTER).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 1);
    db.close().await;
}

#[tokio::test]
async fn postgres_transfers_chain_from_the_create_receipt() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    db.account(SELLER, "1", "12").await;
    db.account(BUYER, "1", "20").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    db.create(SELLER, CHARACTER, WORLD, ["9", "12", "1789990000"])
        .await;
    db.transfer(CHARACTER, SELLER, BUYER, ["10", "12", "13", "1789999000"])
        .await;
    assert_eq!(
        proof(&db, BUYER, CHARACTER).await.unwrap(),
        Ownership::Owner(OwnershipCut {
            account: id(BUYER),
            to_projection_revision: 13,
            ..created(10, 1789999000)
        })
    );
    assert_eq!(
        proof(&db, SELLER, CHARACTER).await.unwrap(),
        Ownership::Former
    );
    assert_eq!(
        proof(&db, OTHER, CHARACTER).await.unwrap(),
        Ownership::Stranger
    );
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    let (status, body) = record(&app, &buyer_stamina()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    db.close().await;
}

#[tokio::test]
async fn postgres_first_transfer_not_from_the_creator_is_a_broken_chain() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    db.account(SELLER, "1", "12").await;
    db.account(BUYER, "1", "20").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    // The other account created the character; the seller never received it.
    db.create(OTHER, CHARACTER, WORLD, ["9", "12", "1789990000"])
        .await;
    db.transfer(CHARACTER, SELLER, BUYER, ["10", "12", "13", "1789999000"])
        .await;
    for account in [BUYER, SELLER, OTHER] {
        assert!(matches!(
            proof(&db, account, CHARACTER).await,
            Err(Error::Unavailable)
        ));
    }
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    assert_eq!(
        record(&app, &buyer_stamina()).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 0);
    db.close().await;
}

/// A `game_login` record of `account` for `character` at its cut (pr, cr).
fn login_record(
    account: &str,
    character: &str,
    cut: [&str; 2],
    revision: u64,
    event: Uuid,
    entered: i64,
) -> String {
    let [pr, cr] = cut;
    let record = Uuid::now_v7();
    format!(
        r#"{{"contract_version":1,"operation":"PublishGameJournalProgressV1","source_authority":"{PROGRESS_AUTHORITY}","account_id":"{account}","character_id":"{character}","world_id":"{WORLD}","projection_revision":"{pr}","projection_epoch":"1","recovery_generation":"3","family":"game_login","source_revision":"{revision}","record_id":"{record}","entity_key":"{event}","character_revision":"{cr}","occurred_at_unix_ms":"{entered}","record_kind":"UPSERT","payload":{{"login_event_id":"{event}","entered_at":"{entered}","left_at":null,"end_reason":null}}}}"#
    )
}
async fn db_now(db: &Db) -> i64 {
    sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp())*1000)::bigint")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}
/// A baseline-complete `game_login` watermark of `account`.
async fn login_watermark(app: &Router, db: &Db, account: &str, through: u64) {
    login_watermark_at_epoch(app, db, account, through, 1).await;
}

async fn login_watermark_at_epoch(app: &Router, db: &Db, account: &str, through: u64, epoch: u64) {
    let now = db_now(db).await;
    let body = login_watermark_body(account, through, epoch, now);
    let (status, body) = post(app, PROGRESS_SAN, http::PROGRESS_WATERMARK_PATH, &body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn login_watermark_body(account: &str, through: u64, epoch: u64, now: i64) -> String {
    format!(
        r#"{{"contract_version":1,"operation":"PublishGameJournalProgressWatermarkV1","source_authority":"{PROGRESS_AUTHORITY}","account_id":"{account}","projection_epoch":"{epoch}","recovery_generation":"3","family":"game_login","complete_through":"{through}","observed_at_unix_ms":"{now}","baseline_complete":true}}"#
    )
}
/// The login history of `account` as event ids, newest first.
async fn history(db: &Db, account: &str) -> Vec<Uuid> {
    login_reader(db)
        .history(id(account))
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.login_event_id)
        .collect()
}

fn login_reader(db: &Db) -> crate::logins::Logins {
    crate::logins::Logins {
        pool: db.pool.clone(),
        flags: crate::logins::Flags {
            progress_ingest_enabled: true,
            progress_read_enabled: true,
            game_login_history_enabled: true,
        },
        authority: Arc::new(JournalLoginAuthority {
            source: PROGRESS_AUTHORITY.into(),
        }),
    }
}

async fn restore_test_waiter(pool: &PgPool, blocker: i32) -> i32 {
    use std::time::Duration;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(pid) = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity
                 WHERE wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_optional(pool)
            .await
            .unwrap()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected a PostgreSQL lock waiter")
}

async fn grant_restore_operator(db: &Db) {
    db.exec(
        "INSERT INTO roles (key) VALUES ('restore_test_operator')",
        &[],
    )
    .await;
    db.exec(
        "INSERT INTO role_permissions (role_id, permission)
         SELECT id, permission FROM roles CROSS JOIN unnest(ARRAY['admin.access','game.player.manage']) permission
         WHERE key='restore_test_operator'",
        &[],
    )
    .await;
    db.exec(
        "INSERT INTO account_roles (account_id, role_id)
         SELECT $1::uuid, id FROM roles WHERE key='restore_test_operator'",
        &[BUYER],
    )
    .await;
}

async fn across_disposition<T>(db: &Db, read: impl std::future::Future<Output = T>) -> T {
    use oteryn_characters::restore::operator::{Decision, Operator, Recorded};
    use std::time::Duration;

    let operator = Operator::new(db.pool.clone(), true);
    let actor = id(BUYER);
    let queue_id: i64 = sqlx::query_scalar(
        "INSERT INTO character_restore_queue (reason,restore_event_id)
         VALUES ('character_authority.restore_notice_exchange_unavailable',uuidv7())
         RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let review = operator
        .inspect(actor, queue_id - 1, 1)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(review.id, queue_id);

    // Pause the real operator after it takes restore, before it takes issuance.
    let mut pause = db.pool.begin().await.unwrap();
    let blocker: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(actor)
            .fetch_one(&mut *pause)
            .await
            .unwrap();
    let version = review.version.clone();
    let worker = tokio::spawn(async move {
        operator
            .record(actor, queue_id, &version, Decision::Retain)
            .await
    });
    let restore_holder = restore_test_waiter(&db.pool, blocker).await;
    let (result, (recorded, issuance_free, advisory_free, account_free)) =
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(read, async {
                restore_test_waiter(&db.pool, restore_holder).await;
                let issuance_free: bool =
                    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(22005160000)")
                        .fetch_one(&mut *pause)
                        .await
                        .unwrap();
                let advisory_free: bool =
                    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1,73))")
                        .bind(SELLER)
                        .fetch_one(&mut *pause)
                        .await
                        .unwrap();
                let account_free =
                    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE NOWAIT")
                        .bind(id(SELLER))
                        .fetch_one(&mut *pause)
                        .await;
                pause.rollback().await.unwrap();
                (
                    worker.await.unwrap(),
                    issuance_free,
                    advisory_free,
                    account_free,
                )
            })
        })
        .await
        .expect("owner read and restore disposition did not finish");
    assert!(matches!(recorded, Ok(Recorded::Applied)), "{recorded:?}");
    assert!(
        issuance_free,
        "owner read held issuance while waiting for restore"
    );
    assert!(
        advisory_free,
        "owner read held the journal account lock while waiting for restore"
    );
    account_free.expect("owner read held the account row while waiting for restore");

    let reopened = PgPool::connect_with(
        db.pool
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", &db.schema)]),
    )
    .await
    .unwrap();
    assert!(matches!(
        Operator::new(reopened.clone(), true)
            .record(actor, queue_id, &review.version, Decision::Retain)
            .await,
        Ok(Recorded::Replay)
    ));
    reopened.close().await;
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_dispositions")
            .await,
        db.count("SELECT count(*) FROM character_restore_queue")
            .await
    );
    assert_eq!(
        db.count(
            "SELECT count(*) FROM audit_log WHERE action='character.restore_queue.disposition'"
        )
        .await,
        db.count("SELECT count(*) FROM character_restore_queue")
            .await
    );
    result
}

#[tokio::test]
async fn postgres_journal_requests_wait_for_restore_disposition_and_commit() {
    use oteryn_characters::restore::operator::{
        Decision, Error as OperatorError, Operator, Recorded,
    };
    use std::time::Duration;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    db.exec(
        "INSERT INTO roles (key) VALUES ('restore_test_operator')",
        &[],
    )
    .await;
    db.exec(
        "INSERT INTO role_permissions (role_id, permission)
         SELECT id, permission FROM roles CROSS JOIN unnest(ARRAY['admin.access','game.player.manage']) permission
         WHERE key='restore_test_operator'",
        &[],
    )
    .await;
    db.exec(
        "INSERT INTO account_roles (account_id, role_id)
         SELECT $1::uuid, id FROM roles WHERE key='restore_test_operator'",
        &[BUYER],
    )
    .await;
    let actor = id(BUYER);
    let resolve_event = Uuid::now_v7().to_string();
    db.exec(
        "INSERT INTO character_restore_notices
         (restore_event_id,notice_json,new_recovery_generation,acknowledged_at)
         VALUES($1::uuid,'{}','00000000000000000003',now())",
        &[&resolve_event],
    )
    .await;

    let configured =
        |on| crate::journal::configured_router(db.pool.clone(), &settings(on), identities());
    let app = configured(true);
    let off = configured(false);
    let now = db_now(&db).await - 1_000;
    let bank_request = |name| {
        items(name)
            .replace("019a0000-0000-7000-8000-000000000001", SELLER)
            .replace(
                r#""recovery_generation":"1""#,
                r#""recovery_generation":"3""#,
            )
            .replace("1793836800", &(now / 1_000).to_string())
    };
    let bank = bank_request("record-bank-entry.valid.json");
    let cursor = bank_request("cursor-request.valid.json");
    let stamina = progress("record-stamina.valid.json").replace("1790000000000", &now.to_string());
    let watermark =
        progress("watermark-baseline.valid.json").replace("1790000000000", &now.to_string());
    let login_event = Uuid::now_v7();
    let login = login_record(SELLER, CHARACTER, ["12", "9"], 1, login_event, now);
    let login_watermark = login_watermark_body(SELLER, 1, 1, now);
    let requests = [
        (ITEMS_SAN, http::RECORDS_PATH, &bank, Decision::Retain),
        // Exact replay must also wait for restore before looking up its binding.
        (ITEMS_SAN, http::RECORDS_PATH, &bank, Decision::Retain),
        (ITEMS_SAN, http::CURSOR_PATH, &cursor, Decision::Resolve),
        (
            PROGRESS_SAN,
            http::PROGRESS_RECORD_PATH,
            &stamina,
            Decision::Retain,
        ),
        (
            PROGRESS_SAN,
            http::PROGRESS_RECORD_PATH,
            &login,
            Decision::Retain,
        ),
        (
            PROGRESS_SAN,
            http::PROGRESS_RECORD_PATH,
            &login,
            Decision::Retain,
        ),
        (
            PROGRESS_SAN,
            http::PROGRESS_WATERMARK_PATH,
            &watermark,
            Decision::Retain,
        ),
        (
            PROGRESS_SAN,
            http::PROGRESS_WATERMARK_PATH,
            &login_watermark,
            Decision::Retain,
        ),
    ];

    for (san, path, body, _) in requests {
        let other_peer = if san == ITEMS_SAN {
            PROGRESS_SAN
        } else {
            ITEMS_SAN
        };
        assert_eq!(
            post(&off, san, path, body).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            post(&app, other_peer, path, body).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(post(&app, san, path, "{}").await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(db.count("SELECT count(*) FROM pd_streams").await, 0);

    let operator = Operator::new(db.pool.clone(), true);
    let mut queue_id = 0;
    let mut accepted = Vec::new();
    for (san, path, body, decision) in requests {
        let event = if decision == Decision::Resolve {
            resolve_event.clone()
        } else {
            Uuid::now_v7().to_string()
        };
        db.exec(
            "INSERT INTO character_restore_queue (reason,restore_event_id)
             VALUES ('character_authority.restore_notice_exchange_unavailable',$1::uuid)",
            &[&event],
        )
        .await;
        let review = operator
            .inspect(actor, queue_id, 1)
            .await
            .unwrap()
            .remove(0);
        queue_id = review.id;
        assert_eq!(review.releasable, decision == Decision::Resolve);
        assert!(matches!(
            operator.record(actor, queue_id, "invalid", decision).await,
            Err(OperatorError::BadInput)
        ));
        assert!(matches!(
            operator
                .record(id(SELLER), queue_id, &review.version, decision)
                .await,
            Err(OperatorError::Denied)
        ));
        assert!(matches!(
            Operator::new(db.pool.clone(), false)
                .record(actor, queue_id, &review.version, decision)
                .await,
            Err(OperatorError::Disabled)
        ));

        // Hold the operator's account so the real CLI backend stops after
        // acquiring restore and before requesting issuance.
        let mut pause = db.pool.begin().await.unwrap();
        let blocker: i32 =
            sqlx::query_scalar("SELECT pg_backend_pid() FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(actor)
                .fetch_one(&mut *pause)
                .await
                .unwrap();
        let version = review.version.clone();
        let worker = Operator::new(db.pool.clone(), true);
        let disposition =
            tokio::spawn(async move { worker.record(actor, queue_id, &version, decision).await });
        let restore_holder = restore_test_waiter(&db.pool, blocker).await;
        let router = app.clone();
        let sent = body.clone();
        let request = tokio::spawn(async move { post(&router, san, path, &sent).await });
        restore_test_waiter(&db.pool, restore_holder).await;
        let account_free =
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE NOWAIT")
                .bind(id(SELLER))
                .fetch_one(&mut *pause)
                .await;
        pause.rollback().await.unwrap();

        let (disposition, response) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(disposition, request)
        })
        .await
        .expect("disposition and journal request did not finish");
        let disposition = disposition.unwrap();
        let response = response.unwrap();
        assert!(
            matches!(disposition, Ok(Recorded::Applied)) && response.0 == StatusCode::OK,
            "{path} {decision:?}: disposition={disposition:?}, response={response:?}"
        );
        account_free.expect("journal request held the account row while waiting for restore");
        accepted.push(response);
        let result = operator.inspect(actor, queue_id - 1, 1).await.unwrap();
        match decision {
            Decision::Retain => assert!(result[0].retained),
            Decision::Resolve => assert!(result.is_empty()),
        }
    }

    assert_eq!(accepted[0], accepted[1]);
    assert_eq!(accepted[4], accepted[5]);
    assert_eq!(
        accepted[2].1,
        r#"{"contract_version":1,"after_source_revision":"1","last_record_id":"019a0000-0000-7000-8000-000000000007"}"#
    );
    let reopened = PgPool::connect_with(
        db.pool
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", &db.schema)]),
    )
    .await
    .unwrap();
    let restarted =
        crate::journal::configured_router(reopened.clone(), &settings(true), identities());
    for ((san, path, body, _), response) in requests.into_iter().zip(accepted) {
        assert_eq!(post(&restarted, san, path, body).await, response);
    }
    reopened.close().await;
    assert_eq!(
        db.count("SELECT count(*) FROM pd_records WHERE payload IS NOT NULL")
            .await,
        3
    );
    assert_eq!(
        db.count("SELECT count(*) FROM pd_streams WHERE baseline_complete AND published_through=1")
            .await,
        2
    );
    assert_eq!(history(&db, SELLER).await, vec![login_event]);
    assert_eq!(db.count("SELECT count(*) FROM character_restore_dispositions d JOIN audit_log a ON a.id=d.audit_id WHERE a.action='character.restore_queue.disposition' AND a.after->>'decision'=d.decision").await, requests.len() as i64);
    db.close().await;
}

#[tokio::test]
async fn postgres_login_watermark_waits_for_restore_disposition_and_commits() {
    use oteryn_characters::restore::operator::{Decision, Operator, Recorded};
    use std::time::Duration;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    let configured =
        |on| crate::journal::configured_router(db.pool.clone(), &settings(on), identities());
    let app = configured(true);
    let now = db_now(&db).await;
    let old_event = Uuid::now_v7();
    let new_event = Uuid::now_v7();
    let older = login_record(SELLER, CHARACTER, ["12", "9"], 1, old_event, now - 2000);
    let pending = login_record(SELLER, CHARACTER, ["12", "9"], 2, new_event, now - 1000);
    assert_eq!(record(&app, &older).await.0, StatusCode::OK);
    login_watermark(&app, &db, SELLER, 1).await;
    assert_eq!(record(&app, &pending).await.0, StatusCode::OK);

    let body = login_watermark_body(SELLER, 2, 1, db_now(&db).await);
    let path = http::PROGRESS_WATERMARK_PATH;
    assert_eq!(
        post(&configured(false), PROGRESS_SAN, path, &body).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        post(&app, ITEMS_SAN, path, &body).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&app, PROGRESS_SAN, path, "{}").await.0,
        StatusCode::BAD_REQUEST
    );
    let stale_epoch = login_watermark_body(SELLER, 2, 2, db_now(&db).await);
    assert_eq!(
        post(&app, PROGRESS_SAN, path, &stale_epoch).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(history(&db, SELLER).await, vec![old_event]);

    grant_restore_operator(&db).await;
    db.exec(
        "INSERT INTO character_restore_queue (reason,restore_event_id)
         VALUES ('character_authority.restore_notice_exchange_unavailable',uuidv7())",
        &[],
    )
    .await;
    let operator = Operator::new(db.pool.clone(), true);
    let actor = id(BUYER);
    let review = operator.inspect(actor, 0, 1).await.unwrap().remove(0);
    let queue_id = review.id;
    let version = review.version;
    let replay_version = version.clone();

    // Pause the real disposition after it acquires restore and before issuance.
    let mut pause = db.pool.begin().await.unwrap();
    let blocker: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(actor)
            .fetch_one(&mut *pause)
            .await
            .unwrap();
    let disposition = tokio::spawn(async move {
        operator
            .record(actor, queue_id, &version, Decision::Retain)
            .await
    });
    let restore_holder = restore_test_waiter(&db.pool, blocker).await;
    let sent = body.clone();
    let watermark = tokio::spawn(async move { post(&app, PROGRESS_SAN, path, &sent).await });
    restore_test_waiter(&db.pool, restore_holder).await;
    let mut probe = db.pool.begin().await.unwrap();
    let account_free = sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE NOWAIT")
        .bind(id(SELLER))
        .fetch_one(&mut *probe)
        .await;
    probe.rollback().await.unwrap();
    let journal_account_free: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1,73))")
            .bind(SELLER)
            .fetch_one(&mut *pause)
            .await
            .unwrap();
    pause.rollback().await.unwrap();

    let (disposition, watermark) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(disposition, watermark)
    })
    .await
    .expect("disposition and watermark did not finish");
    let disposition = disposition.unwrap();
    let accepted = watermark.unwrap();
    assert!(
        matches!(disposition, Ok(Recorded::Applied)) && accepted.0 == StatusCode::OK,
        "disposition: {disposition:?}; watermark: {accepted:?}"
    );
    account_free.expect("watermark held the account row while waiting for restore");
    assert!(
        journal_account_free,
        "watermark held the journal account lock while waiting for restore"
    );
    assert_eq!(history(&db, SELLER).await, vec![new_event, old_event]);
    assert_eq!(
        db.count(
            "SELECT count(*) FROM pd_streams WHERE family='game_login' AND published_through=2"
        )
        .await,
        1
    );

    // Re-create the request services with new database connections, then replay.
    let reopened = PgPool::connect_with(
        db.pool
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", &db.schema)]),
    )
    .await
    .unwrap();
    let restarted =
        crate::journal::configured_router(reopened.clone(), &settings(true), identities());
    assert_eq!(post(&restarted, PROGRESS_SAN, path, &body).await, accepted);
    assert!(matches!(
        Operator::new(reopened.clone(), true)
            .record(actor, queue_id, &replay_version, Decision::Retain)
            .await,
        Ok(Recorded::Replay)
    ));
    reopened.close().await;
    assert_eq!(db.count("SELECT count(*) FROM pd_game_logins").await, 2);
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_dispositions WHERE decision='retain'")
            .await,
        1
    );
    assert_eq!(
        db.count(
            "SELECT count(*) FROM audit_log WHERE action='character.restore_queue.disposition'"
        )
        .await,
        1
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_login_history_waits_for_restore_before_account_and_issuance() {
    use std::time::Duration;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    db.account(SELLER, "1", "12").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    let now = db_now(&db).await;
    db.create(
        SELLER,
        CHARACTER,
        WORLD,
        ["9", "12", &(now / 1000 - 100).to_string()],
    )
    .await;
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let event = Uuid::now_v7();
    let login = login_record(SELLER, CHARACTER, ["12", "9"], 1, event, now - 1000);
    for _ in 0..2 {
        assert_eq!(
            across_restore(&db.pool, id(SELLER), record(&app, &login))
                .await
                .0,
            StatusCode::OK
        );
    }
    across_restore(&db.pool, id(SELLER), login_watermark(&app, &db, SELLER, 1)).await;

    let mut disposition = db.pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM character_restore_locks WHERE id=1 FOR UPDATE",
    )
    .fetch_one(&mut *disposition)
    .await
    .unwrap();
    let reader = login_reader(&db);
    let read = tokio::spawn(async move { reader.history(id(SELLER)).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                 WHERE wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("login history did not reach the restore fence");

    // The restore holder must be able to proceed while the reader waits.
    let issuance_free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(22005160000)")
        .fetch_one(&mut *disposition)
        .await
        .unwrap();
    let account_free = sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE NOWAIT")
        .bind(id(SELLER))
        .fetch_one(&mut *disposition)
        .await;
    disposition.rollback().await.unwrap();
    let entries = tokio::time::timeout(Duration::from_secs(2), read)
        .await
        .expect("login history did not finish after restore released its lock")
        .unwrap()
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].login_event_id, event);
    assert!(!entries[0].stale);

    db.exec(
        "UPDATE accounts SET journal_opted_out=true WHERE id=$1::uuid",
        &[SELLER],
    )
    .await;
    let opted_out = login_reader(&db).history(id(SELLER)).await;
    db.close().await;
    assert!(matches!(opted_out, Err(crate::logins::Error::Conflict)));
    assert!(
        issuance_free,
        "login history held issuance while waiting for restore"
    );
    account_free.expect("login history held the account while waiting for restore");
}

#[tokio::test]
async fn postgres_create_receipt_survives_lcfa_epoch_rollover() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let now = db_now(&db).await;
    let born = (now / 1000 - 60) as u64;
    db.account(SELLER, "1", "12").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    db.create(SELLER, CHARACTER, WORLD, ["9", "12", &born.to_string()])
        .await;
    db.exec(
        "UPDATE account_character_feed SET highest_epoch='2',watermark_epoch='2' WHERE id=1",
        &[],
    )
    .await;
    assert!(matches!(
        proof(&db, SELLER, CHARACTER).await,
        Err(Error::Unavailable)
    ));

    // The account resyncs in the new epoch, where revisions can restart.
    db.exec(
        "UPDATE account_character_snapshots SET projection_epoch='2',projection_revision='1' WHERE account_id=$1::uuid",
        &[SELLER],
    )
    .await;
    assert_eq!(
        proof(&db, SELLER, CHARACTER).await.unwrap(),
        Ownership::Owner(created(9, born))
    );
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let event = Uuid::now_v7();
    let login = login_record(SELLER, CHARACTER, ["12", "9"], 1, event, now - 1000)
        .replace(r#""projection_epoch":"1""#, r#""projection_epoch":"2""#);
    let (status, body) = record(&app, &login).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    login_watermark_at_epoch(&app, &db, SELLER, 1, 2).await;
    assert_eq!(history(&db, SELLER).await, vec![event]);
    db.close().await;
}

#[tokio::test]
async fn postgres_transfer_rollover_requires_both_lcfa_publications() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    db.account(SELLER, "1", "11").await;
    db.account(BUYER, "1", "20").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    db.create(SELLER, CHARACTER, WORLD, ["9", "12", "1789990000"])
        .await;
    db.transfer(CHARACTER, SELLER, BUYER, ["10", "12", "13", "1789999000"])
        .await;

    // The seller's publication falls short of the receipt in the same epoch.
    assert!(matches!(
        proof(&db, BUYER, CHARACTER).await,
        Err(Error::Unavailable)
    ));
    db.exec(
        "UPDATE account_character_feed SET highest_epoch='2',watermark_epoch='2' WHERE id=1",
        &[],
    )
    .await;
    let resync = "UPDATE account_character_snapshots SET projection_epoch='2',projection_revision='1' WHERE account_id=$1::uuid";
    db.exec(resync, &[BUYER]).await;
    // The buyer's new snapshot cannot stand in for the seller's publication.
    assert!(matches!(
        proof(&db, BUYER, CHARACTER).await,
        Err(Error::Unavailable)
    ));
    db.exec(resync, &[SELLER]).await;
    assert_eq!(
        proof(&db, BUYER, CHARACTER).await.unwrap(),
        Ownership::Owner(OwnershipCut {
            account: id(BUYER),
            to_projection_revision: 13,
            ..created(10, 1789999000)
        })
    );
    assert_eq!(
        proof(&db, SELLER, CHARACTER).await.unwrap(),
        Ownership::Former
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_sold_character_history_is_hidden_from_both_sides_of_the_cut() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let now = db_now(&db).await;
    let secs = now / 1000;
    db.account(SELLER, "1", "12").await;
    db.account(BUYER, "1", "20").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    db.character(SELLER, KEPT, WORLD).await;
    let born = (secs - 100).to_string();
    db.create(SELLER, CHARACTER, WORLD, ["9", "12", &born])
        .await;
    db.create(SELLER, KEPT, WORLD, ["5", "12", &born]).await;
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    // Sessions on the sold character before and after the transfer cut, one on
    // the kept character, and one more on the sold character that is stored
    // before the sale but published only after it.
    let (early, late, kept, unpublished) = (
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    for body in [
        login_record(SELLER, CHARACTER, ["12", "9"], 1, early, now - 60_000),
        login_record(SELLER, CHARACTER, ["12", "9"], 2, late, now - 10_000),
        login_record(SELLER, KEPT, ["12", "5"], 3, kept, now - 30_000),
        login_record(SELLER, CHARACTER, ["12", "9"], 4, unpublished, now - 40_000),
    ] {
        let (status, body) = record(&app, &body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    login_watermark(&app, &db, SELLER, 3).await;
    assert_eq!(db.count("SELECT count(*) FROM pd_game_logins").await, 3);
    assert_eq!(history(&db, SELLER).await, vec![late, kept, early]);

    // The sale: its cut falls between the early and the late session.
    db.transfer(
        CHARACTER,
        SELLER,
        BUYER,
        ["10", "12", "13", &(secs - 30).to_string()],
    )
    .await;
    // The seller sees no row of the sold character, before or after the cut;
    // the kept character is unaffected and the page does not fail.
    assert_eq!(history(&db, SELLER).await, vec![kept]);
    // A seller record published after the sale is never promoted.
    login_watermark(&app, &db, SELLER, 4).await;
    assert_eq!(db.count("SELECT count(*) FROM pd_game_logins").await, 3);
    assert_eq!(history(&db, SELLER).await, vec![kept]);

    // The buyer's sessions from before its cut never project; after it they do.
    let (before, after) = (Uuid::now_v7(), Uuid::now_v7());
    for body in [
        login_record(BUYER, CHARACTER, ["13", "10"], 1, before, now - 50_000),
        login_record(BUYER, CHARACTER, ["13", "10"], 2, after, now - 5_000),
    ] {
        let (status, body) = record(&app, &body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    login_watermark(&app, &db, BUYER, 2).await;
    let buyer = history(&db, BUYER).await;
    assert_eq!(buyer, vec![after]);
    for pre_cut in [early, unpublished, before] {
        assert!(!buyer.contains(&pre_cut), "buyer saw pre-cut row {pre_cut}");
    }
    assert_eq!(history(&db, SELLER).await, vec![kept]);

    // A pending transfer leaves ownership unprovable: that character is
    // hidden, the rest of each history stays readable.
    db.pending_transfer(CHARACTER).await;
    assert_eq!(history(&db, SELLER).await, vec![kept]);
    assert!(history(&db, BUYER).await.is_empty());
    db.close().await;
}

#[tokio::test]
async fn postgres_global_feed_invalidation_refuses_admission_and_ownership() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::open().await else {
        return;
    };
    seller(&db).await;
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    let stamina = progress("record-stamina.valid.json");
    assert_eq!(record(&app, &stamina).await.0, StatusCode::OK);
    for update in [
        "UPDATE account_character_feed SET highest_epoch='2',watermark_epoch=NULL,source_authority=NULL,complete_through=NULL,observed_at=NULL WHERE id=1",
        "UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='test',complete_through=0,observed_at=0 WHERE id=1",
        "UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='wrong-source',complete_through=floor(extract(epoch FROM statement_timestamp()))::bigint,observed_at=floor(extract(epoch FROM statement_timestamp()))::bigint WHERE id=1",
    ] {
        db.exec(update, &[]).await;
        assert_eq!(
            record(&app, &stamina).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let mut tx = db.pool.begin().await.unwrap();
        assert!(matches!(
            ownership(&mut tx, uuid(SELLER).unwrap(), uuid(CHARACTER).unwrap()).await,
            Err(Error::Unavailable)
        ));
        tx.rollback().await.unwrap();
    }
    db.close().await;
    eprintln!(
        "PG postgres_global_feed_invalidation_refuses_admission_and_ownership {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_login_baseline_batches_are_complete_atomic_and_allow_other_accounts() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    super::reads::PROMOTION_BATCH_MAX.store(0, std::sync::atomic::Ordering::Relaxed);
    let Some(db) = Db::open().await else {
        return;
    };
    seller(&db).await;
    let other_character = Uuid::now_v7().to_string();
    db.character(BUYER, &other_character, WORLD).await;
    db.baseline(BUYER, &other_character, WORLD, ["9", "19", "20", "1", "3"])
        .await;
    let now: i64 =
        sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp())*1000)::bigint")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let base = progress("record-stamina.valid.json");
    let staging = Store::new(
        db.pool.clone(),
        Arc::new(DbAuthority),
        settings(true).flags(),
    );
    for revision in 1..=257 {
        let event = Uuid::now_v7().to_string();
        let payload = progress("payload-game-login.valid.json")
            .replace("1790000000000", &(now - 1000).to_string())
            .replace("01934f10-7c04-7001-805b-3b1122334413", &event);
        let login = base.replace("\"family\":\"stamina\"", "\"family\":\"game_login\"")
            .replace("\"entity_key\":\"stamina\"", &format!("\"entity_key\":\"{event}\""))
            .replace("\"source_revision\":\"1\"", &format!("\"source_revision\":\"{revision}\""))
            .replace("01934f10-7c04-7001-805b-3b1122334403", &Uuid::now_v7().to_string())
            .replace("\"occurred_at_unix_ms\":\"1790000000000\"", &format!("\"occurred_at_unix_ms\":\"{}\"", now-1000))
            .replace(r#"{"stamina_minutes":2400,"content_revision":"9","build_occurrence_id":"01934f10-7c04-7001-805b-3b1122334411"}"#, &payload);
        // Accumulated delivery spans admission windows; exercise the durable
        // production store without spending a single HTTP minute's budget.
        staging
            .ingest(
                oteryn_internal_api::playerdata::progress(login.as_bytes()).unwrap(),
                TrustedTime {
                    unix_ms: now as u64,
                    uncertainty_ms: 0,
                },
            )
            .await
            .unwrap();
    }
    // Pause the real promoter after it holds its admission locks. A second
    // account must still ingest under the same source authority.
    db.exec("CREATE FUNCTION pause_login_promotion() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.source_revision=1 THEN PERFORM pg_advisory_xact_lock(326787645); END IF; RETURN NEW; END $$", &[]).await;
    db.exec("CREATE TRIGGER pause_login_promotion BEFORE INSERT ON pd_game_logins FOR EACH ROW EXECUTE FUNCTION pause_login_promotion()", &[]).await;
    let mut gate = db.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(326787645)")
        .execute(&mut *gate)
        .await
        .unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .unwrap();
    let watermark = progress("watermark-baseline.valid.json")
        .replace("\"family\":\"stamina\"", "\"family\":\"game_login\"")
        .replace("\"complete_through\":\"1\"", "\"complete_through\":\"257\"")
        .replace("1790000000000", &now.to_string());
    let publishing = {
        let app = app.clone();
        tokio::spawn(async move {
            post(
                &app,
                PROGRESS_SAN,
                http::PROGRESS_WATERMARK_PATH,
                &watermark,
            )
            .await
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND $1=ANY(pg_blocking_pids(pid)) AND locktype='advisory' AND objid=326787645 AND NOT granted)").bind(blocker_pid).fetch_one(&db.pool).await.unwrap();
            if waiting { break; }
            tokio::task::yield_now().await;
        }
    }).await.expect("promoter reached gate");
    assert_eq!(
        db.count("SELECT count(*) FROM pd_game_logins").await,
        0,
        "staging must remain invisible"
    );
    let other = base
        .replace(SELLER, BUYER)
        .replace(CHARACTER, &other_character)
        .replace(
            "\"projection_revision\":\"12\"",
            "\"projection_revision\":\"20\"",
        )
        .replace(
            "01934f10-7c04-7001-805b-3b1122334403",
            &Uuid::now_v7().to_string(),
        );
    let result =
        tokio::time::timeout(std::time::Duration::from_secs(2), record(&app, &other)).await;
    gate.commit().await.unwrap();
    let (status, body) = publishing.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        result.expect("another account must progress").0,
        StatusCode::OK
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_game_logins").await, 257);
    assert_eq!(
        super::reads::PROMOTION_BATCH_MAX.load(std::sync::atomic::Ordering::Relaxed),
        128,
        "the PostgreSQL consumer must materialize bounded batches"
    );
    db.close().await;
    eprintln!(
        "PG postgres_login_baseline_batches_are_complete_atomic_and_allow_other_accounts {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_account_stream_recovery_never_regresses() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::open().await else {
        return;
    };
    db.account(SELLER, "1", "12").await;
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW + 10)), true);
    let w = progress("watermark-baseline.valid.json")
        .replace("\"family\":\"stamina\"", "\"family\":\"game_login\"")
        .replace("\"complete_through\":\"1\"", "\"complete_through\":\"0\"");
    assert_eq!(
        post(&app, PROGRESS_SAN, http::PROGRESS_WATERMARK_PATH, &w)
            .await
            .0,
        StatusCode::OK
    );
    let before: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(s) FROM pd_streams s")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let lower = w
        .replace(
            "\"recovery_generation\":\"3\"",
            "\"recovery_generation\":\"2\"",
        )
        .replace("1790000000000", "1790000000001");
    assert_eq!(
        post(&app, PROGRESS_SAN, http::PROGRESS_WATERMARK_PATH, &lower)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let after: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(s) FROM pd_streams s")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(before, after);
    // Account-scoped records carry no character ownership recovery floor.
    let value = progress("record-stamina.valid.json")
        .replace(&format!("\"character_id\":\"{CHARACTER}\""), "\"character_id\":null")
        .replace(&format!("\"world_id\":\"{WORLD}\""), "\"world_id\":null")
        .replace("\"character_revision\":\"9\"", "\"character_revision\":null")
        .replace("\"projection_revision\":\"12\"", "\"projection_revision\":null")
        .replace("\"family\":\"stamina\"", "\"family\":\"game_login\"")
        .replace("\"entity_key\":\"stamina\"", "\"entity_key\":\"01934f10-7c04-7001-805b-3b1122334413\"")
        .replace(r#"{"stamina_minutes":2400,"content_revision":"9","build_occurrence_id":"01934f10-7c04-7001-805b-3b1122334411"}"#, &progress("payload-game-login.valid.json"));
    let lower_record = value.replace(
        "\"recovery_generation\":\"3\"",
        "\"recovery_generation\":\"2\"",
    );
    assert_eq!(record(&app, &lower_record).await.0, StatusCode::CONFLICT);
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 0);
    // The first watermark fixes this epoch's generation for both delivery paths.
    let higher_record = value.replace(
        r#""recovery_generation":"3""#,
        r#""recovery_generation":"4""#,
    );
    assert_eq!(record(&app, &higher_record).await.0, StatusCode::CONFLICT);
    let higher_watermark = w.replace(
        r#""recovery_generation":"3""#,
        r#""recovery_generation":"4""#,
    );
    assert_eq!(
        post(
            &app,
            PROGRESS_SAN,
            http::PROGRESS_WATERMARK_PATH,
            &higher_watermark
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 0);
    assert_eq!(record(&app, &value).await.0, StatusCode::OK);
    let conflict_record = value.replace("805b-3b1122334403", "805b-3b11223344b3");
    assert_eq!(record(&app, &conflict_record).await.0, StatusCode::CONFLICT);
    assert_eq!(db.count("SELECT count(*) FROM pd_conflicts").await, 1);
    let high: String = sqlx::query_scalar("SELECT recovery_high_water::text FROM pd_streams")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        high, "3",
        "a committed conflict alarm is not accepted recovery evidence"
    );
    assert_eq!(
        post(&app, PROGRESS_SAN, http::PROGRESS_WATERMARK_PATH, &w)
            .await
            .0,
        StatusCode::OK
    );
    db.exec("UPDATE account_character_feed SET highest_epoch='2',watermark_epoch='2',complete_through=floor(extract(epoch FROM statement_timestamp()))::bigint,observed_at=floor(extract(epoch FROM statement_timestamp()))::bigint WHERE id=1", &[]).await;
    db.exec(
        "UPDATE account_character_snapshots SET projection_epoch='2' WHERE account_id=$1::uuid",
        &[SELLER],
    )
    .await;
    let next_epoch = higher_record
        .replace(r#""projection_epoch":"1""#, r#""projection_epoch":"2""#)
        .replace("805b-3b1122334403", "805b-3b11223344b3");
    assert_eq!(record(&app, &next_epoch).await.0, StatusCode::OK);
    db.close().await;
    eprintln!(
        "postgres_account_stream_recovery_never_regresses duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_watermarks_share_the_record_account_budget() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::open().await else {
        return;
    };
    seller(&db).await;
    for mixed in [false, true] {
        let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
        let w = progress("watermark-baseline.valid.json")
            .replace("\"complete_through\":\"1\"", "\"complete_through\":\"0\"");
        for i in 0..60 {
            let (path, body) = if mixed && i % 2 == 1 {
                (
                    http::PROGRESS_RECORD_PATH,
                    progress("record-stamina.valid.json"),
                )
            } else {
                (http::PROGRESS_WATERMARK_PATH, w.clone())
            };
            assert_eq!(
                post(&app, PROGRESS_SAN, path, &body).await.0,
                StatusCode::OK,
                "mixed={mixed} i={i}"
            );
        }
        let mut request = Request::post(http::PROGRESS_WATERMARK_PATH)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, w.len())
            .body(Body::from(w))
            .unwrap();
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(
                Identity::san(PROGRESS_SAN).unwrap(),
            ));
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "60");
    }
    db.close().await;
    eprintln!(
        "postgres_watermarks_share_the_record_account_budget duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_pending_lifecycle_erasure_hides_character_before_worker() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::open().await else {
        return;
    };
    seller(&db).await;
    db.exec("INSERT INTO character_service_states(account_id,character_id,epoch,revision,character_revision,snapshot_json) VALUES($1::uuid,$2::uuid,1,1,'10','{\"lifecycle\":\"DELETED\"}')", &[SELLER, CHARACTER]).await;
    assert_eq!(db.count("SELECT count(*) FROM pd_erasure_jobs").await, 1);
    assert_eq!(db.count("SELECT count(*) FROM pd_deleted_scopes").await, 0);
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    assert_eq!(
        record(&app, &progress("record-stamina.valid.json")).await,
        (
            StatusCode::OK,
            progress("response-character-scope-deleted.json")
        )
    );
    assert_eq!(
        db.count("SELECT count(*) FROM pd_records WHERE payload IS NOT NULL")
            .await,
        0
    );
    db.close().await;
    eprintln!(
        "postgres_pending_lifecycle_erasure_hides_character_before_worker duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_pd2_01_lifecycle_purges_recent_promoted_logins() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    for action in ["close", "delete", "transfer"] {
        let Some(db) = Db::open().await else { return };
        let now = db_now(&db).await;
        db.account(SELLER, "1", "12").await;
        db.account(BUYER, "1", "13").await;
        db.character(SELLER, CHARACTER, WORLD).await;
        db.character(BUYER, KEPT, WORLD).await;
        let born = (now / 1000 - 100).to_string();
        db.create(SELLER, CHARACTER, WORLD, ["9", "12", &born])
            .await;
        db.create(BUYER, KEPT, WORLD, ["5", "13", &born]).await;
        let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
        for (account, character, cut) in
            [(SELLER, CHARACTER, ["12", "9"]), (BUYER, KEPT, ["13", "5"])]
        {
            let body = login_record(account, character, cut, 1, Uuid::now_v7(), now - 1000);
            assert_eq!(record(&app, &body).await.0, StatusCode::OK);
            login_watermark(&app, &db, account, 1).await;
        }
        assert_eq!(db.count("SELECT count(*) FROM pd_game_logins").await, 2);
        match action {
            "close" => db.exec("UPDATE accounts SET status='closed' WHERE id=$1::uuid", &[SELLER]).await,
            "delete" => db.exec("INSERT INTO character_service_states(account_id,character_id,epoch,revision,character_revision,snapshot_json) VALUES($1::uuid,$2::uuid,1,1,'10','{\"lifecycle\":\"DELETED\"}')", &[SELLER, CHARACTER]).await,
            _ => db.transfer(CHARACTER, SELLER, BUYER, ["10", "12", "13", &(now/1000).to_string()]).await,
        }
        if action == "transfer" {
            db.exec("INSERT INTO pd_records(stream_key,source_revision,authority,recovery_generation,record_id,entity_key,character_id,scope_key,kind,occurred_ms,coverage_ms,digest,payload,expires_ms)
                SELECT stream_key,i,authority,recovery_generation,uuidv7()::text,entity_key,character_id,scope_key,kind,occurred_ms,coverage_ms,digest,payload,expires_ms
                FROM pd_records CROSS JOIN generate_series(2,513) i WHERE character_id=$1", &[CHARACTER]).await;
            db.exec("INSERT INTO pd_game_logins SELECT account_id,uuidv7(),character_id,world_id,projection_epoch,recovery_generation,projection_revision,character_revision,i,entered_at,left_at,end_reason,created_at,updated_at FROM pd_game_logins CROSS JOIN generate_series(2,513) i WHERE character_id=$1::uuid",&[CHARACTER]).await;
            crate::retention::Retention(db.pool.clone())
                .expire_batch()
                .await
                .unwrap();
            assert_eq!(
                db.count("SELECT count(*) FROM pd_erasure_jobs").await,
                1,
                "oversized character job completed in one pass"
            );
            // One seller row remains in each table alongside the buyer's row.
            assert_eq!(db.count("SELECT count(*) FROM pd_game_logins").await, 2);
            assert_eq!(
                db.count("SELECT count(*) FROM pd_records WHERE character_id IS NOT NULL")
                    .await,
                2
            );
        }
        crate::retention::Retention(db.pool.clone())
            .expire_batch()
            .await
            .unwrap();
        assert_eq!(db.count("SELECT count(*) FROM pd_erasure_jobs").await, 0);
        assert_eq!(
            db.count("SELECT count(*) FROM pd_game_logins").await,
            1,
            "{action}"
        );
        db.close().await;
    }
    eprintln!(
        "postgres_pd2_01_lifecycle_purges_recent_promoted_logins duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_pd2_02_return_transfer_admits_only_new_ownership_cut() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::open().await else { return };
    let now = db_now(&db).await;
    db.account(SELLER, "1", "12").await;
    db.account(BUYER, "1", "13").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    db.create(
        SELLER,
        CHARACTER,
        WORLD,
        ["9", "12", &(now / 1000 - 100).to_string()],
    )
    .await;
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let old = login_record(
        SELLER,
        CHARACTER,
        ["12", "9"],
        1,
        Uuid::now_v7(),
        now - 60_000,
    );
    assert_eq!(record(&app, &old).await.0, StatusCode::OK);
    login_watermark(&app, &db, SELLER, 1).await;
    db.transfer(
        CHARACTER,
        SELLER,
        BUYER,
        ["10", "12", "13", &(now / 1000 - 30).to_string()],
    )
    .await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    db.transfer(
        CHARACTER,
        BUYER,
        SELLER,
        ["11", "13", "14", &(now / 1000 - 10).to_string()],
    )
    .await;
    db.exec("UPDATE account_character_snapshots SET projection_revision=CASE WHEN account_id=$1::uuid THEN '14' ELSE '13' END", &[SELLER]).await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(record(&app, &old).await.0, StatusCode::CONFLICT);
    let event = Uuid::now_v7();
    let fresh = login_record(SELLER, CHARACTER, ["14", "11"], 2, event, now - 1000);
    assert_eq!(record(&app, &fresh).await.0, StatusCode::OK);
    login_watermark(&app, &db, SELLER, 2).await;
    assert_eq!(history(&db, SELLER).await, vec![event]);
    // A revision from the first period contradicts a timestamp in the current cut.
    let retained = Uuid::now_v7().to_string();
    db.exec(
        "INSERT INTO pd_game_logins(account_id,login_event_id,character_id,world_id,
            projection_epoch,recovery_generation,projection_revision,character_revision,
            source_revision,entered_at,left_at,end_reason)
         SELECT account_id,$2::uuid,character_id,world_id,projection_epoch,recovery_generation,
                projection_revision,9,source_revision,entered_at,left_at,end_reason
         FROM pd_game_logins WHERE login_event_id=$1::uuid",
        &[&event.to_string(), &retained],
    )
    .await;
    assert!(matches!(
        login_reader(&db).history(id(SELLER)).await,
        Err(crate::logins::Error::Unavailable)
    ));
    // The time boundary hides the retained row once it belongs to the prior period.
    db.exec(
        "UPDATE pd_game_logins SET entered_at=entered_at-60000,left_at=left_at-60000
         WHERE login_event_id=$1::uuid",
        &[&retained],
    )
    .await;
    assert_eq!(history(&db, SELLER).await, vec![event]);
    db.exec(
        "INSERT INTO pd_erasure_jobs(account_id,character_id,closed_revision) VALUES ($1,$2,10)",
        &[SELLER, CHARACTER],
    )
    .await;
    assert_eq!(history(&db, SELLER).await, vec![event]);
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(history(&db, SELLER).await, vec![event]);
    db.exec(
        "INSERT INTO pd_erasure_jobs(account_id,character_id) VALUES ($1,$2)",
        &[SELLER, CHARACTER],
    )
    .await;
    assert!(history(&db, SELLER).await.is_empty());
    db.exec(
        "DELETE FROM pd_erasure_jobs WHERE account_id=$1 AND character_id=$2 AND closed_revision IS NULL",
        &[SELLER, CHARACTER],
    )
    .await;
    // The G-10 read adapter must likewise reach the current cut, not a stale
    // tombstone. Baseline verification still refuses access independently.
    let mut conn = db.pool.acquire().await.unwrap();
    let evidence = JournalEvidence {
        source: ITEMS_AUTHORITY.into(),
    };
    assert!(
        evidence
            .resolve(
                &mut conn,
                id(SELLER),
                id(WORLD),
                Some(id(CHARACTER)),
                "ITEMS"
            )
            .await
            .is_ok()
    );
    drop(conn);
    db.exec(
        "UPDATE pd_game_logins SET projection_revision=15 WHERE login_event_id=$1::uuid",
        &[&event.to_string()],
    )
    .await;
    assert!(matches!(
        login_reader(&db).history(id(SELLER)).await,
        Err(crate::logins::Error::Unavailable)
    ));
    db.close().await;
    eprintln!(
        "postgres_pd2_02_return_transfer_admits_only_new_ownership_cut duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_pd2_04_hidden_final_page_refuses_stale_empty_history() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::open().await else { return };
    let now = db_now(&db).await;
    db.account(SELLER, "1", "12").await;
    db.account(BUYER, "1", "13").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    db.create(
        SELLER,
        CHARACTER,
        WORLD,
        ["9", "12", &(now / 1000 - 100).to_string()],
    )
    .await;
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let body = login_record(
        SELLER,
        CHARACTER,
        ["12", "9"],
        1,
        Uuid::now_v7(),
        now - 1000,
    );
    assert_eq!(record(&app, &body).await.0, StatusCode::OK);
    login_watermark(&app, &db, SELLER, 1).await;
    db.transfer(
        CHARACTER,
        SELLER,
        BUYER,
        ["10", "12", "13", &(now / 1000).to_string()],
    )
    .await;
    db.exec("UPDATE pd_streams SET observed_ms=(extract(epoch FROM clock_timestamp())*1000)::bigint-11000", &[]).await;
    let logins = crate::logins::Logins {
        pool: db.pool.clone(),
        flags: crate::logins::Flags {
            progress_ingest_enabled: true,
            progress_read_enabled: true,
            game_login_history_enabled: true,
        },
        authority: Arc::new(JournalLoginAuthority {
            source: PROGRESS_AUTHORITY.into(),
        }),
    };
    assert!(matches!(
        logins.history(id(SELLER)).await,
        Err(crate::logins::Error::Unavailable)
    ));
    let layer = oteryn_web::session::SessionLayer::new(db.pool.clone());
    let routes = crate::logins::web::router(logins, layer.clone()).merge(
        Router::new()
            .route(
                "/test-login",
                axum::routing::get(
                    |axum::Extension(session): axum::Extension<
                        oteryn_web::session::BrowserSession,
                    >| async move {
                        oteryn_web::session::rotate(
                            &session,
                            oteryn_web::session::PrivilegeChange::Login(id(SELLER)),
                        )
                        .await
                        .unwrap();
                        StatusCode::NO_CONTENT
                    },
                ),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                layer,
                oteryn_web::session::middleware,
            )),
    );
    let response = routes
        .clone()
        .oneshot(Request::get("/test-login").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    for path in [
        "/account/game-logins",
        "/en/account/game-logins",
        "/pl/account/game-logins",
    ] {
        let response = routes
            .clone()
            .oneshot(
                Request::get(path)
                    .header("cookie", cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
    db.close().await;
    eprintln!(
        "postgres_pd2_04_hidden_final_page_refuses_stale_empty_history duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_pd2_05_erasure_keeps_only_minimal_replay_records() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    for character_only in [true, false] {
        let Some(db) = Db::open().await else { return };
        seller(&db).await;
        let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
        let body = progress("record-stamina.valid.json");
        let accepted = record(&app, &body).await;
        assert_eq!(accepted.0, StatusCode::OK);
        let digest: Vec<u8> = sqlx::query_scalar("SELECT digest FROM pd_records")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        if character_only {
            db.exec(
                "INSERT INTO pd_erasure_jobs(account_id,character_id) VALUES($1,$2)",
                &[SELLER, CHARACTER],
            )
            .await;
        } else {
            db.exec(
                "UPDATE accounts SET status='closed' WHERE id=$1::uuid",
                &[SELLER],
            )
            .await;
        }
        crate::retention::Retention(db.pool.clone())
            .expire_batch()
            .await
            .unwrap();
        assert_eq!(db.count("SELECT count(*) FROM pd_records WHERE payload IS NOT NULL OR entity_key<>'' OR occurred_ms<>0 OR coverage_ms<>0 OR scope_key<>'' OR character_id IS NOT NULL").await, 0);
        let retained: Vec<u8> = sqlx::query_scalar("SELECT digest FROM pd_records")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(digest, retained);
        if character_only {
            assert_eq!(record(&app, &body).await, accepted);
        } else {
            assert_eq!(record(&app, &body).await.0, StatusCode::CONFLICT);
        }
        db.close().await;
    }
    eprintln!(
        "postgres_pd2_05_erasure_keeps_only_minimal_replay_records duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_pd2_02_upgrade_recovers_acknowledged_transfer_purges() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::open().await else { return };
    let now = db_now(&db).await;
    db.account(SELLER, "1", "12").await;
    db.account(BUYER, "1", "13").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    db.create(
        SELLER,
        CHARACTER,
        WORLD,
        ["9", "12", &(now / 1000 - 100).to_string()],
    )
    .await;
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let old = login_record(
        SELLER,
        CHARACTER,
        ["12", "9"],
        1,
        Uuid::now_v7(),
        now - 60_000,
    );
    assert_eq!(record(&app, &old).await.0, StatusCode::OK);
    login_watermark(&app, &db, SELLER, 1).await;
    db.transfer(
        CHARACTER,
        SELLER,
        BUYER,
        ["10", "12", "13", &(now / 1000 - 30).to_string()],
    )
    .await;
    // Reproduce the pre-upgrade worker's durable tombstone and acknowledged
    // handoff, with the recent login projection still present.
    let store = Store::new(
        db.pool.clone(),
        Arc::new(crate::store::UnavailableAuthority),
        crate::store::Flags::default(),
    );
    store
        .erase_character(
            SELLER,
            CHARACTER,
            TrustedTime {
                unix_ms: now as u64,
                uncertainty_ms: 0,
            },
        )
        .await
        .unwrap();
    db.exec("DELETE FROM pd_erasure_jobs", &[]).await;
    db.exec(
        "ALTER TABLE pd_erasure_jobs DROP COLUMN closed_revision",
        &[],
    )
    .await;
    db.exec(
        "ALTER TABLE pd_deleted_scopes DROP COLUMN closed_revision",
        &[],
    )
    .await;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261115120004_fix_a2-03-playerdata_ownership.sql"
    ))
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        db.count("SELECT count(*) FROM pd_erasure_jobs WHERE closed_revision=10")
            .await,
        1
    );
    db.transfer(
        CHARACTER,
        BUYER,
        SELLER,
        ["11", "13", "14", &(now / 1000 - 10).to_string()],
    )
    .await;
    db.exec(
        "UPDATE account_character_snapshots SET projection_revision='14' WHERE account_id=$1::uuid",
        &[SELLER],
    )
    .await;
    let event = Uuid::now_v7();
    let fresh = login_record(SELLER, CHARACTER, ["14", "11"], 2, event, now - 1000);
    assert_eq!(
        record(&app, &fresh).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(db.count("SELECT count(*) FROM pd_game_logins").await, 0);
    assert_eq!(record(&app, &fresh).await.0, StatusCode::OK);
    login_watermark(&app, &db, SELLER, 2).await;
    assert_eq!(history(&db, SELLER).await, vec![event]);
    assert_eq!(record(&app, &old).await.0, StatusCode::CONFLICT);
    db.close().await;
    eprintln!(
        "postgres_pd2_02_upgrade_recovers_acknowledged_transfer_purges duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn round3_journal_admission_waits_for_restore_before_publication() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open().await.expect("test database required");
    db.account(SELLER, "1", "1").await;
    let mut disposition = db.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
        .execute(&mut *disposition)
        .await
        .unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *disposition)
        .await
        .unwrap();
    let pool = db.pool.clone();
    let admission = tokio::spawn(async move {
        let mut tx = pool.begin().await.unwrap();
        let scope = Scope {
            authority: "test".into(),
            account: SELLER.into(),
            world: None,
            character: None,
            character_revision: None,
            projection_revision: None,
            from_projection_revision: None,
            epoch: None,
            recovery: "0".into(),
            family: "ITEMS".into(),
        };
        assert!(matches!(admit(&mut tx, &scope).await, Ok(Admission::Owner)));
        tx.commit().await.unwrap();
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("admission did not reach the restore fence");
    // The staff disposition locks its account and publication in this order.
    sqlx::query("SELECT id FROM accounts WHERE id=$1::text::uuid FOR SHARE")
        .bind(SELLER)
        .execute(&mut *disposition)
        .await
        .unwrap();
    let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(22_005_160_000_i64)
        .fetch_one(&mut *disposition)
        .await
        .unwrap();
    disposition.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), admission)
        .await
        .expect("admission did not finish after the restore fence was released")
        .unwrap();
    assert!(
        available,
        "the admission held publication while waiting for the staff disposition"
    );
    db.close().await;
}

#[tokio::test]
async fn drc_creation_account_precedes_admission_issuance_fence() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    db.account(SELLER, "1", "1").await;
    let account = Uuid::parse_str(SELLER).unwrap();
    // Retain exactly the existing-account lock used by create_web::submit.
    let mut creation = db.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(account)
        .execute(&mut *creation)
        .await
        .unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *creation)
        .await
        .unwrap();
    let pool = db.pool.clone();
    let admission = tokio::spawn(async move {
        let mut tx = pool.begin().await.unwrap();
        let scope = Scope {
            authority: "test".into(),
            account: account.to_string(),
            world: None,
            character: None,
            character_revision: None,
            projection_revision: None,
            from_projection_revision: None,
            epoch: None,
            recovery: "0".into(),
            family: "ITEMS".into(),
        };
        admit(&mut tx, &scope).await.unwrap();
        tx.commit().await.unwrap();
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid)))").bind(blocker).fetch_one(&db.pool).await.unwrap();
            if waiting { break }
            tokio::task::yield_now().await;
        }
    }).await.expect("admission never reached the creation account lock");
    // Creation must be able to publish while admission waits for its account.
    let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(22005160000)")
        .fetch_one(&mut *creation)
        .await
        .unwrap();
    creation.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), admission)
        .await
        .expect("admission did not finish after creation")
        .unwrap();
    assert!(
        available,
        "admission retained issuance before account, deadlocking character creation"
    );
    db.close().await;
}

#[tokio::test]
async fn dr5_creation_account_precedes_session_issuance_fence() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    db.account(SELLER, "1", "1").await;
    let account = Uuid::parse_str(SELLER).unwrap();
    // Retain exactly the existing-account lock used by create_web::submit.
    let mut creation = db.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(account)
        .execute(&mut *creation)
        .await
        .unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *creation)
        .await
        .unwrap();
    let pool = db.pool.clone();
    let admission = tokio::spawn(async move {
        let mut tx = pool.begin().await.unwrap();
        session_fence(&mut tx, account).await.unwrap();
        tx.commit().await.unwrap();
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid)))").bind(blocker).fetch_one(&db.pool).await.unwrap();
            if waiting { break }
            tokio::task::yield_now().await;
        }
    }).await.expect("admission never reached the creation account lock");
    // Creation must be able to publish while admission waits for its account.
    let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(22005160000)")
        .fetch_one(&mut *creation)
        .await
        .unwrap();
    creation.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), admission)
        .await
        .expect("admission did not finish after creation")
        .unwrap();
    assert!(
        available,
        "G-9 session admission retained issuance before account, deadlocking character creation"
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_a3_scrubbed_remove_publication() {
    let started = std::time::Instant::now();
    let Some(db) = Db::open().await else { return };
    let now = db_now(&db).await;
    let retained = Uuid::now_v7().to_string();
    db.account(SELLER, "1", "12").await;
    for character in [CHARACTER, retained.as_str()] {
        db.character(SELLER, character, WORLD).await;
        db.create(
            SELLER,
            character,
            WORLD,
            ["9", "12", &(now / 1000 - 100).to_string()],
        )
        .await;
    }
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let upsert = login_record(
        SELLER,
        CHARACTER,
        ["12", "9"],
        1,
        Uuid::now_v7(),
        now - 1000,
    );
    let remove = format!(
        "{}null}}",
        upsert
            .split_once("\"payload\":")
            .unwrap()
            .0
            .replace("UPSERT", "REMOVE")
            + "\"payload\":"
    );
    assert_eq!(record(&app, &remove).await.0, StatusCode::OK);
    Store::new(
        db.pool.clone(),
        Arc::new(crate::store::UnavailableAuthority),
        crate::store::Flags::default(),
    )
    .erase_character(
        SELLER,
        CHARACTER,
        TrustedTime {
            unix_ms: now as u64,
            uncertainty_ms: 0,
        },
    )
    .await
    .unwrap();
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    let event = Uuid::now_v7();
    assert_eq!(
        record(
            &app,
            &login_record(SELLER, &retained, ["12", "9"], 2, event, now - 500)
        )
        .await
        .0,
        StatusCode::OK
    );
    login_watermark(&app, &db, SELLER, 2).await;
    assert_eq!(history(&db, SELLER).await, vec![event]);
    let upsert = login_record(SELLER, &retained, ["12", "9"], 3, event, now);
    let remove = format!(
        "{}null}}",
        upsert
            .split_once("\"payload\":")
            .unwrap()
            .0
            .replace("UPSERT", "REMOVE")
            + "\"payload\":"
    );
    assert_eq!(record(&app, &remove).await.0, StatusCode::OK);
    login_watermark(&app, &db, SELLER, 3).await;
    assert!(history(&db, SELLER).await.is_empty());
    db.close().await;
    eprintln!(
        "postgres_a3_scrubbed_remove_publication duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_g9_returned_owner_honors_transfer_tombstone_cutoff() {
    let db = Db::open().await.unwrap();
    seller(&db).await;
    db.transfer(CHARACTER, SELLER, BUYER, ["10", "12", "13", "1789999000"])
        .await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    let cut: String = sqlx::query_scalar(
        "SELECT closed_revision::text FROM pd_deleted_scopes WHERE scope_digest=$1",
    )
    .bind(crate::store::scope_digest(SELLER, Some(CHARACTER)))
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(cut, "10");
    db.transfer(CHARACTER, BUYER, SELLER, ["11", "13", "12", "1789999100"])
        .await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    let (app, body) = session_fixture(&db, 11).await;
    let send = |body: String| {
        let app = app.clone();
        async move {
            post(
                &app,
                "sessions.oteryn.internal",
                crate::sessions::RECORDS,
                &body,
            )
            .await
            .0
        }
    };
    assert_eq!(
        send(body.clone()).await,
        StatusCode::OK,
        "returned owner must ingest beyond the transfer tombstone cutoff"
    );
    for revision in ["9", "10"] {
        assert_eq!(
            send(body.replace(
                r#""character_revision":"11""#,
                &format!(r#""character_revision":"{revision}""#)
            ))
            .await,
            StatusCode::CONFLICT
        );
    }
    sqlx::query(
        "INSERT INTO pd_deleted_scopes(scope_digest,deleted_ms,expires_ms) VALUES($1,0,9223372036854775807)",
    )
    .bind(crate::store::scope_digest(SELLER, None))
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(send(body).await, StatusCode::CONFLICT);
    db.close().await;
}

async fn session_fixture(db: &Db, revision: u64) -> (axum::Router, String) {
    session_fixture_with_replay(db, revision, false).await
}

async fn session_fixture_with_replay(
    db: &Db,
    revision: u64,
    commands: bool,
) -> (axum::Router, String) {
    let generation = "019a5000-0000-7000-8000-000000000001";
    db.exec("INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted,recovery_generation) VALUES('game.test',$1::uuid,$2::uuid,true,3)", &[SELLER, generation]).await;
    for key in ["vocation:knight", "place:cave", "item:ruby"] {
        db.exec(
            "INSERT INTO pd_g9_catalogue_keys VALUES('game.test','fixture.v1',$1)",
            &[key],
        )
        .await;
    }
    let app = session_router(db.pool.clone(), true, commands);
    let doc = fixture("..", "OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md");
    let golden = doc
        .lines()
        .find(|line| {
            line.starts_with(r#"{"contract_version":1,"operation":"PublishGameJournalRecordV1""#)
                && line.contains(r#""record_kind":"HUNT_SEGMENT""#)
        })
        .unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let body = golden
        .replace("019a5000-0000-7000-8000-000000000002", SELLER)
        .replace("019a5000-0000-7000-8000-000000000005", CHARACTER)
        .replace("019a5000-0000-7000-8000-000000000006", WORLD)
        .replace(
            r#""character_revision":"1""#,
            &format!(r#""character_revision":"{revision}""#),
        )
        .replace("1793836800", &(now - 60).to_string())
        .replace("1793836860", &now.to_string());
    (app, body)
}

fn session_router(pool: PgPool, ingest: bool, commands: bool) -> Router {
    let identities = IdentityMap::new(vec![Binding {
        identity: Identity::san("sessions.oteryn.internal").unwrap(),
        group: crate::sessions::GROUP.into(),
    }])
    .unwrap();
    crate::sessions::router_with_party(
        pool,
        crate::sessions::Settings {
            ingest,
            commands,
            source: "game.test".into(),
        },
        Arc::new(identities),
        true,
    )
}

async fn publish_segment(app: &axum::Router, body: &str) -> StatusCode {
    post(
        app,
        "sessions.oteryn.internal",
        crate::sessions::RECORDS,
        body,
    )
    .await
    .0
}

fn next_segment(body: &str) -> String {
    body.replace(r#""source_revision":"1""#, r#""source_revision":"2""#)
        .replace(
            "019a5000-0000-7000-8000-000000000003",
            &Uuid::now_v7().to_string(),
        )
        .replace(
            "019a5000-0000-7000-8000-000000000004",
            &Uuid::now_v7().to_string(),
        )
        .replace(r#""rare_drop_count":1"#, r#""rare_drop_count":0"#)
}

#[tokio::test]
async fn postgres_g9_ingest_waits_for_restore_disposition_and_commits() {
    use oteryn_characters::restore::operator::{Decision, Operator, Recorded};
    use std::time::Duration;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    let (app, first) = session_fixture_with_replay(&db, 9, true).await;
    assert_eq!(publish_segment(&app, &first).await, StatusCode::OK);
    let second = next_segment(&first);
    assert_eq!(
        publish_segment(&session_router(db.pool.clone(), false, false), &second).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        post(&app, ITEMS_SAN, crate::sessions::RECORDS, &second)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        publish_segment(
            &app,
            &second.replace(r#""source_revision":"2""#, r#""source_revision":"x""#)
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_records").await, 1);

    sqlx::raw_sql(
        "INSERT INTO roles (key) VALUES ('g9_restore_operator');
         INSERT INTO role_permissions (role_id, permission)
         SELECT id, permission FROM roles CROSS JOIN unnest(ARRAY['admin.access','game.player.manage']) permission
         WHERE key='g9_restore_operator';
         INSERT INTO character_restore_queue (reason,restore_event_id)
         VALUES ('character_authority.restore_notice_exchange_unavailable',uuidv7());",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    db.exec(
        "INSERT INTO account_roles (account_id, role_id)
         SELECT $1::uuid, id FROM roles WHERE key='g9_restore_operator'",
        &[BUYER],
    )
    .await;
    let operator = Operator::new(db.pool.clone(), true);
    let actor = id(BUYER);
    let review = operator.inspect(actor, 0, 1).await.unwrap().remove(0);

    // Pause the disposition after it locks restore and before it requests issuance.
    let mut pause = db.pool.begin().await.unwrap();
    let blocker: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(actor)
            .fetch_one(&mut *pause)
            .await
            .unwrap();
    let disposition = tokio::spawn(async move {
        operator
            .record(actor, review.id, &review.version, Decision::Retain)
            .await
    });
    let restore_holder = restore_test_waiter(&db.pool, blocker).await;
    let sent = second.clone();
    let ingest = tokio::spawn(async move { publish_segment(&app, &sent).await });
    restore_test_waiter(&db.pool, restore_holder).await;
    let issuance_free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(22005160000)")
        .fetch_one(&mut *pause)
        .await
        .unwrap();
    pause.rollback().await.unwrap();

    let (disposition, ingest) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(disposition, ingest)
    })
    .await
    .expect("disposition and ingest did not finish");
    let disposition = disposition.unwrap();
    let accepted = ingest.unwrap();
    assert!(
        issuance_free && matches!(disposition, Ok(Recorded::Applied)) && accepted == StatusCode::OK,
        "issuance free during restore wait: {issuance_free}; disposition: {disposition:?}; ingest: {accepted}"
    );

    let reopened = PgPool::connect_with(
        db.pool
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", &db.schema)]),
    )
    .await
    .unwrap();
    let restarted = session_router(reopened.clone(), true, true);
    assert_eq!(publish_segment(&restarted, &second).await, accepted);
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_records").await, 2);
    assert_eq!(
        db.count("SELECT stored_through::bigint FROM pd_g9_streams")
            .await,
        2
    );
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_dispositions WHERE decision='retain'")
            .await,
        1
    );
    reopened.close().await;
    db.close().await;
}

#[tokio::test]
async fn postgres_g9_gap_replay_intent_is_immutable_and_bounded() {
    use crate::sessions::COMMANDS;
    use sha2::{Digest, Sha256};

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let (app, first) = session_fixture_with_replay(&db, 9, true).await;
    let san = "sessions.oteryn.internal";
    let pending = r#"{"contract_version":1,"operation":"ListPendingGameJournalCommandsV1","source_authority":"game.test","after_source_revision":"0","after_operation_id":"00000000-0000-0000-0000-000000000000","max_entries":32}"#;
    let empty = r#"{"contract_version":1,"entries":[]}"#;
    let second = next_segment(&first);
    let third =
        next_segment(&first).replace(r#""source_revision":"2""#, r#""source_revision":"3""#);

    assert_eq!(
        across_restore(&db.pool, id(SELLER), publish_segment(&app, &first)).await,
        StatusCode::OK
    );
    assert_eq!(publish_segment(&app, "{}").await, StatusCode::BAD_REQUEST);
    assert_eq!(
        post(&app, san, COMMANDS[0], pending).await,
        (StatusCode::OK, empty.into())
    );
    let (staged, retried) =
        tokio::join!(publish_segment(&app, &third), publish_segment(&app, &third),);
    assert_eq!((staged, retried), (StatusCode::OK, StatusCode::OK));
    assert_eq!(
        db.count("SELECT stored_through::bigint FROM pd_g9_streams")
            .await,
        1
    );
    let (status, page) = post(&app, san, COMMANDS[0], pending).await;
    assert_eq!(status, StatusCode::OK);
    let page: serde_json::Value = serde_json::from_str(&page).unwrap();
    let entries = page["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    let op = entries[0]["operation_id"].as_str().unwrap();
    assert_eq!(entries[0]["source_revision"], "1");

    let read = format!(
        r#"{{"contract_version":1,"operation":"ReadGameJournalCommandIntentV1","source_authority":"game.test","issuer_authority":"OTERYN_PLATFORM_GAME_JOURNAL","operation_id":"{op}"}}"#
    );
    let (status, raw) = post(&app, san, COMMANDS[1], &read).await;
    assert_eq!(status, StatusCode::OK);
    oteryn_internal_api::playerdata::sessions::intent(raw.as_bytes()).unwrap();
    let intent: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let generation = "019a5000-0000-7000-8000-000000000001";
    let issued = intent["issued_at"]
        .as_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let golden = fixture("..", "OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md");
    let expected = golden
        .lines()
        .find(|line| {
            line.starts_with('{') && line.contains(r#""command":"ReplayGameJournalRecords""#)
        })
        .unwrap()
        .replace("019a5000-0000-7000-8000-000000000009", op)
        .replace("019a5000-0000-7000-8000-000000000002", SELLER)
        .replace(r#""from_revision":"1""#, r#""from_revision":"2""#)
        .replace("1793836900", &issued.to_string())
        .replace("1793837200", &(issued + 300).to_string());
    assert_eq!(intent["stream_generation"], generation);
    assert_eq!(raw, expected);

    assert_eq!(
        across_restore(&db.pool, id(SELLER), publish_segment(&app, &third)).await,
        StatusCode::OK
    );
    let (retry_a, retry_b) =
        tokio::join!(publish_segment(&app, &third), publish_segment(&app, &third),);
    assert_eq!((retry_a, retry_b), (StatusCode::OK, StatusCode::OK));
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_commands").await, 1);
    assert_eq!(
        post(&app, san, COMMANDS[1], &read).await,
        (StatusCode::OK, raw.clone())
    );

    let digest = hex::encode(Sha256::digest(raw.as_bytes()));
    let receipt = format!(
        r#"{{"contract_version":1,"operation":"PublishGameJournalCommandReceiptV1","source_authority":"game.test","issuer_authority":"OTERYN_PLATFORM_GAME_JOURNAL","operation_id":"{op}","binding_digest":"{digest}","outcome":"COMMITTED","result_code":"JOURNAL_REPLAY_QUEUED","decided_at":"{issued}"}}"#
    );
    assert_eq!(
        post(&app, san, COMMANDS[2], &receipt).await.0,
        StatusCode::OK
    );
    assert_eq!(
        db.count("SELECT stored_through::bigint FROM pd_g9_streams")
            .await,
        1
    );

    let far = next_segment(&first).replace(
        r#""source_revision":"2""#,
        r#""source_revision":"18446744073709551615""#,
    );
    assert_eq!(publish_segment(&app, &far).await, StatusCode::OK);
    assert_eq!(
        post(&app, san, COMMANDS[0], pending).await,
        (StatusCode::OK, empty.into())
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_commands").await, 1);

    assert_eq!(publish_segment(&app, &second).await, StatusCode::OK);
    let next: (String, Vec<u8>) = sqlx::query_as(
        "SELECT source_revision::text,intent FROM pd_g9_commands ORDER BY source_revision DESC LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(next.0, "2");
    let next: serde_json::Value = serde_json::from_slice(&next.1).unwrap();
    assert_eq!(next["from_revision"], "4");
    assert_eq!(next["through_revision"], "10003");
    assert_ne!(next["operation_id"], op);
    db.close().await;
}

#[tokio::test]
async fn postgres_g9_gap_replay_uses_proven_retention_floor() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let (app, first) = session_fixture_with_replay(&db, 9, true).await;
    let first = first.replace(r#""rare_drop_count":1"#, r#""rare_drop_count":0"#);
    assert_eq!(publish_segment(&app, &first).await, StatusCode::OK);
    db.exec(
        "UPDATE pd_g9_records SET canonical_bytes=NULL,record=NULL,expires_at=0,purged_at=1",
        &[],
    )
    .await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_records").await, 0);
    assert_eq!(
        db.count("SELECT retention_floor::bigint FROM pd_g9_streams")
            .await,
        1
    );

    let third =
        next_segment(&first).replace(r#""source_revision":"2""#, r#""source_revision":"3""#);
    assert_eq!(publish_segment(&app, &third).await, StatusCode::OK);
    let raw: Option<Vec<u8>> = sqlx::query_scalar("SELECT intent FROM pd_g9_commands")
        .fetch_optional(&db.pool)
        .await
        .unwrap();
    assert!(
        raw.is_some(),
        "a proven retention floor still anchors replay"
    );
    let intent: serde_json::Value = serde_json::from_slice(&raw.unwrap()).unwrap();
    assert_eq!(intent["from_revision"], "2");
    assert_eq!(intent["through_revision"], "2");
    db.close().await;
}

#[tokio::test]
async fn postgres_g9_gap_replay_respects_ingest_fences() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let (app, first) = session_fixture_with_replay(&db, 9, true).await;
    let second = next_segment(&first);
    let fourth =
        next_segment(&first).replace(r#""source_revision":"2""#, r#""source_revision":"4""#);
    assert_eq!(publish_segment(&app, &first).await, StatusCode::OK);
    assert_eq!(publish_segment(&app, &second).await, StatusCode::OK);
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_commands").await, 0);

    db.exec("UPDATE pd_g9_streams SET admitted=false", &[])
        .await;
    assert_eq!(publish_segment(&app, &fourth).await, StatusCode::CONFLICT);
    db.exec("UPDATE pd_g9_streams SET admitted=true", &[]).await;
    db.exec("INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation,acknowledged_at) VALUES(uuidv7(),'{}','00000000000000000004',now())", &[]).await;
    assert_eq!(publish_segment(&app, &fourth).await, StatusCode::CONFLICT);
    db.exec("DELETE FROM character_restore_notices", &[]).await;

    db.exec(
        "INSERT INTO pd_erasure_jobs(account_id,character_id) VALUES($1,$2)",
        &[SELLER, CHARACTER],
    )
    .await;
    assert_eq!(publish_segment(&app, &fourth).await, StatusCode::CONFLICT);
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(db.count("SELECT count(*) FROM pd_erasure_jobs").await, 0);
    assert_eq!(publish_segment(&app, &fourth).await, StatusCode::CONFLICT);
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_commands").await, 0);
    db.close().await;
}

#[tokio::test]
async fn postgres_g9_gap_replay_flag_off_stages_records_only() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let (app, first) = session_fixture(&db, 9).await;
    let third =
        next_segment(&first).replace(r#""source_revision":"2""#, r#""source_revision":"3""#);
    assert_eq!(publish_segment(&app, &first).await, StatusCode::OK);
    assert_eq!(publish_segment(&app, &third).await, StatusCode::OK);
    assert_eq!(
        db.count("SELECT stored_through::bigint FROM pd_g9_streams")
            .await,
        1
    );
    assert_eq!(
        db.count("SELECT highest_seen::bigint FROM pd_g9_streams")
            .await,
        3
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_commands").await, 0);
    db.close().await;
}

#[tokio::test]
async fn retention_unapplied_floor_blocks_next_segment() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let (app, body) = session_fixture(&db, 9).await;
    assert_eq!(publish_segment(&app, &body).await, StatusCode::OK);
    db.exec("UPDATE pd_g9_records SET expires_at=0,purged_at=0", &[])
        .await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(
        publish_segment(&app, &next_segment(&body)).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let applied: String = sqlx::query_scalar("SELECT applied_through::text FROM pd_g9_streams")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(applied, "0");
    db.close().await;
}

#[tokio::test]
async fn retention_digest_retry_preserves_stream() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let (app, body) = session_fixture(&db, 9).await;
    assert_eq!(publish_segment(&app, &body).await, StatusCode::OK);
    db.exec("UPDATE pd_g9_records SET expires_at=0", &[]).await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(publish_segment(&app, &body).await, StatusCode::CONFLICT);
    assert_eq!(
        publish_segment(&app, &next_segment(&body)).await,
        StatusCode::OK
    );
    db.close().await;
}

#[tokio::test]
async fn r7_items_recovery_matches_cut() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    let (account, world, character) = (
        "019a0000-0000-7000-8000-000000000001",
        "019a0000-0000-7000-8000-000000000002",
        "019a0000-0000-7000-8000-000000000003",
    );
    db.account(account, "1", "1").await;
    db.character(account, character, world).await;
    let app = app(&db, Arc::new(FixedClock(ITEMS_NOW)), true);
    let begin = items("record-items-begin.valid.json");
    db.create_at_generation(account, character, world, ["1", "1", "1789999000"], "1")
        .await;
    let newer = begin.replace(
        r#""recovery_generation":"1""#,
        r#""recovery_generation":"2""#,
    );
    assert_eq!(
        post(&app, ITEMS_SAN, http::RECORDS_PATH, &newer).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 0);
    db.close().await;
}

#[tokio::test]
async fn r7_generation_requires_restore() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    db.exec("INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation,acknowledged_at) VALUES(gen_random_uuid(),'{}','00000000000000000003',now())",&[]).await;
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    assert_eq!(
        record(
            &app,
            &progress("record-stamina.valid.json").replace(
                r#""recovery_generation":"3""#,
                r#""recovery_generation":"4""#
            )
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 0);
    assert_eq!(db.count("SELECT count(*) FROM pd_streams").await, 0);
    assert_eq!(
        record(&app, &progress("record-stamina.valid.json")).await.0,
        StatusCode::OK
    );
    db.close().await;
}

#[tokio::test]
async fn r7_invalid_seller_snapshot() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    db.transfer(CHARACTER, SELLER, BUYER, ["10", "12", "13", "1789999000"])
        .await;
    db.exec(
        "UPDATE account_character_snapshots SET invalid=true WHERE account_id=$1::uuid",
        &[SELLER],
    )
    .await;
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    assert_eq!(
        record(&app, &buyer_stamina()).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 0);
    db.close().await;
}

#[tokio::test]
async fn r7_returned_owner_pending_purge() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    db.transfer(CHARACTER, SELLER, BUYER, ["10", "12", "13", "1789999000"])
        .await;
    db.transfer(CHARACTER, BUYER, SELLER, ["11", "13", "14", "1789999001"])
        .await;
    assert!(db.count("SELECT count(*) FROM pd_erasure_jobs").await > 0);
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    assert_eq!(
        record(&app, &progress("record-stamina.valid.json")).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 0);
    db.close().await;
}

#[tokio::test]
async fn r7_same_epoch_rejects_new_generation_without_restore() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_notices")
            .await,
        0
    );
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    assert_eq!(record(&app, &stamina_at("1", "03")).await.0, StatusCode::OK);
    let next = stamina_at("2", "b3");
    let newer = next.replace(
        r#""recovery_generation":"3""#,
        r#""recovery_generation":"4""#,
    );
    assert_eq!(record(&app, &newer).await.0, StatusCode::CONFLICT);
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 1);
    assert_eq!(
        db.count("SELECT recovery_high_water::bigint FROM pd_streams")
            .await,
        3
    );
    assert_eq!(record(&app, &next).await.0, StatusCode::OK);
    db.close().await;
}

#[tokio::test]
async fn r7_deleted_character_absent_from_projection() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    db.exec("INSERT INTO character_service_states(account_id,character_id,epoch,revision,character_revision,snapshot_json) VALUES($1::uuid,$2::uuid,1,1,'10','{\"lifecycle\":\"DELETED\"}')", &[SELLER, CHARACTER]).await;
    db.exec(
        "DELETE FROM account_characters WHERE character_id=$1::uuid",
        &[CHARACTER],
    )
    .await;
    assert_eq!(
        db.count("SELECT count(*) FROM pd_erasure_jobs WHERE closed_revision IS NULL")
            .await,
        1
    );
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    let refused = progress("response-character-scope-deleted.json");
    let delivery = record(&app, &stamina_at("1", "03")).await;
    assert_eq!(delivery.0, StatusCode::OK);
    assert_eq!(delivery.1, refused);
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(db.count("SELECT count(*) FROM pd_erasure_jobs").await, 0);
    assert_eq!(
        db.count("SELECT count(*) FROM pd_deleted_scopes WHERE closed_revision IS NULL")
            .await,
        1
    );
    let (status, body) = record(&app, &stamina_at("2", "b3")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("CHARACTER_SCOPE_DELETED"), "{body}");
    assert_eq!(
        db.count("SELECT stored_through::bigint FROM pd_streams")
            .await,
        2
    );
    db.close().await;
}

#[tokio::test]
async fn r8_bank_restore_generation() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    let bank = items("record-bank-entry.valid.json");
    db.account("019a0000-0000-7000-8000-000000000001", "1", "1")
        .await;
    db.exec("INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation,acknowledged_at) VALUES(gen_random_uuid(),'{}','00000000000000000003',now())",&[]).await;
    let app = app(&db, Arc::new(FixedClock(ITEMS_NOW)), true);
    let body = bank.replace(
        r#""recovery_generation":"1""#,
        r#""recovery_generation":"4""#,
    );
    assert_eq!(
        post(&app, ITEMS_SAN, http::RECORDS_PATH, &body).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_streams").await, 0);
    let stale = bank.replace(
        r#""recovery_generation":"1""#,
        r#""recovery_generation":"2""#,
    );
    assert_eq!(
        post(&app, ITEMS_SAN, http::RECORDS_PATH, &stale).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_streams").await, 0);
    let acknowledged = bank.replace(
        r#""recovery_generation":"1""#,
        r#""recovery_generation":"3""#,
    );
    assert_eq!(
        post(&app, ITEMS_SAN, http::RECORDS_PATH, &acknowledged)
            .await
            .0,
        StatusCode::OK
    );
    db.close().await;
}

#[tokio::test]
async fn r8_pending_numeric_page() {
    let Some(db) = Db::open().await else { return };
    let account = Uuid::now_v7().to_string();
    let generation = Uuid::now_v7().to_string();
    db.account(&account, "1", "1").await;
    db.exec(
        "INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted)
         VALUES('game.test',$1::uuid,$2::uuid,true)",
        &[&account, &generation],
    )
    .await;
    for revision in [10, 2] {
        let operation = Uuid::now_v7();
        let intent = format!(
            r#"{{"contract_version":1,"command":"ReplayGameJournalRecords","issuer_authority":"OTERYN_PLATFORM_GAME_JOURNAL","audience":"OTERYN_GAME_GAME_JOURNAL","source_revision":"{revision}","operation_id":"{operation}","account_id":"{account}","stream_generation":"{generation}","from_revision":"1","through_revision":"2","issued_at":"1793836900","expires_at":"1793837200"}}"#
        );
        crate::sessions::enqueue(&db.pool, "game.test", intent.as_bytes())
            .await
            .unwrap();
    }
    let san = "sessions.oteryn.internal";
    let identities = Arc::new(
        IdentityMap::new(vec![Binding {
            identity: Identity::san(san).unwrap(),
            group: crate::sessions::GROUP.into(),
        }])
        .unwrap(),
    );
    let app = crate::sessions::router(
        db.pool.clone(),
        crate::sessions::Settings {
            commands: true,
            ingest: false,
            source: "game.test".into(),
        },
        identities,
    );
    let mut revision = "0".to_owned();
    let mut operation = Uuid::nil().to_string();
    for expected in ["2", "10"] {
        let body = format!(
            r#"{{"contract_version":1,"operation":"ListPendingGameJournalCommandsV1","source_authority":"game.test","after_source_revision":"{revision}","after_operation_id":"{operation}","max_entries":1}}"#
        );
        let (status, result) = post(&app, san, crate::sessions::COMMANDS[0], &body).await;
        assert_eq!(status, StatusCode::OK);
        let page: serde_json::Value = serde_json::from_str(&result).unwrap();
        revision = page["entries"][0]["source_revision"]
            .as_str()
            .unwrap()
            .to_owned();
        operation = page["entries"][0]["operation_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(revision, expected);
    }
    db.close().await;
}

#[tokio::test]
async fn r8_drop_retention() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let (app, segment) = session_fixture(&db, 9).await;
    let value: serde_json::Value = serde_json::from_str(&segment).unwrap();
    let end = value["record"]["ended_at"]
        .as_str()
        .unwrap()
        .parse::<i64>()
        .unwrap();
    db.exec(
        "UPDATE pd_ownership_baselines SET accepted_at=now()-interval '3 hours'",
        &[],
    )
    .await;
    let segment = segment.replace(&(end - 60).to_string(), &(end - 7201).to_string());
    db.exec(
        "INSERT INTO pd_g9_catalogue_keys VALUES('game.test','fixture.v1','rarity:rare')",
        &[],
    )
    .await;
    let doc = fixture("..", "OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md");
    let drop = doc
        .lines()
        .find(|l| l.starts_with('{') && l.contains(r#""record_kind":"RARE_DROP""#))
        .unwrap()
        .replace("019a5000-0000-7000-8000-000000000002", SELLER)
        .replace("019a5000-0000-7000-8000-000000000005", CHARACTER)
        .replace(r#""character_revision":"1""#, r#""character_revision":"9""#)
        .replace("1793836830", &(end - 7200).to_string());
    assert_eq!(publish_segment(&app, &segment).await, StatusCode::OK);
    assert_eq!(publish_segment(&app, &drop).await, StatusCode::OK);
    assert_eq!(
        db.count("SELECT count(DISTINCT expires_at) FROM pd_g9_records")
            .await,
        1
    );
    // An existing drop may still have an occurrence-based expiry.
    db.exec(
        "UPDATE pd_g9_records SET expires_at=0 WHERE record_kind='RARE_DROP'",
        &[],
    )
    .await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(db.count("SELECT count(record) FROM pd_g9_records").await, 2);
    db.exec(
        "UPDATE pd_g9_records SET expires_at=0 WHERE record_kind='HUNT_SEGMENT'",
        &[],
    )
    .await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(db.count("SELECT count(record) FROM pd_g9_records").await, 0);
    db.close().await;
}

#[tokio::test]
async fn r9_g9_expiry_scrubs_timestamp() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let (app, segment) = session_fixture(&db, 9).await;
    assert_eq!(publish_segment(&app, &segment).await, StatusCode::OK);
    db.exec("UPDATE pd_g9_records SET expires_at=1234567890", &[])
        .await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(
        db.count("SELECT count(*) FROM pd_g9_records WHERE record IS NULL AND expires_at=0")
            .await,
        1,
        "timestamp-free fence"
    );
    db.close().await;
}

#[tokio::test]
async fn r9_login_remove_preserves_other_subject() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    let now = db_now(&db).await;
    db.account(SELLER, "1", "12").await;
    for character in [CHARACTER, KEPT] {
        db.character(SELLER, character, WORLD).await;
        db.create(
            SELLER,
            character,
            WORLD,
            ["9", "12", &(now / 1000 - 100).to_string()],
        )
        .await;
    }
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let event = Uuid::now_v7();
    let first = login_record(SELLER, CHARACTER, ["12", "9"], 1, event, now - 1000);
    assert_eq!(record(&app, &first).await.0, StatusCode::OK);
    login_watermark(&app, &db, SELLER, 1).await;
    for (rev, subject, remaining) in [(2, KEPT, 1), (3, CHARACTER, 0)] {
        let raw = login_record(SELLER, subject, ["12", "9"], rev, event, now - 1000);
        let prefix = raw
            .split_once("\"payload\":")
            .unwrap()
            .0
            .replace("UPSERT", "REMOVE");
        assert_eq!(
            record(&app, &format!("{prefix}\"payload\":null}}")).await.0,
            StatusCode::OK
        );
        login_watermark(&app, &db, SELLER, rev).await;
        assert_eq!(
            db.count("SELECT count(*) FROM pd_game_logins").await,
            remaining,
            "subject-scoped removal"
        );
    }
    db.close().await;
}

#[tokio::test]
async fn pd2_bank_generation_requires_admission() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    let bank = items("record-bank-entry.valid.json");
    let mut scope = oteryn_internal_api::playerdata::items(bank.as_bytes())
        .unwrap()
        .scope;
    db.account(&scope.account, "1", "1").await;
    let app = app(&db, Arc::new(FixedClock(ITEMS_NOW)), true);
    let future = bank.replace(
        r#""recovery_generation":"1""#,
        r#""recovery_generation":"2""#,
    );
    assert_eq!(
        post(&app, ITEMS_SAN, http::RECORDS_PATH, &future).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_streams").await, 0);
    assert_eq!(
        post(&app, ITEMS_SAN, http::RECORDS_PATH, &bank).await.0,
        StatusCode::OK
    );
    let mut tx = db.pool.begin().await.unwrap();
    assert!(admit(&mut tx, &scope).await.is_ok());
    scope.recovery = "2".into();
    assert_eq!(
        admit(&mut tx, &scope).await,
        Err(Error::Unavailable),
        "generation switch without restore"
    );
    tx.rollback().await.unwrap();
    db.close().await;
}

#[tokio::test]
async fn pd2_skull_expiry_uses_ownership_cut() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let mut config = settings(true);
    config.families.insert("skull".into());
    let app = router_with(
        db.pool.clone(),
        Arc::new(DbAuthority),
        Arc::new(FixedClock(PROGRESS_NOW)),
        vec![],
        &config,
        identities(),
    );
    for (revision, suffix, character_revision) in [("1", "03", "9"), ("2", "04", "10")] {
        let original = stamina_at(revision, suffix);
        let prefix = original
            .split_once(r#""payload":"#)
            .unwrap()
            .0
            .replace(r#""stamina""#, r#""skull""#)
            .replace(
                r#""character_revision":"9""#,
                &format!(r#""character_revision":"{character_revision}""#),
            );
        let body = format!(
            r#"{prefix}"payload":{{"skull":"NONE","skull_until_unix_ms":null,"kill_block_until_unix_ms":null}}}}"#
        );
        assert_eq!(record(&app, &body).await.0, StatusCode::OK);
        let mark = progress("watermark-baseline.valid.json")
            .replace(r#""stamina""#, r#""skull""#)
            .replace(
                r#""complete_through":"1""#,
                &format!(r#""complete_through":"{revision}""#),
            );
        assert_eq!(
            post(&app, PROGRESS_SAN, http::PROGRESS_WATERMARK_PATH, &mark)
                .await
                .0,
            StatusCode::OK
        );
    }
    let expires = db
        .count("SELECT expires_ms FROM pd_records WHERE source_revision=1")
        .await;
    assert_eq!(
        expires as u64,
        PROGRESS_NOW + 7 * 86400000,
        "superseded skull expiry"
    );
    // Exercise the upgrade on the pre-fix rows, including a previously
    // published replacement that will receive no further watermarks.
    db.exec("UPDATE pd_records SET ownership_revision=(8+source_revision)::text,expires_ms=4943600000000",&[]).await;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261117230012_r9_pd2.sql"
    ))
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        db.count("SELECT count(*) FROM pd_records WHERE ownership_revision='9'")
            .await,
        2
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_records WHERE source_revision=1 AND expires_ms<=(extract(epoch FROM clock_timestamp())*1000)::bigint").await,1);
    assert_eq!(
        db.count("SELECT expires_ms FROM pd_records WHERE source_revision=2")
            .await,
        4943600000000
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_buyback_refuses_delayed_deleted_period_and_advances() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    promoted_buyback_login(&db).await;
    db.close().await;
}

#[tokio::test]
async fn postgres_buyback_history_hides_retained_prior_ownership() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    let fresh = promoted_buyback_login(&db).await;
    let old = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO pd_game_logins (account_id,login_event_id,character_id,world_id,
                     projection_epoch,recovery_generation,projection_revision,character_revision,
                     source_revision,entered_at)
         SELECT account_id,$2,character_id,world_id,projection_epoch,recovery_generation,
                12,9,1,entered_at-300000 FROM pd_game_logins WHERE login_event_id=$1",
    )
    .bind(fresh)
    .bind(old)
    .execute(&db.pool)
    .await
    .unwrap();
    db.exec(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
         VALUES (sha256(repeat('a',64)::bytea),$1::uuid,repeat('b',64),'test',now()+interval '1 hour',now()+interval '1 hour')",
        &[SELLER],
    ).await;
    use oteryn_web::session::SessionLayer;
    let browser = crate::logins::web::router(
        crate::logins::Logins {
            pool: db.pool.clone(),
            flags: crate::logins::Flags {
                progress_ingest_enabled: false,
                progress_read_enabled: true,
                game_login_history_enabled: true,
            },
            authority: Arc::new(JournalLoginAuthority {
                source: PROGRESS_AUTHORITY.into(),
            }),
        },
        SessionLayer::new(db.pool.clone()),
    )
    .layer(axum::Extension(oteryn_web::Language::En));
    let path = "/en/account/game-logins";
    let request = || {
        Request::get(path)
            .header(
                header::COOKIE,
                format!("__Host-oteryn_session={}", "a".repeat(64)),
            )
            .body(Body::empty())
            .unwrap()
    };
    let response = browser.clone().oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = to_bytes(response.into_body(), 65536).await.unwrap();
    assert_eq!(
        std::str::from_utf8(&html)
            .unwrap()
            .matches("<li><p>")
            .count(),
        1
    );
    assert_eq!(history(&db, SELLER).await, vec![fresh]);
    let anonymous = browser
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::FORBIDDEN);

    // A contradictory row inside the current time window still fails closed.
    sqlx::query(
        "UPDATE pd_game_logins SET entered_at=(SELECT entered_at FROM pd_game_logins WHERE login_event_id=$1)
         WHERE login_event_id=$2",
    ).bind(fresh).bind(old).execute(&db.pool).await.unwrap();
    assert_eq!(
        browser.oneshot(request()).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    db.close().await;
}

async fn promoted_buyback_login(db: &Db) -> Uuid {
    let now = db_now(db).await;
    db.account(SELLER, "1", "12").await;
    db.account(BUYER, "1", "13").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    db.create(
        SELLER,
        CHARACTER,
        WORLD,
        ["9", "12", &(now / 1000 - 400).to_string()],
    )
    .await;
    db.transfer(
        CHARACTER,
        SELLER,
        BUYER,
        ["10", "12", "13", &(now / 1000 - 200).to_string()],
    )
    .await;
    db.transfer(
        CHARACTER,
        BUYER,
        SELLER,
        ["11", "13", "14", &(now / 1000 - 100).to_string()],
    )
    .await;
    db.exec(
        "UPDATE account_character_snapshots SET projection_revision='14' WHERE account_id=$1::uuid",
        &[SELLER],
    )
    .await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(db.count("SELECT count(*) FROM pd_erasure_jobs").await, 0);

    let app = app(db, Arc::new(DbClock::new(db.pool.clone())), true);
    let delayed = login_record(
        SELLER,
        CHARACTER,
        ["12", "9"],
        1,
        Uuid::now_v7(),
        now - 300_000,
    );
    let (status, body) = record(&app, &delayed).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let refusal: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(refusal["result"], "refused");
    assert_eq!(refusal["reason"], "CHARACTER_SCOPE_DELETED");
    assert_eq!(refusal["consumed_source_revision"], "1");
    let event = Uuid::now_v7();
    let fresh = login_record(SELLER, CHARACTER, ["14", "11"], 2, event, now - 1000);
    assert_eq!(record(&app, &fresh).await.0, StatusCode::OK);
    login_watermark(&app, db, SELLER, 2).await;
    assert_eq!(history(db, SELLER).await, vec![event]);
    event
}

#[tokio::test]
async fn postgres_login_promotion_keeps_start_of_transaction_feed_proof() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let now = db_now(&db).await;
    db.create(
        SELLER,
        CHARACTER,
        WORLD,
        ["9", "12", &(now / 1000 - 10).to_string()],
    )
    .await;
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    for revision in 1..=3 {
        let login = login_record(
            SELLER,
            CHARACTER,
            ["12", "9"],
            revision,
            Uuid::now_v7(),
            now - 1000,
        );
        assert_eq!(record(&app, &login).await.0, StatusCode::OK);
    }

    // Make the LCFA watermark look 31 seconds older after the first insert.
    // The trigger runs in the promotion transaction, so no concurrent writer
    // or wall-clock wait is needed to reproduce a feed that ages mid-promotion.
    db.exec(
        "CREATE FUNCTION age_login_promotion_feed() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF NEW.source_revision=1 THEN
                UPDATE account_character_feed SET complete_through=complete_through-31 WHERE id=1;
            END IF;
            RETURN NEW;
        END $$",
        &[],
    )
    .await;
    db.exec(
        "CREATE TRIGGER age_login_promotion_feed AFTER INSERT ON pd_game_logins FOR EACH ROW EXECUTE FUNCTION age_login_promotion_feed()",
        &[],
    ).await;

    login_watermark(&app, &db, SELLER, 3).await;
    assert_eq!(db.count("SELECT count(*) FROM pd_game_logins").await, 3);
    assert_eq!(db.count("SELECT count(*) FROM account_character_feed WHERE complete_through < extract(epoch FROM clock_timestamp())-30").await, 1);
    db.close().await;
}

#[tokio::test]
async fn fx_deleted_buyer_preserves_seller_refusal() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    let now = db_now(&db).await;
    db.account(SELLER, "1", "12").await;
    db.account(BUYER, "1", "13").await;
    db.character(SELLER, CHARACTER, WORLD).await;
    db.create(
        SELLER,
        CHARACTER,
        WORLD,
        ["9", "12", &(now / 1000 - 100).to_string()],
    )
    .await;
    db.transfer(
        CHARACTER,
        SELLER,
        BUYER,
        ["10", "12", "13", &(now / 1000 - 30).to_string()],
    )
    .await;
    db.exec(
        "DELETE FROM account_characters WHERE character_id=$1::uuid",
        &[CHARACTER],
    )
    .await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(db.count("SELECT count(*) FROM pd_erasure_jobs").await, 0);

    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let delayed = login_record(
        SELLER,
        CHARACTER,
        ["12", "9"],
        1,
        Uuid::now_v7(),
        now - 60_000,
    );
    let (status, body) = record(&app, &delayed).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let refusal: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(refusal["result"], "refused");
    assert_eq!(refusal["reason"], "CHARACTER_SCOPE_DELETED");
    assert_eq!(refusal["consumed_source_revision"], "1");
    db.close().await;
}

#[tokio::test]
async fn fx_delayed_transfer_purge_preserves_buyback_login() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    let event = promoted_buyback_login(&db).await;
    let (sessions, segment) = session_fixture(&db, 11).await;
    assert_eq!(publish_segment(&sessions, &segment).await, StatusCode::OK);
    db.exec(
        "INSERT INTO pd_erasure_jobs(account_id,character_id,closed_revision) VALUES ($1,$2,10)",
        &[SELLER, CHARACTER],
    )
    .await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(history(&db, SELLER).await, vec![event]);
    assert_eq!(
        db.count("SELECT count(*) FROM pd_g9_records WHERE record IS NOT NULL")
            .await,
        1
    );
    db.close().await;
}

#[tokio::test]
async fn fx_expired_remove_allows_next_login() {
    let Some(db) = Db::open().await else { return };
    let now = db_now(&db).await;
    let retained = Uuid::now_v7().to_string();
    db.account(SELLER, "1", "12").await;
    for character in [CHARACTER, retained.as_str()] {
        db.character(SELLER, character, WORLD).await;
        db.create(
            SELLER,
            character,
            WORLD,
            ["9", "12", &(now / 1000 - 40 * 86400).to_string()],
        )
        .await;
    }
    let app = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let upsert = login_record(
        SELLER,
        CHARACTER,
        ["12", "9"],
        1,
        Uuid::now_v7(),
        now - 31 * 86400000,
    );
    let remove = format!(
        "{}null}}",
        upsert
            .split_once("\"payload\":")
            .unwrap()
            .0
            .replace("UPSERT", "REMOVE")
            + "\"payload\":"
    );
    assert_eq!(record(&app, &remove).await.0, StatusCode::OK);
    let event = Uuid::now_v7();
    assert_eq!(
        record(
            &app,
            &login_record(SELLER, &retained, ["12", "9"], 2, event, now - 500)
        )
        .await
        .0,
        StatusCode::OK
    );
    login_watermark(&app, &db, SELLER, 2).await;
    assert_eq!(history(&db, SELLER).await, vec![event]);
    db.close().await;
}

#[tokio::test]
async fn collection_evidence_requires_current_ownership_and_valid_character_id() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    db.account(SELLER, "1", "1").await;
    db.account(BUYER, "1", "1").await;
    grant_restore_operator(&db).await;
    db.exec("UPDATE accounts SET email_verified_at=now()", &[])
        .await;
    db.character(SELLER, CHARACTER, WORLD).await;
    db.baseline(SELLER, CHARACTER, WORLD, ["1", "1", "1", "1", "1"])
        .await;
    let owner = uuid(SELLER).unwrap();
    let other = uuid(BUYER).unwrap();
    let character = uuid(CHARACTER).unwrap();
    let read = async |actor, character| {
        CollectionEvidence::read(
            db.pool.begin().await.unwrap(),
            actor,
            character,
            ITEMS_AUTHORITY,
            PROGRESS_AUTHORITY,
        )
        .await
    };

    assert_eq!(
        across_disposition(
            &db,
            CollectionEvidence::characters(db.pool.begin().await.unwrap(), owner),
        )
        .await
        .unwrap(),
        vec![(character, "Hero".into())]
    );
    assert!(
        CollectionEvidence::characters(db.pool.begin().await.unwrap(), other)
            .await
            .unwrap()
            .is_empty()
    );
    let evidence = across_disposition(&db, read(owner, character))
        .await
        .unwrap();
    assert_eq!(evidence.inventory_updated_ms, None);
    assert_eq!(evidence.bestiary_feed_updated_ms, None);
    assert!(matches!(read(other, character).await, Err(Error::Denied)));
    assert!(matches!(
        read(owner, Uuid::now_v7()).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        read(owner, Uuid::nil()).await,
        Err(Error::Invalid)
    ));

    let uncustodied = Uuid::now_v7();
    db.character(BUYER, &uncustodied.to_string(), WORLD).await;
    assert!(matches!(
        read(other, uncustodied).await,
        Err(Error::Unavailable)
    ));

    db.exec(
        "DELETE FROM account_character_snapshots WHERE account_id=$1::uuid",
        &[BUYER],
    )
    .await;
    assert!(matches!(
        read(other, character).await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        read(other, Uuid::now_v7()).await,
        Err(Error::Unavailable)
    ));
    // None of the IDs can be classified without a current account snapshot.
    assert!(matches!(
        read(other, uncustodied).await,
        Err(Error::Unavailable)
    ));

    db.exec("UPDATE account_character_feed SET complete_through=0", &[])
        .await;
    assert!(matches!(
        read(owner, Uuid::now_v7()).await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        read(owner, character).await,
        Err(Error::Unavailable)
    ));
    db.exec(
        "UPDATE account_character_feed SET complete_through=observed_at",
        &[],
    )
    .await;

    db.pending_transfer(CHARACTER).await;
    assert!(matches!(
        read(owner, character).await,
        Err(Error::Unavailable)
    ));
    assert!(
        CollectionEvidence::characters(db.pool.begin().await.unwrap(), owner)
            .await
            .unwrap()
            .is_empty()
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_collection_bestiary_waits_for_restore() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    grant_restore_operator(&db).await;
    db.exec("UPDATE accounts SET email_verified_at=now()", &[])
        .await;
    let scope = Scope {
        authority: PROGRESS_AUTHORITY.into(),
        account: SELLER.into(),
        world: Some(WORLD.into()),
        character: Some(CHARACTER.into()),
        character_revision: None,
        projection_revision: Some("12".into()),
        from_projection_revision: None,
        epoch: Some("1".into()),
        recovery: "3".into(),
        family: "bestiary".into(),
    };
    let key = crate::store::stream_key(&scope);
    let read = async |actor, character| {
        let mut tx = db.pool.begin().await.unwrap();
        let result =
            CollectionEvidence::bestiary(&mut tx, actor, character, PROGRESS_AUTHORITY).await;
        tx.commit().await.unwrap();
        result
    };
    assert!(matches!(
        across_disposition(&db, read(id(SELLER), id(CHARACTER))).await,
        Err(Error::Unavailable)
    ));
    db.exec(
        "INSERT INTO pd_streams(stream_key,authority,account_id,family,progress,baseline_complete,watermark_recovery,observed_ms)
         VALUES($1,$2,$3,'bestiary',true,true,3,floor(extract(epoch FROM clock_timestamp())*1000)::bigint)",
        &[&key, PROGRESS_AUTHORITY, SELLER],
    ).await;
    assert!(
        across_restore(&db.pool, id(SELLER), read(id(SELLER), id(CHARACTER)))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        read(id(BUYER), id(CHARACTER)).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        read(id(SELLER), Uuid::nil()).await,
        Err(Error::Invalid)
    ));
    db.close().await;
}

async fn browser_session(db: &Db, account: &str, token: &str) {
    use sha2::{Digest, Sha256};
    db.exec(
        "UPDATE accounts SET email_verified_at=now() WHERE id=$1::uuid",
        &[account],
    )
    .await;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
         VALUES($1,$2,$3,'fixture',now()+interval '1 hour',now()+interval '1 day')",
    )
    .bind(Sha256::digest(token.repeat(64).as_bytes()).to_vec())
    .bind(id(account))
    .bind("c".repeat(64))
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn browser_get(app: &Router, url: &str, token: &str) -> (StatusCode, String) {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

    let mut request = Request::get(url)
        .header(
            header::COOKIE,
            format!("__Host-oteryn_session={}", token.repeat(64)),
        )
        .body(Body::empty())
        .unwrap();
    let peer = std::net::Ipv6Addr::from(Uuid::now_v7().as_u128());
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((peer, 30900))));
    let response = app.clone().oneshot(request).await.unwrap();
    (
        response.status(),
        String::from_utf8(
            to_bytes(response.into_body(), 128 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap(),
    )
}

#[tokio::test]
async fn postgres_item_roster_and_panels_wait_for_restore() {
    use crate::items::{
        store::{Flags, Projection},
        web,
    };

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    grant_restore_operator(&db).await;
    db.exec(
        "INSERT INTO world_status(id,name) VALUES($1::uuid,'Journal world')",
        &[WORLD],
    )
    .await;
    browser_session(&db, SELLER, "a").await;
    browser_session(&db, BUYER, "b").await;
    let app = |enabled| {
        web::router(Projection {
            pool: db.pool.clone(),
            flags: Flags {
                items: enabled,
                history: enabled,
                ..Flags::default()
            },
            evidence: Arc::new(JournalEvidence {
                source: ITEMS_AUTHORITY.into(),
            }),
        })
    };
    let enabled = app(true);
    let disabled = app(false);
    for lang in ["en", "pl"] {
        let index = format!("/{lang}/account/journal/items");
        let items = format!("/{lang}/panel/items/{WORLD}/{CHARACTER}");
        let (status, body) = across_disposition(&db, browser_get(&enabled, &index, "a")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(&items));
        let (status, disabled_body) = browser_get(&disabled, &index, "a").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!disabled_body.contains("/panel/"));
        assert!(!browser_get(&enabled, &index, "b").await.1.contains(&items));
        for path in [
            items,
            format!("/{lang}/panel/history/{WORLD}/bank"),
            format!("/{lang}/panel/history/{WORLD}/market/{CHARACTER}"),
            format!("/{lang}/panel/history/{WORLD}/trades/{CHARACTER}"),
        ] {
            assert!(body.contains(&path), "missing owner link {path}");
            assert_eq!(
                browser_get(&disabled, &path, "a").await.0,
                StatusCode::NOT_FOUND
            );
            // The ownership proof must serialize. The current production adapter
            // still requires an accepted G-10 baseline before exposing content.
            assert_eq!(
                across_disposition(&db, browser_get(&enabled, &path, "a"))
                    .await
                    .0,
                StatusCode::SERVICE_UNAVAILABLE
            );
            if path.ends_with(CHARACTER) {
                assert_eq!(
                    browser_get(&enabled, &path, "b").await.0,
                    StatusCode::NOT_FOUND
                );
            }
        }
        let invalid = format!("/{lang}/panel/items/{WORLD}/invalid");
        assert_eq!(
            browser_get(&enabled, &invalid, "a").await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let path = format!("/en/panel/items/{WORLD}/{CHARACTER}");
    assert_eq!(
        browser_get(&enabled, &path, "b").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        browser_get(&enabled, &format!("{path}?page=0"), "a")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_progress_journal_character_page_waits_for_restore() {
    use crate::progress::web::router_from;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    grant_restore_operator(&db).await;
    browser_session(&db, SELLER, "a").await;
    browser_session(&db, BUYER, "b").await;
    let now = db_now(&db).await;
    db.create(
        SELLER,
        CHARACTER,
        WORLD,
        ["9", "12", &(now / 1000 - 2).to_string()],
    )
    .await;
    let produce = app(&db, Arc::new(FixedClock(now as u64)), true);
    let fresh = |file| progress(file).replace(&PROGRESS_NOW.to_string(), &now.to_string());
    assert_eq!(
        record(&produce, &fresh("record-stamina.valid.json"))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        post(
            &produce,
            PROGRESS_SAN,
            http::PROGRESS_WATERMARK_PATH,
            &fresh("watermark-baseline.valid.json")
        )
        .await
        .0,
        StatusCode::OK
    );

    let browser = |enabled| {
        router_from(db.pool.clone(), |key| match key {
            "OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED" if enabled => Some("true".into()),
            PROGRESS_SOURCE => Some(PROGRESS_AUTHORITY.into()),
            FAMILIES => Some("stamina".into()),
            _ => None,
        })
    };
    let enabled = browser(true);
    let disabled = browser(false);
    for lang in ["en", "pl"] {
        let index = format!("/{lang}/account/journal");
        let character = format!("{index}?character={CHARACTER}");
        let (status, body) = across_disposition(&db, browser_get(&enabled, &character, "a")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Hero"));
        assert!(body.contains(&format!("value=\"{CHARACTER}\" selected")));
        assert!(body.contains("<dd>2400</dd>"), "{body}");
        let (status, body) = browser_get(&disabled, &index, "a").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("name=\"_csrf\""));
        assert!(!body.contains(CHARACTER));
        assert_eq!(
            browser_get(&disabled, &character, "a").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            browser_get(&enabled, &character, "b").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            browser_get(&enabled, &format!("{index}?character=wrong"), "a")
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }

    let export = across_disposition(
        &db,
        crate::journal_export::assemble_from_lookup(&db.pool, id(SELLER), |key| match key {
            crate::journal_export::ENABLED | "OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED" => {
                Some("true".into())
            }
            PROGRESS_SOURCE => Some(PROGRESS_AUTHORITY.into()),
            FAMILIES => Some("stamina".into()),
            _ => None,
        }),
    )
    .await
    .unwrap();
    let export = serde_json::to_value(export).unwrap();
    let stamina = &export["g11"]["stamina"];
    assert_eq!(stamina["availability"], "available");
    assert_eq!(stamina["records"][0]["character_id"], CHARACTER);
    assert_eq!(stamina["records"][0]["facts"]["stamina_minutes"], 2400);
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 1);
    assert_eq!(
        db.count("SELECT count(*) FROM pd_streams WHERE family='stamina' AND baseline_complete AND published_through=1").await,
        1
    );
    db.close().await;
}

#[tokio::test]
async fn hunt_journal_reads_only_the_complete_owner_prefix() {
    use crate::hunts::{Error as HuntError, Filter, journal::Journal};
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    browser_session(&db, SELLER, "a").await;
    browser_session(&db, BUYER, "b").await;
    let (app, segment) = session_fixture(&db, 9).await;
    let party = r#"{"party_id":"019a5000-0000-7000-8000-000000000010","members":[{"member_slot":0,"is_subject":true,"active_seconds":"60"},{"member_slot":1,"is_subject":false,"active_seconds":"60"}],"loot":[{"member_slot":0,"item_key":"item:ruby","quantity":"1"},{"member_slot":1,"item_key":"item:ruby","quantity":"3"}]}"#;
    let segment = segment.replace(r#""party":null"#, &format!(r#""party":{party}"#));
    let codec = oteryn_internal_api::playerdata::sessions::record_with_party;
    assert!(matches!(
        codec(segment.as_bytes(), false),
        Err(oteryn_internal_api::playerdata::Error::Unavailable)
    ));
    let bad = segment.replace(
        r#""item_key":"item:ruby","quantity":"3""#,
        r#""item_key":"item:ruby","quantity":"0""#,
    );
    assert!(matches!(
        codec(bad.as_bytes(), true),
        Err(oteryn_internal_api::playerdata::Error::Invalid)
    ));
    let other = BUYER.parse().unwrap();
    let account = SELLER.parse().unwrap();
    let session_id = "019a5000-0000-7000-8000-000000000003".parse().unwrap();
    let payload: serde_json::Value = serde_json::from_str(&segment).unwrap();
    let end = payload["record"]["ended_at"]
        .as_str()
        .unwrap()
        .parse::<i64>()
        .unwrap();
    let journal = Journal {
        pool: db.pool.clone(),
        source: "game.test".to_owned(),
    };
    let read = |actor| {
        let journal = journal.clone();
        async move {
            journal
                .read(actor, end + 1, &Filter::default(), &[session_id])
                .await
        }
    };
    assert_eq!(publish_segment(&app, &segment).await, StatusCode::OK);
    assert!(matches!(read(account).await, Err(HuntError::NotFound)));
    assert!(matches!(read(other).await, Err(HuntError::Unavailable)));
    assert!(matches!(
        journal
            .read(account, end, &Filter::default(), &[session_id, session_id])
            .await,
        Err(HuntError::Invalid)
    ));
    db.exec(
        "INSERT INTO pd_g9_catalogue_keys VALUES('game.test','fixture.v1','rarity:rare')",
        &[],
    )
    .await;
    let source = fixture("..", "OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md");
    let drop = source
        .lines()
        .find(|line| line.starts_with('{') && line.contains(r#""record_kind":"RARE_DROP""#))
        .unwrap()
        .replace("019a5000-0000-7000-8000-000000000002", SELLER)
        .replace("019a5000-0000-7000-8000-000000000005", CHARACTER)
        .replace(r#""character_revision":"1""#, r#""character_revision":"9""#)
        .replace("1793836830", &(end - 30).to_string());
    assert_eq!(publish_segment(&app, &drop).await, StatusCode::OK);
    assert_eq!(publish_segment(&app, &segment).await, StatusCode::OK);
    assert_eq!(
        across_restore(&db.pool, account, read(account))
            .await
            .unwrap()
            .len(),
        1
    );
    let mut heartbeat = db.pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *heartbeat)
        .await
        .unwrap();
    sqlx::query("UPDATE account_character_feed SET complete_through=complete_through WHERE id=1")
        .execute(&mut *heartbeat)
        .await
        .unwrap();
    let pending_read = tokio::spawn(read(account));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                 WHERE wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the hunt read did not reach the ownership feed lock");
    heartbeat.commit().await.unwrap();
    let hunts = pending_read.await.unwrap().unwrap();
    let [hunt] = hunts.as_slice() else {
        panic!("one completed hunt expected")
    };
    assert_eq!(hunt.session.duration_seconds, 60);
    assert_eq!(hunt.session.experience_per_hour(), Some(6000));
    assert_eq!(hunt.session.loot["item:ruby"], 1);
    assert_eq!(hunt.parties[0].ledger.members[&1]["item:ruby"], 3);
    let drops = hunt.drops.as_deref().unwrap();
    assert_eq!(drops[0].item_key, "item:ruby");
    assert_eq!(drops.len(), 1);

    let second =
        next_segment(&segment).replace(r#""source_revision":"2""#, r#""source_revision":"3""#);
    assert_eq!(publish_segment(&app, &second).await, StatusCode::OK);
    let second_id =
        serde_json::from_str::<serde_json::Value>(&second).unwrap()["record"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let router = |enabled| {
        crate::hunts::web::configured_router_from(
            db.pool.clone(),
            |key| match key {
                "OTERYN_PLAYERDATA_HUNTS_READ" if enabled => Some("true".into()),
                "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" => Some("game.test".into()),
                _ => None,
            },
            true,
        )
    };
    let enabled = router(true);
    let disabled = router(false);
    for lang in ["en", "pl"] {
        let index = format!("/{lang}/account/hunts");
        let detail = format!("{index}/{session_id}");
        let drops = format!("{index}/journal/{CHARACTER}");
        let compare = format!("{index}/compare?first={session_id}&second={second_id}");
        let link = format!("{detail}/share");
        assert_eq!(
            across_restore(&db.pool, account, browser_get(&enabled, &link, "a"))
                .await
                .0,
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            browser_get(&disabled, &link, "a").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_ne!(
            browser_get(&enabled, &link, "b").await.0,
            StatusCode::SEE_OTHER
        );
        for (path, marker) in [
            (&index, session_id.to_string()),
            (&detail, session_id.to_string()),
            (&drops, "item:ruby".into()),
            (&compare, second_id.clone()),
        ] {
            let (status, body) =
                across_restore(&db.pool, account, browser_get(&enabled, path, "a")).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(body.contains(&marker), "{path} did not contain {marker}");
            assert_eq!(
                browser_get(&disabled, path, "a").await.0,
                StatusCode::SERVICE_UNAVAILABLE
            );
            assert!(!browser_get(&enabled, path, "b").await.1.contains(&marker));
        }
    }
    assert_eq!(
        browser_get(&enabled, "/en/account/hunts?page=bad", "a")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    let changed = segment.replace(
        r#""experience_gained":"100""#,
        r#""experience_gained":"101""#,
    );
    assert_eq!(publish_segment(&app, &changed).await, StatusCode::CONFLICT);
    assert!(matches!(read(account).await, Err(HuntError::Unavailable)));
    db.close().await;
}

#[tokio::test]
async fn journal_reads_only_a_current_published_owner_observation() {
    use super::progress_read::read_character_progress;
    use crate::store::Freshness;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else {
        return;
    };
    seller(&db).await;
    db.create(SELLER, CHARACTER, WORLD, ["9", "12", "1789998000"])
        .await;
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    let character = Uuid::parse_str(CHARACTER).unwrap();
    let owner = Uuid::parse_str(SELLER).unwrap();
    let other = Uuid::parse_str(BUYER).unwrap();
    let read = |account, unix_ms| {
        read_character_progress(
            &db.pool,
            account,
            character,
            PROGRESS_AUTHORITY,
            "stamina",
            TrustedTime {
                unix_ms,
                uncertainty_ms: 0,
            },
        )
    };
    assert_eq!(
        record(&app, &progress("record-stamina.invalid.json"))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        record(&app, &progress("record-stamina.valid.json")).await.0,
        StatusCode::OK
    );
    assert!(matches!(
        read(owner, PROGRESS_NOW).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        post(
            &app,
            PROGRESS_SAN,
            http::PROGRESS_WATERMARK_PATH,
            &progress("watermark-baseline.valid.json")
        )
        .await
        .0,
        StatusCode::OK
    );
    let (state, rows) = across_restore(&db.pool, owner, read(owner, PROGRESS_NOW))
        .await
        .unwrap();
    assert!(matches!(state, Freshness::Fresh));
    assert_eq!(rows.len(), 1);
    let value = serde_json::to_value(&rows[0].payload).unwrap();
    assert_eq!(value["stamina_minutes"], 2400);
    assert!(matches!(
        read(other, PROGRESS_NOW).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        read(owner, PROGRESS_NOW + 10_001).await,
        Err(Error::Unavailable)
    ));
    db.pending_transfer(CHARACTER).await;
    assert!(matches!(
        read(owner, PROGRESS_NOW).await,
        Err(Error::Unavailable)
    ));
    db.close().await;
}

#[test]
fn quest_record_requires_an_accepted_definition_mapping() {
    let envelope = progress("record-stamina.valid.json");
    let (prefix, _) = envelope.split_once("\"payload\":").unwrap();
    let prefix = prefix
        .replace("\"family\":\"stamina\"", "\"family\":\"quest\"")
        .replace(
            "\"entity_key\":\"stamina\"",
            "\"entity_key\":\"quest/example\"",
        );
    let payload = progress("payload-quest.valid.json");
    let bytes = format!(r#"{prefix}"payload":{payload}}}"#);
    let record = oteryn_internal_api::playerdata::progress(bytes.as_bytes()).unwrap();
    assert!(matches!(DbLease.validate(&record), Err(Error::Unavailable)));
}

#[tokio::test]
async fn postgres_g9_purged_segment_does_not_resolve_missing_drop() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::open().await else { return };
    seller(&db).await;
    let (app, segment) = session_fixture(&db, 9).await;
    let decoded: serde_json::Value = serde_json::from_str(&segment).unwrap();
    let end: i64 = decoded["record"]["ended_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let first = segment
        .replace(&(end - 60).to_string(), &(end - 120).to_string())
        .replace(&end.to_string(), &(end - 60).to_string())
        .replace("SESSION_END", "CONTEXT_CHANGE")
        .replace(r#""final_segment":true"#, r#""final_segment":false"#);
    assert_eq!(publish_segment(&app, &first).await, StatusCode::OK);
    assert_eq!(
        db.count("SELECT applied_through::bigint FROM pd_g9_streams")
            .await,
        0
    );
    db.exec("UPDATE pd_g9_records SET expires_at=0", &[]).await;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert_eq!(
        db.count("SELECT count(*) FROM pd_g9_records WHERE record IS NULL")
            .await,
        1
    );

    let final_segment = segment
        .replace(r#""source_revision":"1""#, r#""source_revision":"2""#)
        .replace(r#""rare_drop_count":1"#, r#""rare_drop_count":0"#)
        .replace(
            "019a5000-0000-7000-8000-000000000004",
            &Uuid::now_v7().to_string(),
        )
        .replace(r#""segment_index":0"#, r#""segment_index":1"#);
    assert_eq!(publish_segment(&app, &final_segment).await, StatusCode::OK);
    assert_eq!(
        db.count("SELECT stored_through::bigint FROM pd_g9_streams")
            .await,
        2
    );
    assert_eq!(
        db.count("SELECT applied_through::bigint FROM pd_g9_streams")
            .await,
        0
    );
    assert_eq!(
        db.count("SELECT count(*) FROM pd_g9_records WHERE resolved")
            .await,
        0
    );
    db.close().await;
}
