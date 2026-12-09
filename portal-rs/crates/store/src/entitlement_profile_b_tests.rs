use super::*;
use crate::{
    loyalty::stream::http::DatabaseAccounts,
    premium::profile_b::{Authority, Changes},
};
use serde_json::Value;
use sqlx::{PgPool, postgres::PgPoolOptions};

const PRODUCT: &str = "oteryn.example_active";
const NONCE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BUILD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}

impl Database {
    async fn create() -> TestResult<Self> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let admin = PgPool::connect(&url).await?;
        let schema = format!("ent5_{}", Uuid::now_v7().simple());
        oteryn_db::test_support::create_fixture_schema(&admin, &schema).await?;
        let ledger: String = sqlx::query_scalar("SELECT 'entitlement_' || md5($1)")
            .bind(&schema)
            .fetch_one(&admin)
            .await?;
        let search_path = format!("{schema}, {ledger}");
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(search_path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        for ddl in [
            include_str!("../../../migrations/20261105155256_t03_accounts.sql"),
            include_str!("../../../migrations/20261105160200_t28_catalog.sql"),
            include_str!("../../../migrations/20261105160000_t27_premium_ledger.sql"),
            include_str!("../../../migrations/20261115100002_profile_b_authority_wire.sql"),
            include_str!("../../../migrations/20261208161000_ent_1_generic_entitlement.sql"),
            include_str!("../../../migrations/20261209100000_ent_2_entitlement_read_grant.sql"),
            include_str!("../../../migrations/20261209130000_ent_5_profile_b_generic_products.sql"),
        ] {
            sqlx::raw_sql(ddl).execute(&pool).await?;
        }
        sqlx::query(
            "WITH artifact AS (
                 INSERT INTO policy_artifacts VALUES (uuidv7(), 1, sha256('policy'), 'policy')
                 RETURNING artifact_id, artifact_revision, digest
             ), version AS (
                 INSERT INTO product_versions
                 (product_id, product_version, entitlement_type, profile, scope, allow_open_end,
                  allow_hold, release_rejected, lease_policy, post_delivery, artifact_id,
                  artifact_revision, artifact_digest)
                 SELECT $1, 1.00, 'fixture', 'B', 'account', true, false, false,
                        $2, 'deny_future_use', artifact_id, artifact_revision, digest
                 FROM artifact RETURNING product_id, product_version
             ) INSERT INTO activation SELECT * FROM version",
        )
        .bind(PRODUCT)
        .bind(LEASE_POLICY)
        .execute(&pool)
        .await?;
        Ok(Self {
            pool,
            admin,
            schema,
        })
    }

    async fn account(&self) -> TestResult<Uuid> {
        Ok(sqlx::query_scalar(
            "INSERT INTO accounts (email, password_hash, status, locale)
             VALUES ($1, 'fixture', 'active', 'en') RETURNING id",
        )
        .bind(format!("{}@staging.invalid", Uuid::now_v7()))
        .fetch_one(&self.pool)
        .await?)
    }

    async fn grant(&self, owner: Uuid) -> TestResult<Uuid> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO profile_b_authority (account_id) VALUES ($1) ON CONFLICT DO NOTHING",
        )
        .bind(owner)
        .execute(&mut *tx)
        .await?;
        sqlx::query("SELECT FROM profile_b_authority WHERE account_id = $1 FOR UPDATE")
            .bind(owner)
            .fetch_one(&mut *tx)
            .await?;
        let id = sqlx::query_scalar(
            "WITH inserted_right AS (
                 INSERT INTO rights (product_id, product_version, profile, scope, allow_open_end, account_id)
                 VALUES ($1, 1.00, 'B', 'account', true, $2) RETURNING entitlement_id
             ), grant_event AS (
                 INSERT INTO events (entitlement_id, revision, operation_id, request_bytes, request_digest,
                                     event_kind, state, effective_from, cause_kind, cause_id, decision_at)
                 SELECT entitlement_id, 1, uuidv7(), 'grant', sha256('grant'), 'grant_active', 'active',
                        date_trunc('second', now()), 'admin_grant', uuidv7(), now()
                 FROM inserted_right RETURNING entitlement_id, cause_id
             ) INSERT INTO source_events (source_kind, source_record_id, source_unit, entitlement_id,
                                          revision, product_id, product_version)
               SELECT 'admin_grant', cause_id, 0, entitlement_id, 1, $1, 1.00
               FROM grant_event RETURNING entitlement_id",
        )
        .bind(PRODUCT)
        .bind(owner)
        .fetch_one(&mut *tx)
        .await?;
        self.publish(&mut tx, owner, 1).await?;
        tx.commit().await?;
        Ok(id)
    }

    async fn revoke(&self, owner: Uuid, id: Uuid) -> TestResult {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT FROM profile_b_authority WHERE account_id = $1 FOR UPDATE")
            .bind(owner)
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO events (entitlement_id, revision, operation_id, request_bytes, request_digest,
                                 event_kind, state, effective_from, cause_kind, cause_id,
                                 decision_at, revocation_decided_at)
             SELECT entitlement_id, 2, uuidv7(), 'revoke', sha256('revoke'), 'revoke', 'revoked',
                    effective_from, 'fixture_commercial', uuidv7(), now(), now()
             FROM current_rights WHERE entitlement_id = $1 AND account_id = $2",
        )
        .bind(id)
        .bind(owner)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE rights SET head = 2 WHERE entitlement_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        self.publish(&mut tx, owner, 2).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn publish(&self, tx: &mut PgConnection, account: Uuid, revision: i64) -> TestResult {
        sqlx::query(
            "WITH next AS (
                 UPDATE profile_b_change_head SET position = position + 1 WHERE singleton
                 RETURNING position
             ) INSERT INTO profile_b_changes
               (position, account_id, product_id, product_version, lifecycle_revision)
               SELECT position, $1, $2, 1, $3 FROM next",
        )
        .bind(account)
        .bind(PRODUCT)
        .bind(revision)
        .execute(tx)
        .await?;
        Ok(())
    }

    fn authority(&self, flags: EntitlementLedgerFlags) -> Authority {
        Authority::new(
            self.pool.clone(),
            Arc::new(DatabaseAccounts),
            authority_source(flags),
            true,
        )
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}

