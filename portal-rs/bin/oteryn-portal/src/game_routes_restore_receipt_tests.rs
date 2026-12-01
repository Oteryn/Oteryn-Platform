use super::*;

const BASE_MIGRATION: i64 = 20261205122200;
const PRE_BACKFILL: i64 = 20261203150001;
const RESTORE: &str = "restore.oteryn.internal";
const COMMAND: &str = "commands.oteryn.internal";
const AUTHORITY: &str = "oteryn:character-authority:primary";
const ENFORCEMENT: &str = "enforcement-results.oteryn.internal";
const CHARACTER_PATH: &str = "/internal/v1/game-auth/character-commands/receipt";
const ENFORCEMENT_PATH: &str = "/internal/v1/support/enforcement-commands/results";
const PROJECTION: &str = "oteryn:character-services:primary";
const NOTICE: &str = include_str!("../../../crates/characters/src/restore/fixtures/notice.json");
const CHARACTER_INTENT: &str =
    include_str!("../../../crates/characters/src/commands/fixtures/create-intent.json");
const CHARACTER_RESULT: &str =
    include_str!("../../../crates/characters/src/commands/fixtures/create-receipt.json");
const ENFORCEMENT_INTENT: &str =
    include_str!("../../../../docs/contracts/fixtures/game-enforcement-wire-v1/command-apply.json");
const ENFORCEMENT_RESULT: &str = include_str!(
    "../../../../docs/contracts/fixtures/game-enforcement-wire-v1/result-applied.json"
);

struct Receipts {
    store: Value,
}

