use super::*;
use axum::body::to_bytes;
use oteryn_internal_api::guard::VerifiedClient;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

/// Mirror the configured router over explicit settings.
fn router_from_config(pool: PgPool, vars: Vec<(String, String)>) -> Router {
    let mut settings = Settings::from_lookup(|key| {
        vars.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
    });
    let identities = identities(vars.clone());
    settings.enabled &= identities.is_ok();
    router(pool, settings, Arc::new(identities.unwrap_or_default()))
}
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const REQUEST: &[u8] =
    include_bytes!("../../../../../docs/contracts/fixtures/sanction-export-v1/request.json");
const RESPONSE: &[u8] =
    include_bytes!("../../../../../docs/contracts/fixtures/sanction-export-v1/page.json");
const EMPTY: &[u8] =
    include_bytes!("../../../../../docs/contracts/fixtures/sanction-export-v1/empty.json");
fn map() -> TestResult<IdentityMap> {
    Ok(identities(vec![(
        "PORTAL_SANCTION_EXPORT_IDENTITY".into(),
        "sanctions.game.example.invalid".into(),
    )])?)
}
fn request(body: impl Into<Body>, identity: Option<&str>) -> TestResult<Request> {
    let mut req = Request::builder()
        .method("POST")
        .uri(PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.into())?;
    if let Some(san) = identity {
        req.extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
                san,
            )?));
    }
    Ok(req)
}
fn lazy_pool() -> TestResult<PgPool> {
    Ok(PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?)
}
fn app(pool: PgPool, enabled: bool) -> TestResult<Router> {
    Ok(router(pool, Settings { enabled }, Arc::new(map()?)))
}
#[tokio::test]
async fn sanction_export_disabled_503() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    assert!(!Settings::from_lookup(|_| None).enabled);
    let response = app(lazy_pool()?, false)?
        .oneshot(request(REQUEST, None)?)
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(to_bytes(response.into_body(), 256).await?.is_empty());
    let response = router(
        lazy_pool()?,
        Settings { enabled: true },
        Arc::new(IdentityMap::default()),
    )
    .oneshot(request(REQUEST, None)?)
    .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    for vars in [
        vec![],
        vec![("PORTAL_SANCTION_EXPORT_IDENTITY".into(), "bad name".into())],
        vec![
            (
                "PORTAL_SANCTION_EXPORT_IDENTITY".into(),
                "peer.example".into(),
            ),
            (
                "GAME_AUTH_CHARACTER_BOOTSTRAP_INTENT_MTLS_CLIENT_IDENTITY".into(),
                "peer.example".into(),
            ),
        ],
        vec![
            (
                "PORTAL_SANCTION_EXPORT_IDENTITY".into(),
                "peer.example".into(),
            ),
            ("OTERYN_ENV".into(), "testing".into()),
            ("PORTAL_NATIVE_PROTOCOL3_ENABLED".into(), "true".into()),
            ("PORTAL_NATIVE_RECOVERY_ENABLED".into(), "true".into()),
            (
                "GAME_AUTH_NATIVE_RECOVERY_LOCATOR_IDENTITIES".into(),
                r#"{"peer.example":[]}"#.into(),
            ),
        ],
    ] {
        assert!(identities(vars).is_err());
    }
    Ok(())
}
#[tokio::test]
async fn sanction_export_wrong_identity_refused() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    for identity in [None, Some("other.game.example.invalid")] {
        let mut req = request(REQUEST, identity)?;
        req.headers_mut().insert(
            "x-client-san",
            header::HeaderValue::from_static("sanctions.game.example.invalid"),
        );
        let response = app(lazy_pool()?, true)?.oneshot(req).await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(to_bytes(response.into_body(), 256).await?.is_empty());
    }
    Ok(())
}
#[tokio::test]
async fn sanction_export_bad_body_400() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let app = app(lazy_pool()?, true)?;
    for body in [
        "{}",
        r#"{"schema":"other","after":null,"limit":1}"#,
        r#"{"schema":"oteryn.sanction_stream_request.v1","after":null,"limit":0}"#,
        r#"{"schema":"oteryn.sanction_stream_request.v1","after":null,"limit":501}"#,
        r#"{"schema":"oteryn.sanction_stream_request.v1","after":"v1:01","limit":1}"#,
        r#"{"schema":"oteryn.sanction_stream_request.v1","after":"v1:9223372036854775808","limit":1}"#,
        r#"{"schema":"oteryn.sanction_stream_request.v1","after":null,"limit":1.0}"#,
        r#"{"schema":"oteryn.sanction_stream_request.v1","after":null,"limit":1,"limit":2}"#,
        r#"{"schema":"oteryn.sanction_stream_request.v1","after":null,"limit":1,"extra":true}"#,
        &" ".repeat(257),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                body.to_owned(),
                Some("sanctions.game.example.invalid"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
    }
    Ok(())
}
#[tokio::test]
async fn sanction_export_rate_limit_retry_after() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let app = app(lazy_pool()?, true)?;
    for _ in 0..1200 {
        assert_eq!(
            app.clone()
                .oneshot(request("{}", Some("sanctions.game.example.invalid"))?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let response = app
        .oneshot(request("{}", Some("sanctions.game.example.invalid"))?)
        .await?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[header::RETRY_AFTER], "60");
    Ok(())
}
struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
    actor: Uuid,
    owner: Uuid,
}
impl Database {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        Self::open(false).await
    }

    async fn open(full_schema: bool) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIP sanction export PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        let schema = format!("sanction_export_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(5)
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
            .await?;
        if full_schema {
            oteryn_db::migrate(&pool).await?;
        } else {
            for migration in [
                include_str!("../../../../migrations/20261105155256_t03_accounts.sql"),
                include_str!("../../../../migrations/20261105170000_t10_rbac_audit.sql"),
                include_str!("../../../../migrations/20261105190100_t19_native_admissions.sql"),
                include_str!("../../../../migrations/20261105220235_t34_sanctions.sql"),
                include_str!("../../../../migrations/20261105220236_t34b_appeals.sql"),
                include_str!(
                    "../../../../migrations/20261105231600_support_sanction_revisions.sql"
                ),
                include_str!("../../../../migrations/20261111140002_n009_sanction_export.sql"),
                include_str!("../../../../migrations/20261105144852_t02_web_sessions.sql"),
                include_str!("../../../../migrations/20261105220221_t08_sessions.sql"),
                include_str!("../../../../migrations/20261105220202_t04_login_guard.sql"),
                include_str!(
                    "../../../../migrations/20261105220209_accounts_native_security_generation.sql"
                ),
                include_str!("../../../../migrations/20261105220213_t06_mfa.sql"),
            ] {
                sqlx::raw_sql(migration).execute(&pool).await?;
            }
            sqlx::query(crate::sanctions::tests::AUDIT_ACTOR_SOURCE_COLUMN)
                .execute(&pool)
                .await?;
            let session_generation =
                include_str!("../../../../migrations/20261115110002_fix_02_identity.sql")
                    .lines()
                    .find(|line| {
                        line.starts_with(
                            "ALTER TABLE web_sessions ADD COLUMN authorization_generation",
                        )
                    })
                    .ok_or("session generation migration missing")?;
            sqlx::raw_sql(session_generation).execute(&pool).await?;
            let expiry_migration = include_str!(
                "../../../../migrations/20261115120016_fix_a2-15-migrations_reminders_and_expiry.sql"
            )
            .split_once("-- SANCTION EXPIRY CANDIDATES")
            .ok_or("expiry migration section missing")?
            .1;
            sqlx::raw_sql(expiry_migration).execute(&pool).await?;
        }
        let actor = Uuid::now_v7();
        let owner = Uuid::parse_str("019a0000-0000-7000-8000-000000000002")?;
        for id in [actor, owner] {
            sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES ($1,$2,'synthetic-hash','active','en',now())").bind(id).bind(format!("{id}@example.invalid")).execute(&pool).await?;
        }
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'").bind(actor).execute(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
            actor,
            owner,
        }))
    }
    async fn insert(
        &self,
        conn: &mut sqlx::PgConnection,
        id: Uuid,
        category: &str,
        reason: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO sanctions(id,account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES ($1,$2,$3,'active',$4,to_timestamp(1700000000),to_timestamp(1700000060),$5)")
            .bind(id).bind(self.owner).bind(category).bind(reason).bind(self.actor).execute(conn).await?;
        Ok(())
    }
    async fn add(&self, category: &str, reason: &str) -> Result<Uuid, sqlx::Error> {
        let id = Uuid::now_v7();
        let mut conn = self.pool.acquire().await?;
        self.insert(&mut conn, id, category, reason).await?;
        Ok(id)
    }
    async fn cleanup(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
async fn page(db: &Database, after: Option<i64>, limit: i64) -> TestResult<serde_json::Value> {
    Ok(serde_json::from_slice(
        &read_page(&db.pool, Page { after, limit }).await?,
    )?)
}
#[tokio::test]
async fn sanction_export_paging_cursor_stable() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let first = db.add("warning", "Public warning").await?;
    let mut pending = db.pool.begin().await?;
    db.insert(
        &mut pending,
        Uuid::now_v7(),
        "suspension",
        "Public suspension",
    )
    .await?;
    let visible = page(&db, None, 500).await?;
    assert_eq!(
        visible["items"]
            .as_array()
            .ok_or("items must be an array")?
            .len(),
        1
    );
    assert_eq!(visible["items"][0]["sanction_stream_id"], first.to_string());
    let pool = db.pool.clone();
    let owner = db.owner;
    let actor = db.actor;
    let mut later = tokio::spawn(async move {
        sqlx::query("INSERT INTO sanctions(id,account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES ($1,$2,'warning','active','Later public warning',to_timestamp(1700000000),to_timestamp(1700000060),$3)").bind(Uuid::now_v7()).bind(owner).bind(actor).execute(&pool).await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut later)
            .await
            .is_err()
    );
    pending.commit().await?;
    later.await??;
    let second = page(&db, Some(1), 1).await?;
    let third = page(&db, Some(2), 1).await?;
    assert_eq!(second["next_cursor"], "v1:2");
    assert_eq!(third["next_cursor"], "v1:3");
    assert_eq!(page(&db, Some(1), 1).await?, second);
    assert_eq!(
        page(&db, Some(3), 500).await?["next_cursor"],
        serde_json::Value::Null
    );
    let mut rollback = db.pool.begin().await?;
    db.insert(
        &mut rollback,
        Uuid::now_v7(),
        "warning",
        "Rolled back warning",
    )
    .await?;
    rollback.rollback().await?;
    db.add("warning", "Committed warning").await?;
    assert_eq!(page(&db, Some(3), 500).await?["next_cursor"], "v1:4");
    db.cleanup().await
}
#[tokio::test]
async fn sanction_export_revision_on_revoke_and_appeal() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open(true).await? else {
        return Ok(());
    };
    let id = db.add("suspension", "Public suspension").await?;
    let service = super::super::Service::new(
        db.pool.clone(),
        super::super::Features {
            sanctions: true,
            game_access: false,
        },
    );
    service
        .revoke(
            oteryn_admin::rbac::CheckContext {
                account: db.actor,
                require_staff_mfa: true,
                mfa_verified: true,
                session_proof: Some(crate::test_staff::proof(&db.pool, db.actor).await?),
            },
            Uuid::now_v7(),
            id,
            1,
        )
        .await?;
    let appeals = crate::appeals::Appeals { enabled: true };
    let mut tx = db.pool.begin().await?;
    appeals.register(&mut tx, id, db.owner).await?;
    sqlx::query("UPDATE support_appeal_workflows SET status='requested',message='Player appeal' WHERE sanction_id=$1").bind(id).execute(&mut *tx).await?;
    sqlx::query("UPDATE support_appeal_workflows SET status='rejected',outcome='Private outcome detail' WHERE sanction_id=$1").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    let result = page(&db, None, 500).await?;
    let items = result["items"].as_array().ok_or("items must be an array")?;
    assert_eq!(items.len(), 3);
    for (i, item) in items.iter().enumerate() {
        assert_eq!(item["decision_revision"], i + 1);
        assert_eq!(item["revoked"], i > 0);
        assert_eq!(item["reason_text"], "Public suspension");
    }
    let accepted = db.add("warning", "Appealed public warning").await?;
    let mut tx = db.pool.begin().await?;
    appeals.register(&mut tx, accepted, db.owner).await?;
    sqlx::query("UPDATE support_appeal_workflows SET status='accepted',message='Player appeal',outcome='Accepted outcome' WHERE sanction_id=$1").bind(accepted).execute(&mut *tx).await?;
    tx.commit().await?;
    assert_eq!(page(&db, Some(4), 500).await?["items"][0]["revoked"], true);
    db.add("restriction", "Private platform restriction")
        .await?;
    assert_eq!(
        page(&db, None, 500).await?["items"]
            .as_array()
            .ok_or("items must be an array")?
            .len(),
        5
    );
    db.cleanup().await
}
#[tokio::test]
async fn sanction_export_reason_text_limits() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    assert!(valid_reason(&"ą".repeat(60)));
    for reason in [
        "".to_owned(),
        "ą".repeat(61),
        "x\ny".into(),
        "x\u{0085}y".into(),
    ] {
        assert!(!valid_reason(&reason));
    }
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    db.add("warning", &format!("\n{}\tSuffix", "ą".repeat(100)))
        .await?;
    assert_eq!(
        page(&db, None, 500).await?["items"][0]["reason_text"],
        "ą".repeat(60)
    );
    assert!(db.add("warning", "\n\t").await.is_err());
    db.add("warning", "x\u{0085}y").await?;
    assert_eq!(
        page(&db, Some(1), 500).await?["items"][0]["reason_text"],
        "x y"
    );
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        set_public_reason(&mut tx, Uuid::now_v7(), 0, "Public reason").await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        set_public_reason(&mut tx, Uuid::now_v7(), 1, &"a".repeat(121)).await,
        Err(Error::Invalid)
    ));
    tx.rollback().await?;
    db.cleanup().await
}
#[tokio::test]
async fn sanction_export_fixtures_match() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    assert_eq!(
        Page::decode(&canonical::decode(REQUEST, 256, 4)?)?,
        Page {
            after: None,
            limit: 1
        }
    );
    let configured = |pool, route_enabled: &str, ingest: &str, analytics: &str| {
        router_from_config(
            pool,
            vec![
                (
                    "PORTAL_SANCTION_EXPORT_ENABLED".into(),
                    route_enabled.into(),
                ),
                (
                    "PORTAL_SANCTION_EXPORT_IDENTITY".into(),
                    "sanctions.game.example.invalid".into(),
                ),
                ("OTERYN_ADMIN_ANALYTICS_INGEST".into(), ingest.into()),
                ("OTERYN_ADMIN_ANALYTICS_PEER_SAN".into(), analytics.into()),
            ],
        )
    };
    for (route, ingest, analytics, peer, expected) in [
        (
            "true",
            "false",
            "",
            Some("sanctions.game.example.invalid"),
            StatusCode::BAD_REQUEST,
        ),
        (
            "true",
            "false",
            "",
            Some("unrelated.test"),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "false",
            "false",
            "",
            Some("sanctions.game.example.invalid"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "true",
            "true",
            "",
            Some("sanctions.game.example.invalid"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "true",
            "false",
            "sanctions.game.example.invalid",
            Some("sanctions.game.example.invalid"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let response = configured(lazy_pool()?, route, ingest, analytics)
            .oneshot(request("{}", peer)?)
            .await?;
        assert_eq!(response.status(), expected);
    }
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    assert_eq!(
        read_page(
            &db.pool,
            Page {
                after: None,
                limit: 1
            }
        )
        .await?,
        EMPTY
    );
    let id = Uuid::parse_str("019a0000-0000-7000-8000-000000000001")?;
    let mut conn = db.pool.acquire().await?;
    db.insert(&mut conn, id, "suspension", "Public rules violation")
        .await?;
    drop(conn);
    let response = configured(db.pool.clone(), "true", "false", "")
        .oneshot(request(REQUEST, Some("sanctions.game.example.invalid"))?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "no-store, private"
    );
    assert_eq!(
        to_bytes(response.into_body(), MAX_RESPONSE).await?.as_ref(),
        RESPONSE
    );
    db.cleanup().await
}
#[tokio::test]
async fn sanction_export_typed_revisions_and_private_notation() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use super::super::{Features, SanctionAction, SanctionIntent, Service};
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let service = Service::new(
        db.pool.clone(),
        Features {
            sanctions: true,
            game_access: false,
        },
    );
    let mut tx = db.pool.begin().await?;
    let mut intent = SanctionIntent {
        account: db.owner,
        sanction_id: Uuid::now_v7(),
        character: None,
        action: SanctionAction::Ban {
            expires_at_ms: None,
        },
    };
    service.allocate_and_record(&mut tx, &intent).await?;
    set_public_reason(&mut tx, intent.sanction_id, 42, "Public ban reason").await?;
    intent.action = SanctionAction::Unban;
    service.allocate_and_record(&mut tx, &intent).await?;
    tx.commit().await?;
    let items = page(&db, None, 500).await?;
    assert_eq!(items["items"][0]["kind"], 4);
    assert_eq!(items["items"][1]["revoked"], true);
    assert_eq!(items["items"][1]["decision_revision"], 2);
    let mut tx = db.pool.begin().await?;
    intent.sanction_id = Uuid::now_v7();
    intent.action = SanctionAction::Notation;
    service.allocate_and_record(&mut tx, &intent).await?;
    set_public_reason(&mut tx, intent.sanction_id, 42, "Staff-only notation").await?;
    tx.commit().await?;
    assert_eq!(
        page(&db, None, 500).await?["items"]
            .as_array()
            .ok_or("items must be an array")?
            .len(),
        2
    );
    db.cleanup().await
}

#[tokio::test]
async fn sanction_export_namelock_and_immutable_journal() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use super::super::{Features, SanctionAction, SanctionIntent, Service};
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let service = Service::new(
        db.pool.clone(),
        Features {
            sanctions: true,
            game_access: false,
        },
    );
    let mut tx = db.pool.begin().await?;
    let mut intent = SanctionIntent {
        account: db.owner,
        sanction_id: Uuid::now_v7(),
        character: Some(Uuid::now_v7()),
        action: SanctionAction::Namelock {
            expires_at_ms: None,
        },
    };
    service.allocate_and_record(&mut tx, &intent).await?;
    set_public_reason(&mut tx, intent.sanction_id, 65535, "Public name rule").await?;
    intent.action = SanctionAction::LiftNamelock;
    service.allocate_and_record(&mut tx, &intent).await?;
    tx.commit().await?;
    let result = page(&db, None, 500).await?;
    assert_eq!(result["items"][0]["kind"], 5);
    assert_eq!(
        result["items"][0]["character_id"],
        intent.character.ok_or("character is required")?.to_string()
    );
    assert_eq!(result["items"][0]["ends_at_ms"], serde_json::Value::Null);
    assert_eq!(result["items"][1]["revoked"], true);
    assert!(
        sqlx::query("UPDATE support_sanction_export_revisions SET revoked=false")
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM support_sanction_export_revisions")
            .execute(&db.pool)
            .await
            .is_err()
    );
    db.cleanup().await
}

#[test]
fn sanction_export_full_page_byte_bound() -> TestResult {
    let raw = serde_json::from_slice::<serde_json::Value>(RESPONSE)?;
    let mut item = raw["items"][0].clone();
    item["decision_revision"] = i64::MAX.into();
    item["character_id"] = "019a0000-0000-7000-8000-000000000003".into();
    item["kind"] = 3.into();
    item["reason_code"] = 65535.into();
    item["starts_at_ms"] = (i64::MAX - 1).into();
    item["ends_at_ms"] = i64::MAX.into();
    for (reason, expected_count) in [("a".repeat(120), Some(500)), ("\\".repeat(120), None)] {
        item["reason_text"] = reason.into();
        let value = canonical::decode(&serde_json::to_vec(&item)?, 1024, 4)?;
        let bytes = encode_page((1..=500).map(|n| (n, value.clone())).collect())?;
        assert!(bytes.len() <= 256 * 1024);
        let page: serde_json::Value = serde_json::from_slice(&bytes)?;
        let count = page["items"]
            .as_array()
            .ok_or("items must be an array")?
            .len();
        if let Some(expected) = expected_count {
            assert_eq!(count, expected);
        } else {
            assert!(count < 500);
        }
        assert_eq!(page["next_cursor"], format!("v1:{count}"));
        let bytes = encode_page((1..=200).map(|n| (n, value.clone())).collect())?;
        let page: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(
            page["items"]
                .as_array()
                .ok_or("items must be an array")?
                .len(),
            200
        );
    }
    Ok(())
}
#[tokio::test]
async fn sanction_export_reused_internal_identities_503() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    for key in [
        "PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_MTLS_CLIENT_IDENTITY",
        "PRODUCTS_ENTITLEMENTS_LOYALTY_SNAPSHOT_MTLS_CLIENT_IDENTITY",
        "GAME_AUTH_NATIVE_EVIDENCE_MTLS_CLIENT_IDENTITY",
        "GAME_AUTH_CHARACTER_BOOTSTRAP_INTENT_MTLS_CLIENT_IDENTITY",
        "PORTAL_GAME_COINS_IDENTITIES",
    ] {
        let san = "sanctions.game.example.invalid";
        let other = if key.ends_with("_IDENTITIES") {
            format!("{{\"{san}\":[]}}")
        } else {
            san.into()
        };
        let config = identities(vec![
            ("PORTAL_SANCTION_EXPORT_IDENTITY".into(), san.into()),
            (key.into(), other),
        ]);
        assert!(config.is_err());
        let response = router(
            lazy_pool()?,
            Settings {
                enabled: config.is_ok(),
            },
            Arc::new(config.unwrap_or_default()),
        )
        .oneshot(request(REQUEST, Some(san))?)
        .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{key}");
    }
    Ok(())
}