fn enabled() -> EntitlementLedgerFlags {
    EntitlementLedgerFlags::from_lookup(|_| Some("true".into()))
}

fn product(id: &str) -> Product {
    Product {
        id: id.into(),
        version: 1,
    }
}

async fn read(authority: &Authority, account: Uuid) -> TestResult<Value> {
    let body = authority
        .read(account, NONCE, BUILD, &[product(PRODUCT)])
        .await?;
    Ok(serde_json::from_slice(&body)?)
}

#[tokio::test]
async fn profile_b_generic_grant_and_revoke_reach_both_queries() -> TestResult {
    let db = Database::create().await?;
    let owner = db.account().await?;
    let id = db.grant(owner).await?;
    let authority = db.authority(enabled());
    let active = read(&authority, owner).await?;
    assert_eq!(active["entitlements"][0]["entitlement_id"], id.to_string());
    assert_eq!(active["entitlements"][0]["entitlement_state"], "ACTIVE");
    assert_eq!(active["entitlements"][0]["lifecycle_revision"], 1);
    assert!(active["entitlements"][0]["effective_until"].is_null());
    assert_eq!(active["authority_revision"], 1);

    let changes = Changes::new(db.pool.clone(), true);
    let first: Value = serde_json::from_slice(&changes.read(None, 1).await?)?;
    assert_eq!(first["items"][0]["account_id"], owner.to_string());
    assert_eq!(first["items"][0]["product_id"], PRODUCT);
    assert_eq!(first["items"][0]["product_version"], 1);
    assert_eq!(first["items"][0]["lifecycle_revision"], 1);
    assert_eq!(first["next_cursor"], "v1:1");

    db.revoke(owner, id).await?;
    let next: Value = serde_json::from_slice(&changes.read(Some(1), 1).await?)?;
    assert_eq!(next["items"][0]["account_id"], owner.to_string());
    assert_eq!(next["items"][0]["lifecycle_revision"], 2);
    assert_eq!(next["next_cursor"], "v1:2");
    let revoked = read(&authority, owner).await?;
    assert_eq!(revoked["entitlements"][0]["entitlement_state"], "REVOKED");
    assert_eq!(revoked["entitlements"][0]["lifecycle_revision"], 2);
    assert_eq!(revoked["authority_revision"], 2);

    let history = EntitlementRead::new(enabled())
        .account_history(&mut *db.pool.acquire().await?, owner, 0, 2)
        .await?;
    assert_eq!(
        history
            .iter()
            .map(|entry| entry.revision)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    db.close().await
}

#[tokio::test]
async fn profile_b_generic_isolates_owners() -> TestResult {
    let db = Database::create().await?;
    let first = db.account().await?;
    let second = db.account().await?;
    let outsider = db.account().await?;
    let first_id = db.grant(first).await?;
    let second_id = db.grant(second).await?;
    let authority = db.authority(enabled());
    for (account, id) in [(first, first_id), (second, second_id)] {
        let answer = read(&authority, account).await?;
        assert_eq!(answer["entitlements"][0]["entitlement_id"], id.to_string());
    }
    let answer = read(&authority, outsider).await?;
    assert_eq!(answer["entitlements"][0]["entitlement_state"], "NONE");
    assert!(answer["entitlements"][0]["entitlement_id"].is_null());
    db.close().await
}

#[tokio::test]
async fn profile_b_generic_empty_ledger_and_unenrolled_product() -> TestResult {
    let db = Database::create().await?;
    let account = db.account().await?;
    let authority = db.authority(enabled());
    let answer = read(&authority, account).await?;
    assert_eq!(answer["entitlements"][0]["entitlement_state"], "NONE");
    assert_eq!(answer["entitlements"][0]["lifecycle_revision"], 0);
    assert_eq!(
        Changes::new(db.pool.clone(), true).read(None, 1).await?,
        include_bytes!(
            "../../../../docs/contracts/fixtures/profile-b-authority-v1/changes-empty.json"
        ),
    );
    assert!(matches!(
        authority
            .read(account, NONCE, BUILD, &[product("oteryn.undeclared")])
            .await,
        Err(Error::Unavailable)
    ));
    assert_eq!(read(&authority, account).await?["authority_revision"], 2);
    db.close().await
}

#[tokio::test]
async fn profile_b_generic_unknown_account_allocates_no_revision() -> TestResult {
    let db = Database::create().await?;
    assert!(matches!(
        db.authority(enabled())
            .read(Uuid::now_v7(), NONCE, BUILD, &[product(PRODUCT)])
            .await,
        Err(Error::UnknownAccount)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM profile_b_authority")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    db.close().await
}

#[tokio::test]
async fn profile_b_generic_flag_off_keeps_original_source() -> TestResult {
    let db = Database::create().await?;
    let account = db.account().await?;
    db.grant(account).await?;
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;

    use crate::premium::profile_b::http;

    let identity = Identity::san("profile-b-authority.test")?;
    let identities = Arc::new(IdentityMap::new(vec![Binding {
        identity: identity.clone(),
        group: http::AUTHORITY_GROUP.into(),
    }])?);
    let force_original = Authority::new(
        db.pool.clone(),
        Arc::new(DatabaseAccounts),
        Arc::new(NoGenericLedger),
        true,
    );
    let settings = http::Settings {
        authority_enabled: true,
        authority_budget: Some(1200),
        producer_revision: BUILD.into(),
        products: Some(vec![product(PRODUCT)]),
        ..Default::default()
    };
    let send = |authority| {
        let router = http::router(
            authority,
            Changes::new(db.pool.clone(), false),
            settings.clone(),
            identities.clone(),
        );
        let identity = identity.clone();
        async move {
            let body = serde_json::json!({
                "schema": "oteryn.entitlement_authority_request.v1",
                "account_id": account,
                "nonce": NONCE,
            });
            let request = Request::post(http::AUTHORITY_PATH)
                .header("content-type", "application/json")
                .extension(VerifiedClient::from_verified_tls13_http11(identity))
                .body(Body::from(serde_json::to_vec(&body)?))?;
            let response = router.oneshot(request).await?;
            Ok::<_, Box<dyn std::error::Error>>((
                response.status(),
                to_bytes(response.into_body(), 8192).await?,
            ))
        }
    };
    let legacy = send(force_original).await?;
    assert_eq!(legacy.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        send(db.authority(EntitlementLedgerFlags::default())).await?,
        legacy
    );
    assert_eq!(send(db.authority(enabled())).await?.0, StatusCode::OK);
    assert!(matches!(
        Changes::new(db.pool.clone(), false).read(None, 1).await,
        Err(Error::Disabled)
    ));
    db.close().await
}