impl Receipts {
    async fn seed(db: &Database, app: &Router) -> Self {
        sqlx::query(
            "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
             SELECT operation_id,issuer_decision_id,'mixed-restore-test',command,account_id,$1,$1
             FROM jsonb_to_record($1::text::jsonb)
             AS c(operation_id uuid,issuer_decision_id uuid,command text,account_id uuid)",
        )
        .bind(CHARACTER_INTENT)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO support_enforcement_commands(position,operation_id,sanction_stream_id,
                     decision_revision,intent,profile,account_id,character_id,command,command_digest)
             SELECT 1,operation_id,sanction_stream_id,1,'APPLY','MUTE',account_id,character_id,
                    convert_to($1,'UTF8'),$2
             FROM jsonb_to_record($1::text::jsonb)
             AS c(operation_id uuid,sanction_stream_id uuid,account_id uuid,character_id uuid)",
        )
        .bind(ENFORCEMENT_INTENT)
        .bind(enforcement::digest(ENFORCEMENT_INTENT.as_bytes()))
        .execute(&db.pool)
        .await
        .unwrap();
        db.fund(1000).await;
        let (status, body) = call(app, STORE, PURCHASE, &request(&db.revision, None)).await;
        assert_eq!(
            (status, result(&body).as_str()),
            (StatusCode::OK, "ACCEPTED")
        );
        let intent: Vec<u8> = sqlx::query_scalar("SELECT intent_bytes FROM store_operations")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let binding = decode(&intent);
        let mut store = fixture("receipt.deliver-item.committed.json");
        for key in ["operation_id", "entitlement_id", "account_id"] {
            set(&mut store, key, binding.get(key).unwrap().clone());
        }
        set(&mut store, "product_id", text("oteryn.test_supply"));
        set(&mut store, "product_version", text("1"));
        set(&mut store, "delivered_quantity", Value::Unsigned(5));
        set(
            &mut store,
            "binding_digest",
            text(format!("{:x}", Sha256::digest(&intent))),
        );
        let receipts = Self { store };
        for receipt in [Ledger::Character, Ledger::Store, Ledger::Enforcement] {
            assert_eq!(receipts.publish(app, receipt, 7).await, StatusCode::OK);
        }
        receipts
    }

    async fn publish(&self, app: &Router, ledger: Ledger, generation: u64) -> StatusCode {
        match ledger {
            Ledger::Character => {
                call(
                    app,
                    COMMAND,
                    CHARACTER_PATH,
                    character_result(generation).as_bytes(),
                )
                .await
                .0
            }
            Ledger::Store => {
                let mut receipt = self.store.clone();
                set(&mut receipt, "recovery_generation", text(generation));
                call(
                    app,
                    STORE,
                    delivery::http::RECEIPT_PATH,
                    &canonical::encode(&receipt).unwrap(),
                )
                .await
                .0
            }
            Ledger::Enforcement => {
                call(
                    app,
                    ENFORCEMENT,
                    ENFORCEMENT_PATH,
                    enforcement_result(generation).as_bytes(),
                )
                .await
                .0
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Ledger {
    Character,
    Store,
    Enforcement,
}

fn character_result(generation: u64) -> String {
    CHARACTER_RESULT.replace(
        r#""recovery_generation":"3""#,
        &format!(r#""recovery_generation":"{generation}""#),
    )
}

fn enforcement_result(generation: u64) -> String {
    ENFORCEMENT_RESULT.replace(
        r#""recovery_generation":1"#,
        &format!(r#""recovery_generation":{generation}"#),
    )
}

fn restore_values() -> Values {
    let mut values = values();
    values.extend(
        [
            ("PORTAL_CHARACTER_COMMANDS_ENABLED", "true"),
            ("PORTAL_CHARACTER_SERVICES_EXCHANGE_ENABLED", "true"),
            ("PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY", AUTHORITY),
            (
                CHARACTER_COMMAND_IDENTITIES,
                r#"{"commands.oteryn.internal":[]}"#,
            ),
            ("PORTAL_GAME_RESTORE_NOTICE_ENABLED", "true"),
            ("PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY", AUTHORITY),
            (RESTORE_IDENTITY, RESTORE),
            ("PORTAL_GAME_ENFORCEMENT_ENABLED", "true"),
            ("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE"]"#),
            (
                enforcement::READER_IDENTITY,
                "enforcement-reader.oteryn.internal",
            ),
            (enforcement::RESULTS_IDENTITY, ENFORCEMENT),
        ]
        .map(|(key, value)| (key.into(), value.into())),
    );
    values
}

fn notice(event: Uuid, restored: u64, generation: u64) -> String {
    NOTICE
        .replace("oteryn-game-eu1", AUTHORITY)
        .replace("018f2a10-0000-7000-8000-000000000001", &event.to_string())
        .replace(
            r#""restored_generation":"3""#,
            &format!(r#""restored_generation":"{restored}""#),
        )
        .replace(
            r#""new_recovery_generation":"4""#,
            &format!(r#""new_recovery_generation":"{generation}""#),
        )
}

async fn notice_status(app: &Router, notice: &str, pending: u64) {
    let (status, body) = call(app, RESTORE, restore::PATH, notice.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["reopened"], 3);
    assert_eq!(body["outstanding"], pending);
    assert_eq!(
        body["status"],
        if pending == 0 {
            "ACKNOWLEDGED"
        } else {
            "RECONCILING"
        }
    );
}

async fn acknowledgement(db: &Database, event: Uuid) -> Option<String> {
    sqlx::query_scalar(
        "SELECT acknowledged_at::text FROM character_restore_notices WHERE restore_event_id=$1",
    )
    .bind(event)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn inspect_restore_hold(db: &Database, event: Uuid, completed: bool) {
    use oteryn_characters::restore::operator::{Error, Operator};
    let staff = Uuid::parse_str(MODERATOR).unwrap();
    let owner = Uuid::parse_str(ACCOUNT).unwrap();
    let queue = Operator::new(db.pool.clone(), true);
    assert!(matches!(
        queue.inspect(owner, 0, 10).await,
        Err(Error::Denied)
    ));
    let off = Operator::new(db.pool.clone(), false);
    assert!(matches!(
        off.inspect(staff, 0, 10).await,
        Err(Error::Disabled)
    ));
    let rows = queue.inspect(staff, 0, 10).await.unwrap();
    let hold = rows.iter().find(|row| row.event_id == Some(event)).unwrap();
    assert_eq!(hold.releasable, completed);
}

struct OwnerPages {
    app: Router,
    character: Uuid,
    owner_cookie: String,
    stranger_cookie: String,
}

impl OwnerPages {
    async fn after_feed_refresh(db: &Database) -> Self {
        let owner = Uuid::parse_str(ACCOUNT).unwrap();
        let stranger = Uuid::parse_str(MODERATOR).unwrap();
        let character = Uuid::now_v7();
        let world = Uuid::now_v7();
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',
                     source_authority='lcfa',complete_through=$1,observed_at=$1,updated_at=clock_timestamp()")
            .bind(now).execute(&db.pool).await.unwrap();
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,
                     projection_revision,source_observed_at,content_digest) VALUES ($1,'lcfa','1','1',$2,$3)")
            .bind(owner).bind(now).bind(vec![0_u8; 32]).execute(&db.pool).await.unwrap();
        sqlx::query(
            "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
                     VALUES ($1,$2,$3,'Aldric','AVAILABLE')",
        )
        .bind(owner)
        .bind(character)
        .bind(world)
        .execute(&db.pool)
        .await
        .unwrap();
        let services = services::Services::new(
            db.pool.clone(),
            services::Settings {
                projection_enabled: true,
                projection_authority: PROJECTION.into(),
                clock_uncertainty_seconds: Some(0),
                freshness_seconds: Some(30),
                ..Default::default()
            },
        );
        services.ingest(format!(r#"{{"contract_version":2,"operation":"PublishCharacterServiceStateV2","source_authority":"{PROJECTION}","account_id":"{owner}","character_id":"{character}","projection_epoch":"1","projection_revision":"1","source_observed_at":"{now}","character_revision":"1","world_id":"{world}","name":"Aldric","sex":null,"lifecycle":"ACTIVE","deletion_operation_id":null,"deletion_scheduled_at":null,"deletion_effective_at":null}}"#).as_bytes(), false).await.unwrap();
        services.ingest(format!(r#"{{"contract_version":2,"operation":"PublishCharacterServiceWatermarkV2","source_authority":"{PROJECTION}","projection_epoch":"1","complete_through":"{now}","observed_at":"{now}"}}"#).as_bytes(), true).await.unwrap();

        let owner_token = "a".repeat(64);
        let stranger_token = "b".repeat(64);
        for (account, token) in [(owner, &owner_token), (stranger, &stranger_token)] {
            sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                         idle_expires_at,absolute_expires_at) VALUES ($1,$2,$3,'test',now()+interval '10 minutes',now()+interval '1 hour')")
                .bind(Sha256::digest(token.as_bytes()).to_vec())
                .bind(account).bind("c".repeat(64)).execute(&db.pool).await.unwrap();
        }
        let cookie = |token| format!("{}={token}", oteryn_web::session::COOKIE_NAME);
        let app = oteryn_web::router(
            oteryn_web::AppState {
                db: db.pool.clone(),
            },
            "static",
        );
        Self {
            app,
            character,
            owner_cookie: cookie(owner_token),
            stranger_cookie: cookie(stranger_token),
        }
    }

    async fn get(&self, path: &str, lang: &str, cookie: &str) -> (StatusCode, String) {
        use tower::ServiceExt as _;
        let request = axum::http::Request::get(path)
            .header(header::HOST, "portal.example.test")
            .header(header::ACCEPT_LANGUAGE, lang)
            .header(header::COOKIE, cookie)
            .body(axum::body::Body::empty())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn assert_ready(&self, enabled: bool, acknowledged: bool) {
        for lang in ["en", "pl"] {
            let path = format!("/{lang}/account/characters/{}/services", self.character);
            let (status, page) = self.get(&path, lang, &self.owner_cookie).await;
            let expected = match (enabled, acknowledged) {
                (false, _) => StatusCode::NOT_FOUND,
                (true, false) => StatusCode::SERVICE_UNAVAILABLE,
                (true, true) => StatusCode::OK,
            };
            assert_eq!(status, expected, "{lang} {page}");
            if enabled && acknowledged {
                assert!(page.contains("Aldric"));
                assert_eq!(
                    self.get(&path, lang, &self.stranger_cookie).await.0,
                    StatusCode::FORBIDDEN
                );
            }
            let (overview, page) = self.get("/account", lang, &self.owner_cookie).await;
            assert_eq!(overview, StatusCode::OK);
            let link = format!("/account/characters/{}/services", self.character);
            assert_eq!(page.contains(&link), enabled && acknowledged, "{lang}");
        }
    }
}

async fn final_receipt(first: [Ledger; 2], last: Ledger, historical: bool) {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::at_version(historical.then_some(PRE_BACKFILL))
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let values = restore_values();
    let app = db.app(&values).await;
    let receipts = Receipts::seed(&db, &app).await;
    let event = Uuid::now_v7();
    let notice = notice(event, 7, 8);
    notice_status(&app, &notice, 3).await;

    for receipt in first {
        assert_eq!(receipts.publish(&app, receipt, 8).await, StatusCode::OK);
        assert_eq!(acknowledgement(&db, event).await, None);
    }
    for ledger in [Ledger::Character, Ledger::Store, Ledger::Enforcement] {
        assert_eq!(
            receipts.publish(&app, ledger, 7).await,
            StatusCode::CONFLICT
        );
    }
    if historical {
        // Older Character-only acknowledgement, after Character and Store settled.
        sqlx::query("UPDATE character_restore_notices SET acknowledged_at=clock_timestamp() WHERE restore_event_id=$1")
            .bind(event)
            .execute(&db.pool)
            .await
            .unwrap();
        oteryn_db::MIGRATOR
            .run_to(BASE_MIGRATION, &db.pool)
            .await
            .unwrap();
        assert_eq!(acknowledgement(&db, event).await, None);
        oteryn_db::migrate(&db.pool).await.unwrap();
    }
    let mut disabled = values.clone();
    disabled.remove("PORTAL_GAME_ENFORCEMENT_ENABLED");
    let off = db.app(&disabled).await;
    assert_eq!(
        call(&off, RESTORE, restore::PATH, notice.as_bytes())
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        receipts.publish(&off, Ledger::Enforcement, 8).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(acknowledgement(&db, event).await, None);
    let pages = if historical {
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id)
             SELECT $1,id FROM roles WHERE key IN ('platform_admin','game_master_senior')",
        )
        .bind(Uuid::parse_str(MODERATOR).unwrap())
        .execute(&db.pool)
        .await
        .unwrap();
        inspect_restore_hold(&db, event, false).await;
        let pages = OwnerPages::after_feed_refresh(&db).await;
        pages
            .assert_ready(services::configured().enabled, false)
            .await;
        Some(pages)
    } else {
        None
    };

    // Recreate the listener and use the persisted evidence without a notice poll.
    drop(app);
    let worker = db.app(&values).await;
    let terminal = if historical {
        let pending = enforcement_result(8)
            .replace(r#""state":"APPLIED""#, r#""state":"ACCEPTED_PENDING""#)
            .replace(
                r#""result_code":"OK""#,
                r#""result_code":"PENDING_RUNTIME""#,
            );
        assert_eq!(
            call(&worker, ENFORCEMENT, ENFORCEMENT_PATH, pending.as_bytes())
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(acknowledgement(&db, event).await, None);
        let terminal =
            enforcement_result(8).replace(r#""receipt_revision":1"#, r#""receipt_revision":2"#);
        assert_eq!(
            call(&worker, RESTORE, ENFORCEMENT_PATH, terminal.as_bytes())
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(&worker, ENFORCEMENT, ENFORCEMENT_PATH, b"{}").await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(acknowledgement(&db, event).await, None);
        assert_eq!(
            call(&worker, ENFORCEMENT, ENFORCEMENT_PATH, terminal.as_bytes())
                .await
                .0,
            StatusCode::OK
        );
        Some(terminal)
    } else {
        assert_eq!(receipts.publish(&worker, last, 8).await, StatusCode::OK);
        None
    };
    let saved = acknowledgement(&db, event).await;
    assert!(
        saved.is_some(),
        "the final receipt must close the notice before any poll"
    );
    if let Some(terminal) = terminal {
        assert_eq!(
            call(&worker, ENFORCEMENT, ENFORCEMENT_PATH, terminal.as_bytes())
                .await
                .0,
            StatusCode::OK
        );
    } else {
        assert_eq!(receipts.publish(&worker, last, 8).await, StatusCode::OK);
    }
    assert_eq!(acknowledgement(&db, event).await, saved);
    if let Some(pages) = pages {
        inspect_restore_hold(&db, event, true).await;
        pages
            .assert_ready(services::configured().enabled, true)
            .await;
    }
    notice_status(&off, &notice, 0).await;
    let changed_notice = notice.replace("nas-2026-11-05.base", "other");
    assert_eq!(
        call(&off, RESTORE, restore::PATH, changed_notice.as_bytes())
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(acknowledgement(&db, event).await, saved);
    db.finish().await;
}

#[tokio::test]
async fn restore_receipts_enforcement_last_closes_historical_notice() {
    const CHILD: &str = "PORTAL_TEST_MIXED_RESTORE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!("{module}::restore_receipts_enforcement_last_closes_historical_notice");
        for enabled in ["true", "false"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--nocapture"])
                .env(CHILD, "1")
                .env("OTERYN_ENV", "testing")
                .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
                .env("OTERYN_ACCOUNT_OVERVIEW_ENABLED", "true")
                .env("OTERYN_LCFA_ENABLED", "true")
                .env("OTERYN_LCFA_SOURCE_AUTHORITY", "lcfa")
                .env("OTERYN_CHARACTER_SERVICES_ENABLED", enabled)
                .env("OTERYN_CHARACTER_SERVICES_EXCHANGE_ENABLED", "true")
                .env("OTERYN_CHARACTER_SERVICES_PROJECTION_ENABLED", "true")
                .env("OTERYN_CHARACTER_SERVICES_COMMAND_AUTHORITY", AUTHORITY)
                .env("OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY", PROJECTION)
                .env("OTERYN_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS", "0")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "services enabled={enabled}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    final_receipt(
        [Ledger::Character, Ledger::Store],
        Ledger::Enforcement,
        true,
    )
    .await;
}

#[tokio::test]
async fn restore_receipts_character_last_counts_enforcement() {
    final_receipt(
        [Ledger::Store, Ledger::Enforcement],
        Ledger::Character,
        false,
    )
    .await;
}

#[tokio::test]
async fn restore_receipts_store_last_counts_enforcement() {
    final_receipt(
        [Ledger::Character, Ledger::Enforcement],
        Ledger::Store,
        false,
    )
    .await;
}

#[tokio::test]
async fn restore_receipts_upgrade_closes_completed_old_notice_only() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::at_version(Some(BASE_MIGRATION))
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let app = db.app(&restore_values()).await;
    let receipts = Receipts::seed(&db, &app).await;
    let old = Uuid::now_v7();
    notice_status(&app, &notice(old, 7, 8), 3).await;
    for ledger in [Ledger::Character, Ledger::Store, Ledger::Enforcement] {
        assert_eq!(receipts.publish(&app, ledger, 8).await, StatusCode::OK);
    }
    assert_eq!(acknowledgement(&db, old).await, None);
    let open = Uuid::now_v7();
    notice_status(&app, &notice(open, 8, 9), 3).await;

    oteryn_db::migrate(&db.pool).await.unwrap();
    assert!(acknowledgement(&db, old).await.is_some());
    assert_eq!(acknowledgement(&db, open).await, None);
    db.finish().await;
}

#[tokio::test]
async fn restore_receipts_concurrent_workers_close_overlapping_notices() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let values = restore_values();
    let app = db.app(&values).await;
    let receipts = Receipts::seed(&db, &app).await;
    let earlier = Uuid::now_v7();
    let later = Uuid::now_v7();
    notice_status(&app, &notice(earlier, 7, 8), 3).await;
    notice_status(&app, &notice(later, 8, 9), 3).await;
    assert_eq!(
        receipts.publish(&app, Ledger::Character, 9).await,
        StatusCode::OK
    );
    assert_eq!(acknowledgement(&db, earlier).await, None);
    assert_eq!(acknowledgement(&db, later).await, None);

    let other_worker = db.app(&values).await;
    let (store, enforcement) = tokio::join!(
        receipts.publish(&app, Ledger::Store, 9),
        receipts.publish(&other_worker, Ledger::Enforcement, 9),
    );
    assert_eq!((store, enforcement), (StatusCode::OK, StatusCode::OK));
    assert!(acknowledgement(&db, earlier).await.is_some());
    assert!(acknowledgement(&db, later).await.is_some());
    db.finish().await;
}

#[tokio::test]
async fn restore_receipts_commit_failure_rolls_back_acknowledgement() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let app = db.app(&restore_values()).await;
    let receipts = Receipts::seed(&db, &app).await;
    let event = Uuid::now_v7();
    notice_status(&app, &notice(event, 7, 8), 3).await;
    for ledger in [Ledger::Character, Ledger::Store] {
        assert_eq!(receipts.publish(&app, ledger, 8).await, StatusCode::OK);
    }
    sqlx::raw_sql(
        "CREATE FUNCTION fail_receipt_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'test receipt commit failure'; END;
         $$;
         CREATE CONSTRAINT TRIGGER fail_receipt_commit AFTER INSERT ON support_enforcement_replacement_results
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION fail_receipt_commit();",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        receipts.publish(&app, Ledger::Enforcement, 8).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(acknowledgement(&db, event).await, None);
    assert_eq!(
        db.count("SELECT count(*) FROM support_enforcement_replacement_results")
            .await,
        0
    );
    sqlx::query("DROP TRIGGER fail_receipt_commit ON support_enforcement_replacement_results")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        receipts.publish(&app, Ledger::Enforcement, 8).await,
        StatusCode::OK
    );
    assert!(acknowledgement(&db, event).await.is_some());
    db.finish().await;
}