#[tokio::test]
async fn nwave_lifted_sanction_requires_new_identity() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use super::super::{Features, SanctionAction, SanctionIntent, Service};
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let service = Service::new(
        db.pool.clone(),
        Features {
            sanctions: true,
            game_access: false,
        },
    );
    for (active, lifted, character) in [
        (
            SanctionAction::Ban {
                expires_at_ms: None,
            },
            SanctionAction::Unban,
            None,
        ),
        (
            SanctionAction::Namelock {
                expires_at_ms: None,
            },
            SanctionAction::LiftNamelock,
            Some(Uuid::now_v7()),
        ),
    ] {
        let mut intent = SanctionIntent {
            account: db.owner,
            sanction_id: Uuid::now_v7(),
            character,
            action: active.clone(),
        };
        let mut tx = db.pool.begin().await?;
        service.allocate_and_record(&mut tx, &intent).await?;
        set_public_reason(&mut tx, intent.sanction_id, 42, "Public rule").await?;
        intent.action = lifted;
        let lift = service.allocate_and_record(&mut tx, &intent).await?;
        assert_eq!(
            service
                .record_at_revision(&mut tx, &intent, lift.revision)
                .await?,
            lift
        );
        tx.commit().await?;
        intent.action = active;
        let mut tx = db.pool.begin().await?;
        assert!(matches!(
            service.allocate_and_record(&mut tx, &intent).await,
            Err(super::super::Error::Conflict)
        ));
        tx.rollback().await?;
        intent.sanction_id = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        service.allocate_and_record(&mut tx, &intent).await?;
        set_public_reason(&mut tx, intent.sanction_id, 42, "New public rule").await?;
        tx.commit().await?;
    }
    let result = page(&db, None, 500).await?;
    let items = result["items"].as_array().ok_or("items required")?;
    assert_eq!(items.len(), 6);
    for group in items.chunks(3) {
        assert_eq!(
            group[0]["sanction_stream_id"],
            group[1]["sanction_stream_id"]
        );
        assert_eq!(group[1]["revoked"], true);
        assert_ne!(
            group[1]["sanction_stream_id"],
            group[2]["sanction_stream_id"]
        );
        assert_eq!(group[2]["revoked"], false);
        assert_eq!(group[2]["decision_revision"], 1);
    }
    db.cleanup().await
}

#[tokio::test]
async fn sanction_export_temporary_namelock_revokes_on_expiry() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use super::super::{Features, SanctionAction, SanctionIntent, Service};
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let service = Service::new(
        db.pool.clone(),
        Features {
            sanctions: true,
            game_access: false,
        },
    );
    let mut tx = db.pool.begin().await?;
    let ends: i64 = sqlx::query_scalar(
        "SELECT floor(extract(epoch FROM clock_timestamp()+interval '1 hour')*1000)::bigint",
    )
    .fetch_one(&mut *tx)
    .await?;
    let intent = SanctionIntent {
        account: db.owner,
        sanction_id: Uuid::parse_str("019a0000-0000-7000-8000-000000000003")?,
        character: Some(Uuid::parse_str("019a0000-0000-7000-8000-000000000004")?),
        action: SanctionAction::Namelock {
            expires_at_ms: Some(ends),
        },
    };
    service.allocate_and_record(&mut tx, &intent).await?;
    sqlx::query("UPDATE support_sanction_revisions SET decision_at=to_timestamp(1700000000) WHERE sanction_id=$1")
        .bind(intent.sanction_id).execute(&mut *tx).await?;
    set_public_reason(&mut tx, intent.sanction_id, 42, "Temporary name rule").await?;
    tx.commit().await?;
    let initial = page(&db, None, 500).await?;
    assert_eq!(initial["items"][0]["revoked"], false);
    assert_eq!(initial["items"][0]["ends_at_ms"], serde_json::Value::Null);
    // Move the stored deadline into the past without sleeping. The normal
    // decision writer rejects already-expired input; this models elapsed time.
    sqlx::query("UPDATE support_sanction_revisions SET expires_at=to_timestamp(1700000060) WHERE sanction_id=$1")
        .bind(intent.sanction_id).execute(&db.pool).await?;
    sqlx::query("UPDATE support_sanction_export_expiry_candidates SET expires_at=to_timestamp(1700000060) WHERE sanction_stream_id=$1")
        .bind(intent.sanction_id).execute(&db.pool).await?;
    let after: i64 = initial["next_cursor"]
        .as_str()
        .ok_or("cursor required")?
        .strip_prefix("v1:")
        .ok_or("cursor version")?
        .parse()?;
    let mut publisher = db.pool.begin().await?;
    sqlx::query("SELECT position FROM support_sanction_export_counter WHERE singleton FOR UPDATE")
        .execute(&mut *publisher)
        .await?;
    let while_publishing =
        tokio::time::timeout(Duration::from_secs(1), page(&db, Some(after), 500)).await??;
    assert!(
        while_publishing["items"]
            .as_array()
            .ok_or("items")?
            .is_empty()
    );
    publisher.rollback().await?;
    let expired = page(&db, Some(after), 500).await?;
    assert_eq!(expired["items"].as_array().ok_or("items")?.len(), 1);
    assert_eq!(expired["items"][0]["revoked"], true);
    assert_eq!(expired["items"][0]["decision_revision"], 2);
    assert_eq!(expired["items"][0]["ends_at_ms"], serde_json::Value::Null);
    assert_eq!(
        read_page(
            &db.pool,
            Page {
                after: Some(after),
                limit: 500
            }
        )
        .await?,
        include_bytes!(
            "../../../../../docs/contracts/fixtures/sanction-export-v1/expired-namelock.json"
        )
    );
    let mut tx = db.pool.begin().await?;
    assert!(
        matches!(
            service.allocate_and_record(&mut tx, &intent).await,
            Err(super::super::Error::Conflict)
        ),
        "an expired namelock needs a new stream identity"
    );
    tx.rollback().await?;
    // A publisher that started before expiry can have waited behind the poll's
    // counter lock. The publication trigger must reject revival after revocation
    // even if that writer's earlier application-level eligibility check passed.
    let mut delayed = db.pool.begin().await?;
    let revival = sqlx::query("INSERT INTO support_sanction_revisions(account_id,revision,sanction_id,intent,active,decision_at,expires_at) SELECT account_id,revision+1,sanction_id,intent,true,clock_timestamp(),clock_timestamp()+interval '1 hour' FROM support_sanction_revisions WHERE sanction_id=$1 ORDER BY revision DESC LIMIT 1")
        .bind(intent.sanction_id).execute(&mut *delayed).await;
    assert!(
        revival.is_err(),
        "a delayed writer revived an automatically revoked stream"
    );
    delayed.rollback().await?;
    assert_eq!(
        page(&db, None, 500).await?["items"]
            .as_array()
            .ok_or("items")?
            .len(),
        2
    );
    db.cleanup().await
}

#[tokio::test]
async fn postgres_expiry_candidates_bound_work_with_permanent_history() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use super::super::{Features, SanctionAction, SanctionIntent, Service};
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    // Permanent, already-revoked streams are deliberately much larger than the
    // foreground batch. They must never become expiry work again.
    sqlx::query("INSERT INTO support_sanction_export_revisions(position,sanction_stream_id,decision_revision,account_id,character_id,kind,reason_code,reason_text,starts_at_ms,revoked) SELECT n,uuidv7(),1,$1,uuidv7(),5,42,'Name rule',1700000000000,true FROM generate_series(1,20000) n")
        .bind(db.owner).execute(&db.pool).await?;
    sqlx::query("UPDATE support_sanction_export_counter SET position=20000")
        .execute(&db.pool)
        .await?;
    let service = Service::new(
        db.pool.clone(),
        Features {
            sanctions: true,
            game_access: false,
        },
    );
    let ends: i64 = sqlx::query_scalar(
        "SELECT floor(extract(epoch FROM clock_timestamp()+interval '1 hour')*1000)::bigint",
    )
    .fetch_one(&db.pool)
    .await?;
    for _ in 0..503 {
        let mut tx = db.pool.begin().await?;
        let intent = SanctionIntent {
            account: db.owner,
            sanction_id: Uuid::now_v7(),
            character: Some(Uuid::now_v7()),
            action: SanctionAction::Namelock {
                expires_at_ms: Some(ends),
            },
        };
        service.allocate_and_record(&mut tx, &intent).await?;
        set_public_reason(&mut tx, intent.sanction_id, 42, "Temporary name rule").await?;
        tx.commit().await?;
    }
    // Model elapsed time in both the authoritative decision and its expiry index.
    sqlx::query(
        "UPDATE support_sanction_revisions SET expires_at=decision_at+interval '1 millisecond'",
    )
    .execute(&db.pool)
    .await?;
    sqlx::query("UPDATE support_sanction_export_expiry_candidates SET expires_at=statement_timestamp()-interval '1 second'")
        .execute(&db.pool).await?;
    let before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM support_sanction_export_expiry_candidates")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(before, 503);
    // Verify the bounded query uses the due index, independently of the journal.
    let mut tx = db.pool.begin().await?;
    sqlx::query("SET LOCAL enable_seqscan=off")
        .execute(&mut *tx)
        .await?;
    let plan: Vec<(String,)> = sqlx::query_as("EXPLAIN (ANALYZE, COSTS OFF) SELECT position FROM support_sanction_export_expiry_candidates WHERE expires_at<=statement_timestamp() ORDER BY expires_at,sanction_stream_id LIMIT 500")
        .fetch_all(&mut *tx).await?;
    assert!(
        plan.iter()
            .any(|r| r.0.contains("support_sanction_export_expiry_due"))
    );
    tx.rollback().await?;
    // A poll must not rediscover authoritative state, even if that permanent
    // history is unavailable. The old journal/lateral query blocks on this lock.
    let mut history = db.pool.begin().await?;
    sqlx::query("LOCK TABLE support_sanction_revisions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *history)
        .await?;
    let mut poll = db.pool.begin().await?;
    tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query("SELECT support_sanction_export_expire_namelocks()").execute(&mut *poll),
    )
    .await??;
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM support_sanction_export_expiry_candidates")
            .fetch_one(&mut *poll)
            .await?;
    assert_eq!(remaining, 3, "exactly one bounded batch must be reconciled");
    // Start an actual publisher while the poll owns the publication counter.
    let publisher = async {
        let mut tx = db.pool.begin().await?;
        db.insert(&mut tx, Uuid::now_v7(), "warning", "Concurrent warning")
            .await?;
        tx.commit().await
    };
    let release = async { poll.commit().await };
    let (published, released) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(publisher, release)
    })
    .await?;
    published?;
    released?;
    history.rollback().await?;
    sqlx::query("SELECT support_sanction_export_expire_namelocks()")
        .execute(&db.pool)
        .await?;
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM support_sanction_export_expiry_candidates")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(remaining, 0);
    let after: i64 = sqlx::query_scalar("SELECT position FROM support_sanction_export_counter")
        .fetch_one(&db.pool)
        .await?;
    let mut history = db.pool.begin().await?;
    sqlx::query("LOCK TABLE support_sanction_revisions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *history)
        .await?;
    let caught_up =
        tokio::time::timeout(Duration::from_secs(2), page(&db, Some(after), 1)).await??;
    assert_eq!(
        caught_up["items"].as_array().ok_or("items required")?.len(),
        0
    );
    history.rollback().await?;
    db.cleanup().await?;
    eprintln!(
        "PG postgres_expiry_candidates_bound_work_with_permanent_history {:?}",
        started.elapsed()
    );
    Ok(())
}

#[test]
fn recovery_locator_metadata_does_not_disable_export() -> TestResult {
    let vars = vec![
        (
            "PORTAL_SANCTION_EXPORT_IDENTITY".into(),
            "export.oteryn.internal".into(),
        ),
        (
            "GAME_AUTH_NATIVE_RECOVERY_LOCATOR_IDENTITIES".into(),
            r#"{"locator.oteryn.internal":["019c0000-0000-7000-8000-000000000001/019c0000-0000-7000-8000-000000000002"]}"#.into(),
        ),
        (
            "PORTAL_NATIVE_RECOVERY_LOCATOR_IDENTITIES".into(),
            r#"{"locator.oteryn.internal":"game-node-1"}"#.into(),
        ),
    ];
    assert!(identities(vars).is_ok());
    Ok(())
}

#[tokio::test]
async fn typed_decision_publishes_atomically_and_never_backfills() -> TestResult {
    use super::super::{
        EnforcementAction, EnforcementTarget, EnforcementTerms, Error as DecisionError, Features,
        Service,
        enforcement::{Profile, Profiles},
    };
    use oteryn_admin::rbac::CheckContext;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open(true).await? else {
        return Ok(());
    };
    sqlx::raw_sql("UPDATE account_character_feed SET highest_epoch='1', watermark_epoch='1',source_authority='game',complete_through=extract(epoch FROM clock_timestamp())::bigint,observed_at=extract(epoch FROM clock_timestamp())::bigint WHERE id=1").execute(&db.pool).await?;
    let character = Uuid::now_v7();
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES ($1,'game','1','1',0,decode(repeat('00',32),'hex'))")
        .bind(db.owner).execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Test Character','AVAILABLE')")
        .bind(db.owner).bind(character).bind(Uuid::now_v7()).execute(&db.pool).await?;
    let context = CheckContext {
        account: db.actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(crate::test_staff::proof(&db.pool, db.actor).await?),
    };
    let features = Features {
        sanctions: true,
        game_access: true,
    };
    let local = Service::new(db.pool.clone(), features);
    let enabled = Service::new(db.pool.clone(), features)
        .with_enforcement_profiles(Profiles::parse(Some(r#"["MUTE","JAIL"]"#))?);
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint")
            .fetch_one(&db.pool)
            .await?;
    let terms = EnforcementTerms {
        effective_at_ms: now,
        expires_at_ms: now + 600_000,
        reason_code: 7,
        public_reason: "Rules violation",
        policy_revision: 2,
    };
    let apply = EnforcementAction::Apply {
        target: EnforcementTarget {
            account: db.owner,
            character,
            profile: Profile::Mute,
        },
        terms,
    };
    let request = Uuid::now_v7();
    let denied = CheckContext {
        mfa_verified: false,
        ..context
    };
    assert!(matches!(
        enabled.decide_enforcement(denied, request, apply).await,
        Err(DecisionError::Denied)
    ));
    let nonstaff = CheckContext {
        account: db.owner,
        session_proof: Some(crate::test_staff::proof(&db.pool, db.owner).await?),
        ..context
    };
    assert!(
        enabled
            .decide_enforcement(nonstaff, request, apply)
            .await
            .is_err()
    );

    // Fail the last journal insert and prove that the earlier writes rollback.
    sqlx::raw_sql("ALTER TABLE support_enforcement_commands ADD CONSTRAINT reject_mute CHECK (profile <> 'MUTE')")
        .execute(&db.pool).await?;
    assert!(
        enabled
            .decide_enforcement(context, request, apply)
            .await
            .is_err()
    );
    assert_eq!(page(&db, None, 20).await?["items"], serde_json::json!([]));
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE request_id=$1")
        .bind(request)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(audits, 0);
    let decisions: i64 = sqlx::query_scalar("SELECT count(*) FROM support_enforcement_decisions")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(decisions, 0);
    sqlx::raw_sql("ALTER TABLE support_enforcement_commands DROP CONSTRAINT reject_mute")
        .execute(&db.pool)
        .await?;

    let first = enabled.decide_enforcement(context, request, apply).await?;
    assert!(
        enabled
            .decide_enforcement(context, request, apply)
            .await
            .is_err()
    );
    let rescheduled = EnforcementTerms {
        expires_at_ms: terms.expires_at_ms + 1000,
        ..terms
    };
    let replace = EnforcementAction::Replace {
        current: first,
        terms: rescheduled,
    };
    let second = enabled
        .decide_enforcement(context, Uuid::now_v7(), replace)
        .await?;
    assert!(
        enabled
            .decide_enforcement(context, Uuid::now_v7(), replace)
            .await
            .is_err()
    );

    let jail = local
        .decide_enforcement(
            context,
            Uuid::now_v7(),
            EnforcementAction::Apply {
                target: EnforcementTarget {
                    account: db.owner,
                    character,
                    profile: Profile::Jail,
                },
                terms,
            },
        )
        .await?;
    assert!(
        enabled
            .decide_enforcement(
                context,
                Uuid::now_v7(),
                EnforcementAction::Replace {
                    current: jail,
                    terms: rescheduled,
                }
            )
            .await
            .is_ok()
    );
    let published = page(&db, None, 20).await?;
    let items = published["items"]
        .as_array()
        .ok_or("items must be an array")?;
    let commands: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT command FROM support_enforcement_commands ORDER BY position")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(items.len(), 2);
    assert_eq!(commands.len(), items.len());
    for (bytes, item) in commands.iter().zip(items) {
        let cmd: serde_json::Value = serde_json::from_slice(bytes)?;
        assert_eq!(cmd["sanction_stream_id"], item["sanction_stream_id"]);
        assert_eq!(cmd["decision_revision"], item["decision_revision"]);
        assert_eq!(cmd["character_id"], item["character_id"]);
        assert_eq!(cmd["reason_code"], item["reason_code"]);
        assert_eq!(cmd["expires_at_ms"], item["ends_at_ms"]);
        assert_eq!(item["kind"], 1);
        let audit: serde_json::Value =
            sqlx::query_scalar("SELECT after FROM audit_log WHERE id=$1")
                .bind(serde_json::from_value::<Uuid>(cmd["audit_ref"].clone())?)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(audit["sanction_stream_id"], item["sanction_stream_id"]);
        assert_eq!(audit["decision_revision"], item["decision_revision"]);
    }
    let last: serde_json::Value = serde_json::from_slice(&commands[1])?;
    assert_eq!(last["intent"], "REPLACE");
    assert_eq!(last["prior_decision_revision"], first.revision);
    assert_eq!(last["decision_revision"], second.revision);
    assert!(matches!(
        enabled
            .decide_enforcement(
                context,
                Uuid::now_v7(),
                EnforcementAction::Apply {
                    target: EnforcementTarget {
                        account: db.owner,
                        character: Uuid::now_v7(),
                        profile: Profile::Jail
                    },
                    terms,
                }
            )
            .await,
        Err(DecisionError::Denied)
    ));

    use oteryn_admin::{
        rbac::Authorizer,
        support::{self, Area, Backend, Command},
        web::PortalIdentity,
    };
    let staff =
        crate::tickets::staff::StaffSupport::configured_from(db.pool.clone(), &|key| match key {
            "OTERYN_ADMIN_PANEL" | "PORTAL_GAME_ENFORCEMENT_ENABLED" => Some("true".into()),
            "PORTAL_GAME_ENFORCEMENT_PROFILES" => Some(r#"["MUTE","JAIL"]"#.into()),
            "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("x".repeat(32)),
            "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => Some("https://portal.test/unsubscribe".into()),
            _ => None,
        })
        .map_err(|error| error.to_string())?;
    let auth = Authorizer::new(db.pool.clone(), PortalIdentity::configured(db.pool.clone()));
    let local_record = staff
        .load(Area::Enforcement, jail.sanction_stream_id, None)
        .await?;
    assert!(local_record.title.contains("Not enforced in game"));
    let id = second.sanction_stream_id;
    let legacy_create = Command::Sanction {
        create: true,
        status: "active".into(),
        target: db.owner,
        category: "restriction".into(),
        public_reason: "Unrelated legacy decision".into(),
        moderator_notes: String::new(),
        effective_at: now / 1000,
        expires_at: None,
    };
    assert_eq!(
        support::execute(&db.pool, &auth, &staff, context, id, 1, &legacy_create).await,
        Err(support::Error::Conflict),
    );
    let loaded = staff.load(Area::Enforcement, id, None).await?;
    assert_eq!(loaded.status, "active");
    enabled
        .submit_enforcement_appeal(db.owner, id, loaded.version, "Please review")
        .await?;
    let pending = staff.load(Area::Enforcement, id, None).await?;
    let reviewing = Command::Appeal {
        appeal_status: "reviewing".into(),
        appeal_outcome: "Under review".into(),
    };
    support::execute(
        &db.pool,
        &auth,
        &staff,
        context,
        id,
        pending.version,
        &reviewing,
    )
    .await?;
    let reviewed = staff.load(Area::Enforcement, id, None).await?;
    let accept = Command::Appeal {
        appeal_status: "accepted".into(),
        appeal_outcome: "Appeal sustained".into(),
    };
    assert_eq!(
        support::execute(
            &db.pool,
            &auth,
            &staff,
            context,
            id,
            pending.version,
            &accept
        )
        .await,
        Err(support::Error::Conflict)
    );
    let paused =
        crate::tickets::staff::StaffSupport::configured_from(db.pool.clone(), &|key| match key {
            "OTERYN_ADMIN_PANEL" | "PORTAL_GAME_ENFORCEMENT_ENABLED" => Some("true".into()),
            "PORTAL_GAME_ENFORCEMENT_PROFILES" => Some(r#"["JAIL"]"#.into()),
            "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("x".repeat(32)),
            "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => Some("https://portal.test/unsubscribe".into()),
            _ => None,
        })
        .map_err(|error| error.to_string())?;
    let notice_count = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM notifications WHERE account_id=$1")
            .bind(db.owner)
            .fetch_one(&db.pool)
    };
    let before_notices = notice_count().await?;
    assert_eq!(
        support::execute(
            &db.pool,
            &auth,
            &paused,
            context,
            id,
            reviewed.version,
            &accept
        )
        .await,
        Err(support::Error::Unavailable)
    );
    let still_reviewing = paused.load(Area::Enforcement, id, None).await?;
    assert_eq!(still_reviewing.status, "active");
    assert_eq!(still_reviewing.appeal_status.as_deref(), Some("reviewing"));
    assert_eq!(still_reviewing.version, reviewed.version);
    assert_eq!(notice_count().await?, before_notices);
    support::execute(
        &db.pool,
        &auth,
        &staff,
        context,
        id,
        reviewed.version,
        &accept,
    )
    .await?;
    assert!(
        support::execute(
            &db.pool,
            &auth,
            &staff,
            context,
            id,
            reviewed.version,
            &accept
        )
        .await
        .is_err()
    );
    let commands: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT command FROM support_enforcement_commands ORDER BY position")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(commands.len(), 3);
    let revoke: serde_json::Value = serde_json::from_slice(&commands[2])?;
    let published = page(&db, None, 20).await?;
    let revisions = published["items"]
        .as_array()
        .ok_or("items must be an array")?;
    assert_eq!(revisions.len(), 4);
    assert_eq!(revoke["intent"], "REVOKE");
    assert_eq!(revoke["prior_decision_revision"], second.revision);
    assert_eq!(
        revoke["decision_revision"],
        revisions[3]["decision_revision"]
    );
    assert_eq!(revisions[3]["revoked"], true);
    assert_eq!(
        revisions[3]["sanction_stream_id"],
        revoke["sanction_stream_id"]
    );
    let after = staff.load(Area::Enforcement, id, None).await?;
    assert_eq!(after.status, "revoked");
    assert_eq!(after.appeal_status.as_deref(), Some("accepted"));

    let jail_apply = enabled
        .decide_enforcement(
            context,
            Uuid::now_v7(),
            EnforcementAction::Apply {
                target: EnforcementTarget {
                    account: db.owner,
                    character,
                    profile: Profile::Jail,
                },
                terms,
            },
        )
        .await?;
    let revoked = enabled
        .decide_enforcement(
            context,
            Uuid::now_v7(),
            EnforcementAction::Revoke {
                current: jail_apply,
            },
        )
        .await?;
    let journal = page(&db, None, 20).await?;
    let items = journal["items"]
        .as_array()
        .ok_or("items must be an array")?;
    let last = items.last().ok_or("missing JAIL revocation")?;
    assert_eq!(last["kind"], 2);
    assert_eq!(
        last["sanction_stream_id"],
        revoked.sanction_stream_id.to_string()
    );
    assert_eq!(last["decision_revision"], revoked.revision);
    assert_eq!(last["revoked"], true);

    let mut conn = db.pool.acquire().await?;
    super::super::require_game_access(&mut conn, db.owner, features).await?;
    drop(conn);
    db.cleanup().await
}
