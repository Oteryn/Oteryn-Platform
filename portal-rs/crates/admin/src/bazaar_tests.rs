#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use crate::rbac::{AccountState, AccountStateUnavailable};
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use tower::ServiceExt;
#[derive(Debug, Clone)]
struct Identity(Uuid);
impl AccountStateReader for Identity {
    // Synthetic session authority for this fixture; production denies missing proofs.
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: oteryn_admin::rbac::CheckContext,
    ) -> std::result::Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        if let Some(proof) = context.session_proof {
            oteryn_admin::rbac::durable_session_in(connection, context.account, proof).await
        } else {
            Ok(!context.require_staff_mfa || context.mfa_verified)
        }
    }

    async fn state(&self, _: Uuid) -> Result<AccountState, AccountStateUnavailable> {
        Ok(AccountState::Active)
    }
}
impl StaffSession for Identity {
    async fn resolve(&self, _: &oteryn_web::session::BrowserSession) -> Option<web::StaffIdentity> {
        Some(web::StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}
struct Db {
    pool: PgPool,
    admin: PgPool,
    schema: String,
    actor: Uuid,
}
impl Db {
    async fn new() -> Option<Self> {
        Self::with_connections(8).await
    }
    async fn with_connections(maximum: u32) -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED T64 staff PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        let schema = format!("t64_staff_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(maximum)
            .after_connect(move |c, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(format!("SET search_path TO {path}")))
                        .execute(c)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        let actor = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'unused','active','en',now())").bind(actor).bind(format!("{actor}@example.invalid")).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&pool).await.unwrap();
        Some(Self {
            pool,
            admin,
            schema,
            actor,
        })
    }
    fn service(&self) -> StaffBazaar<Identity> {
        StaffBazaar::new(self.pool.clone(), Identity(self.actor), true)
    }
    fn context(&self) -> CheckContext {
        CheckContext {
            account: self.actor,
            require_staff_mfa: true,
            mfa_verified: true,
            session_proof: None,
        }
    }
    async fn listing(&self) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at) VALUES($1,$2,'item','auction','coins',100,false,'active',clock_timestamp()+interval '2 days')").bind(id).bind(Uuid::now_v7()).execute(&self.pool).await.unwrap();
        id
    }
    fn app(&self) -> Router {
        router(
            self.pool.clone(),
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Identity(self.actor),
            Identity(self.actor),
            true,
        )
    }
    async fn end(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema)
            .await
            .unwrap();
        self.admin.close().await;
    }
}
fn suspend(listing: Uuid) -> StaffCommand {
    StaffCommand::Suspend {
        id: Uuid::now_v7(),
        listing,
        reason: "Verified moderation reason".into(),
    }
}
#[tokio::test]
async fn staff_readiness_shows_persisted_listing_status() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await else {
        return;
    };
    let listing = db.listing().await;
    let app = db.app();
    let read = |uri: String| {
        app.clone().oneshot(
            Request::get(uri)
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
    };
    let path = "/admin/en/bazaar/readiness";
    let lookup = format!("{path}?listing={listing}");
    let response = read(lookup.clone()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[axum::http::header::CACHE_CONTROL],
        "no-store"
    );
    let html = to_bytes(response.into_body(), 10_000).await.unwrap();
    let html = std::str::from_utf8(&html).unwrap();
    assert!(html.contains("Production qualification pending"));
    assert!(html.contains("<dd>Inactive</dd>"));
    assert!(html.contains("<dd data-listing-state>Active auction</dd>"));
    assert!(html.contains("<dd data-settlement-state>No record</dd>"));
    let pol = read(format!("/admin/pl/bazaar/readiness?listing={listing}"))
        .await
        .unwrap();
    let html = to_bytes(pol.into_body(), 10_000).await.unwrap();
    assert!(
        std::str::from_utf8(&html)
            .unwrap()
            .contains("Aktywna licytacja")
    );
    assert_eq!(
        read(format!("{path}?listing=invalid"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        read(format!("{path}?listing={}", Uuid::now_v7()))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    sqlx::query(
        "INSERT INTO bazaar_settlements
            (id, listing_id, buyer, seller, currency, amount, commission, seller_net,
             reservation, idempotency_key)
         SELECT $1, id, $2, owner, currency, price, price / 10, price - price / 10,
                $3, 'staff-readiness'
         FROM bazaar_listings WHERE id = $4",
    )
    .bind(Uuid::now_v7())
    .bind(db.actor)
    .bind(Uuid::now_v7())
    .bind(listing)
    .execute(&db.pool)
    .await
    .unwrap();
    let response = read(lookup.clone()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = to_bytes(response.into_body(), 10_000).await.unwrap();
    assert!(
        std::str::from_utf8(&html)
            .unwrap()
            .contains("<dd data-settlement-state>Open</dd>")
    );

    sqlx::query("DELETE FROM account_roles WHERE account_id = $1")
        .bind(db.actor)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(read(lookup).await.unwrap().status(), StatusCode::FORBIDDEN);
    db.end().await;
}

#[test]
fn unknown_action_and_bad_numbers_deny() {
    assert!(
        Input {
            action: "unknown".into(),
            ..Input::default()
        }
        .command()
        .is_err()
    );
    assert!(
        Input {
            action: "fees".into(),
            id: Uuid::now_v7().to_string(),
            coin_bps: "no".into(),
            ..Input::default()
        }
        .command()
        .is_err()
    );
}
#[tokio::test]
async fn postgres_staff_authorization_mfa_and_audit() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await else { return };
    let listing = db.listing().await;
    let api = db.service();
    let mut context = db.context();
    context.mfa_verified = false;
    assert!(matches!(
        api.execute(context, suspend(listing)).await,
        Err(Error::Authorization(_))
    ));
    context = db.context();
    context.account = Uuid::now_v7();
    assert!(matches!(
        api.execute(context, suspend(listing)).await,
        Err(Error::Authorization(_))
    ));
    api.execute(db.context(), suspend(listing)).await.unwrap();
    let (actor, before, after): (Uuid, Value, Value) =
        sqlx::query_as("SELECT actor,before,after FROM audit_log WHERE action='bazaar.suspend'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(actor, db.actor);
    assert!(before["hold"].is_null());
    assert_eq!(after["hold"]["revision"], 1);
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(db.actor)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(api.execute(db.context(), suspend(listing)).await.is_err());
    db.end().await;
}
#[tokio::test]
async fn postgres_audit_failure_rolls_back_hold() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await else { return };
    let listing = db.listing().await;
    sqlx::raw_sql("CREATE FUNCTION reject_fixture_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture audit unavailable'; END; $$; CREATE TRIGGER fixture_audit_fail BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION reject_fixture_audit();").execute(&db.pool).await.unwrap();
    assert!(
        db.service()
            .execute(db.context(), suspend(listing))
            .await
            .is_err()
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM bazaar_moderation_holds")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    db.end().await;
}
#[tokio::test]
async fn postgres_staff_http_actor_to_result_csrf_and_localization() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await else { return };
    let listing = db.listing().await;
    let app = db.app();
    for lang in ["pl", "en"] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/admin/{lang}/bazaar"))
                    .header("host", "staff.test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let html = String::from_utf8(
            to_bytes(response.into_body(), 100000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("width=device-width"));
        assert!(html.contains("for=\"suspend-listing\""));
        assert!(html.contains(&Locale::parse(lang).unwrap().text("staff")));
        std::fs::write(format!("/tmp/t64-staff-{lang}.html"), &html).unwrap();
        let token = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let id = Uuid::now_v7();
        let body = format!(
            "action=suspend&id={id}&listing={listing}&reason=Verified+moderation+reason&_csrf={token}"
        );
        let bad = app
            .clone()
            .oneshot(
                Request::post(format!("/admin/{lang}/bazaar"))
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .header("origin", "https://staff.test")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("action=suspend&listing={listing}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::FORBIDDEN);
        let validation = if lang == "pl" {
            "Niektóre informacje nie zostały zaakceptowane. Sprawdź dane i spróbuj ponownie."
        } else {
            "Some information could not be accepted. Check your input and try again."
        };
        for malformed in [
            format!("action=suspend&listing=invalid&reason=Actor+validation&_csrf={token}"),
            format!("action=suspend&listing={listing}&reason=&_csrf={token}"),
        ] {
            let refused = app
                .clone()
                .oneshot(
                    Request::post(format!("/admin/{lang}/bazaar"))
                        .header("host", "staff.test")
                        .header("cookie", &cookie)
                        .header("origin", "https://staff.test")
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(malformed))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(
                to_bytes(refused.into_body(), 256).await.unwrap().as_ref(),
                validation.as_bytes(),
            );
        }
        let result = app
            .clone()
            .oneshot(
                Request::post(format!("/admin/{lang}/bazaar"))
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .header("origin", "https://staff.test")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result.status(), StatusCode::SEE_OTHER);
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='bazaar.suspend'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count, 2);
    let response = app
        .oneshot(
            Request::get("/admin/en/bazaar")
                .header("host", "wrong.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    db.end().await;
}
#[tokio::test]
async fn postgres_staff_four_eyes_requires_second_live_permission() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await else { return };
    let listing = db.listing().await;
    let api = db.service();
    let original_suspension = suspend(listing);
    api.execute(db.context(), original_suspension.clone())
        .await
        .unwrap();
    let id = Uuid::now_v7();
    api.execute(
        db.context(),
        StaffCommand::RequestInvalidation {
            id,
            listing,
            reason: "Confirmed invalid listing".into(),
        },
    )
    .await
    .unwrap();
    assert!(
        api.execute(
            db.context(),
            StaffCommand::ApproveInvalidation {
                id,
                reason: "Documented moderation decision".into()
            }
        )
        .await
        .is_err()
    );
    let second = Uuid::now_v7();
    let context = CheckContext {
        account: second,
        ..db.context()
    };
    assert!(
        api.execute(
            context,
            StaffCommand::ApproveInvalidation {
                id,
                reason: "Documented moderation decision".into()
            }
        )
        .await
        .is_err()
    );
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(second).execute(&db.pool).await.unwrap();
    assert!(matches!(
        api.execute(
            context,
            StaffCommand::ApproveInvalidation {
                id,
                reason: " ".into()
            }
        )
        .await,
        Err(Error::Domain(oteryn_bazaar::Error::InvalidInput))
    ));
    api.execute(
        context,
        StaffCommand::ApproveInvalidation {
            id,
            reason: "Documented moderation decision".into(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        api.execute(context, original_suspension.clone()).await,
        Err(Error::Domain(oteryn_bazaar::Error::IdempotencyConflict))
    ));
    api.execute(db.context(), original_suspension.clone())
        .await
        .unwrap();
    let (revision, approved): (i64, bool) = sqlx::query_as(
        "SELECT h.revision,r.state='approved' FROM bazaar_moderation_holds h
         JOIN bazaar_invalidation_requests r ON r.listing_id=h.listing_id AND r.hold_revision=h.revision
         WHERE r.id=$1",
    ).bind(id).fetch_one(&db.pool).await.unwrap();
    assert_eq!((revision, approved), (1, true));
    let suspensions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='bazaar.suspend' AND target=$1",
    )
    .bind(listing.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(suspensions, 1);
    api.execute(
        context,
        StaffCommand::ApproveInvalidation {
            id,
            reason: "Different reason supplied by a retry".into(),
        },
    )
    .await
    .unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("DELETE FROM bazaar_moderation_holds WHERE listing_id=$1")
        .bind(listing)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE bazaar_listings SET state='cancelled' WHERE id=$1")
        .bind(listing)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    api.execute(db.context(), original_suspension)
        .await
        .unwrap();
    api.execute(
        context,
        StaffCommand::ApproveInvalidation {
            id,
            reason: "Approval replay after reconciliation".into(),
        },
    )
    .await
    .unwrap();
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='bazaar.invalidation.approve' AND target=$1",
    )
    .bind(id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(audits, 1);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM bazaar_moderation_outbox")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    let (before, after): (Value, Value) = sqlx::query_as(
        "SELECT before,after FROM audit_log WHERE action='bazaar.invalidation.approve' AND target=$1",
    )
    .bind(id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(before["invalidation"][0]["state"], "pending");
    assert_eq!(after["invalidation"][0]["state"], "approved");
    assert_eq!(after["reason"], "Documented moderation decision");

    db.end().await;
}

#[tokio::test]
async fn a2_bazaar_single_connection_and_sixteen_mutations() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    for maximum in [1, 16] {
        let db = Db::with_connections(maximum)
            .await
            .expect("PostgreSQL required");
        let listing = db.listing().await;
        let api = Arc::new(db.service());
        let mut tasks = tokio::task::JoinSet::new();
        let barrier = Arc::new(tokio::sync::Barrier::new(16));
        for _ in 0..16 {
            let api = api.clone();
            let barrier = barrier.clone();
            let context = db.context();
            tasks.spawn(async move {
                barrier.wait().await;
                api.execute(context, suspend(listing)).await
            });
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(result) = tasks.join_next().await {
                result.unwrap().unwrap();
            }
        })
        .await
        .unwrap();
        drop(api);
        db.end().await;
    }
    eprintln!(
        "a2_bazaar_single_connection_and_sixteen_mutations duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_bazaar_single_connection_mutation_and_audit() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::new().await else {
        panic!("PostgreSQL required")
    };
    let path = db.schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
        .connect(&std::env::var("PORTAL_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let listing = db.listing().await;
    let api = StaffBazaar::new(pool.clone(), Identity(db.actor), true);
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        api.execute(db.context(), suspend(listing)),
    )
    .await
    .unwrap()
    .unwrap();
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='bazaar.suspend'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
    pool.close().await;
    db.end().await;
    eprintln!(
        "postgres_bazaar_single_connection_mutation_and_audit: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_a3_bazaar_audit_excludes_lifetime_invalidation_history() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Db::new().await.expect("PostgreSQL required");
    let listing = db.listing().await;
    db.service()
        .execute(db.context(), suspend(listing))
        .await
        .unwrap();
    sqlx::query("INSERT INTO bazaar_invalidation_requests(id,listing_id,hold_revision,requested_by,reason) SELECT uuidv7(),$1,n,$2,repeat('historical reason ',25) FROM generate_series(2,1001) n")
        .bind(listing).bind(db.actor).execute(&db.pool).await.unwrap();
    db.service()
        .execute(db.context(), suspend(listing))
        .await
        .unwrap();
    let (before,after): (Value,Value) = sqlx::query_as("SELECT before,after FROM audit_log WHERE action='bazaar.suspend' AND after->'hold'->>'revision'='2'")
        .fetch_one(&db.pool).await.unwrap();
    assert_eq!(before["invalidation"].as_array().unwrap().len(), 0);
    assert_eq!(after["invalidation"].as_array().unwrap().len(), 1);
    assert_eq!(after["invalidation"][0]["hold_revision"], 2);
    assert!(before.to_string().len() + after.to_string().len() < 5000);
    db.end().await;
    eprintln!(
        "postgres_a3_bazaar_audit_excludes_lifetime_invalidation_history duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_a3_bazaar_target_and_gate_waits_share_deadline_and_release_pool() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Db::with_connections(1).await.expect("PostgreSQL required");
    let listing = db.listing().await;
    let report = Uuid::now_v7();
    sqlx::query("INSERT INTO bazaar_reports(id,listing_id,reporter,category,detail) VALUES($1,$2,$3,'other','Review this listing')").bind(report).bind(listing).bind(db.actor).execute(&db.pool).await.unwrap();
    let commands = [
        suspend(listing),
        StaffCommand::ReviewReport {
            id: report,
            accepted: false,
            reason: "Documented moderation decision".into(),
        },
        StaffCommand::Fees {
            id: Uuid::now_v7(),
            coin_bps: 1000,
            gold_bps: 250,
            listing_fee: 0,
            promotion_price: 100,
            reason: "Reviewed fee schedule".into(),
        },
        StaffCommand::RestrictItem {
            id: Uuid::now_v7(),
            world: Uuid::now_v7(),
            family: "item".into(),
            production_key: "rare".into(),
            revision_ref: "v1".into(),
            minimum_value: 100,
            denied: true,
            reason: "Reviewed item restriction".into(),
        },
    ];
    for (index, command) in commands.into_iter().enumerate() {
        let mut blocker = db.admin.begin().await.unwrap();
        sqlx::query("SELECT set_config('search_path',$1,true)")
            .bind(&db.schema)
            .execute(&mut *blocker)
            .await
            .unwrap();
        match index {
            0 => {
                sqlx::query("SELECT id FROM bazaar_listings WHERE id=$1 FOR UPDATE")
                    .bind(listing)
                    .execute(&mut *blocker)
                    .await
                    .unwrap();
            }
            1 => {
                sqlx::query("SELECT id FROM bazaar_reports WHERE id=$1 FOR UPDATE")
                    .bind(report)
                    .execute(&mut *blocker)
                    .await
                    .unwrap();
            }
            2 => {
                sqlx::query("SELECT pg_advisory_xact_lock(64001)")
                    .execute(&mut *blocker)
                    .await
                    .unwrap();
            }
            _ => {
                sqlx::query("SELECT pg_advisory_xact_lock(64002)")
                    .execute(&mut *blocker)
                    .await
                    .unwrap();
            }
        }
        let wait = std::time::Instant::now();
        let api = db.service();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(4),
                api.execute(db.context(), command)
            )
            .await
            .unwrap()
            .is_err()
        );
        assert!(wait.elapsed() >= std::time::Duration::from_millis(2800));
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            sqlx::query("SELECT 1").execute(&db.pool),
        )
        .await
        .unwrap()
        .unwrap();
        eprintln!(
            "postgres_a3_bazaar_target_and_gate_waits_share_deadline_and_release_pool case={index} duration: {:?}",
            wait.elapsed()
        );
        blocker.rollback().await.unwrap();
    }
    db.end().await;
    eprintln!(
        "postgres_a3_bazaar_target_and_gate_waits_share_deadline_and_release_pool duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_a3_bazaar_orders_actor_before_role_fence() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Db::new().await.expect("PostgreSQL required");
    let listing = db.listing().await;
    let api = StaffBazaar::new(
        db.pool.clone(),
        web::PortalIdentity::configured(db.pool.clone()),
        true,
    );
    let mut context = db.context();
    context.session_proof = Some(crate::test_staff::proof(&db.pool, db.actor).await.unwrap());
    crate::test_staff::race_account_before_fence(&db.pool, db.actor, async move {
        api.execute(context, suspend(listing)).await
    })
    .await
    .unwrap()
    .unwrap();
    db.end().await;
    eprintln!(
        "postgres_a3_bazaar_orders_actor_before_role_fence duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn delta_bazaar_listing_before_staff_account_avoids_deadlock() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Db::new().await.unwrap();
    let listing = db.listing().await;
    sqlx::query("UPDATE bazaar_listings SET owner=$2 WHERE id=$1")
        .bind(listing)
        .bind(db.actor)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut bid = db.pool.begin().await.unwrap();
    // Model the real bid entry protocol before deliberately retaining its row.
    sqlx::query("SELECT pg_advisory_xact_lock_shared(64002)")
        .execute(&mut *bid)
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *bid)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM bazaar_listings WHERE id=$1 FOR UPDATE")
        .bind(listing)
        .execute(&mut *bid)
        .await
        .unwrap();
    let service = db.service();
    let context = db.context();
    let staff = tokio::spawn(async move { service.execute(context, suspend(listing)).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&db.admin)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let authority = oteryn_bazaar::game::Authority {
        config: oteryn_bazaar::game::AuthorityConfig::default(),
        fence: oteryn_bazaar::game::RecoveryFence {
            projection_epoch: 1,
            recovery_generation: 1,
        },
    };
    let bazaar = oteryn_bazaar::Bazaar::new(
        db.pool.clone(),
        oteryn_bazaar::game::PlatformAccounts {
            enabled: true,
            session_hash: None,
        },
        oteryn_bazaar::game::CoinReservations {
            authority: authority.clone(),
        },
        authority,
        oteryn_bazaar::Flags {
            enabled: true,
            gold_enabled: false,
        },
    );
    // Self-bidding is denied, but only after the real bid path reads its owner.
    let owner_read = bazaar
        .bid_in(&mut bid, listing, db.actor, 200, "delta-bid")
        .await;
    bid.rollback().await.unwrap();
    let moderation = staff.await.unwrap();
    db.end().await;
    eprintln!(
        "delta_bazaar_listing_before_staff_account_avoids_deadlock duration={:?}",
        started.elapsed()
    );
    assert!(
        matches!(owner_read, Err(oteryn_bazaar::Error::IllegalTransition)),
        "bid failed before self-bid refusal: {owner_read:?}"
    );
    assert!(
        moderation.is_ok(),
        "staff moderation failed: {moderation:?}"
    );
}

#[tokio::test]
async fn pending_invalidations_have_their_own_paginated_queue() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::new().await.expect("PostgreSQL required");
    let listing = db.listing().await;
    let pending = Uuid::now_v7();
    let approver = Uuid::now_v7();
    let api = db.service();
    api.execute(db.context(), suspend(listing)).await.unwrap();
    sqlx::query(
        "INSERT INTO bazaar_invalidation_requests(id,listing_id,hold_revision,requested_by,reason)
        VALUES($1,$2,1,$3,'Original pending investigation')",
    )
    .bind(pending)
    .bind(listing)
    .bind(db.actor)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("WITH listings AS (
            INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
            SELECT uuidv7(),$1,'item','auction','coins',100,false,'cancelled',now()
            FROM generate_series(1,100) RETURNING id
        )
        INSERT INTO bazaar_invalidation_requests(id,listing_id,hold_revision,requested_by,approved_by,reason,state)
        SELECT uuidv7(),id,1,$1,$2,'Previously approved investigation','approved' FROM listings")
        .bind(db.actor).bind(approver).execute(&db.pool).await.unwrap();

    let resuspended = db.listing().await;
    let superseded = Uuid::now_v7();
    api.execute(db.context(), suspend(resuspended))
        .await
        .unwrap();
    api.execute(
        db.context(),
        StaffCommand::RequestInvalidation {
            id: superseded,
            listing: resuspended,
            reason: "Original hold investigation".into(),
        },
    )
    .await
    .unwrap();
    api.execute(db.context(), suspend(resuspended))
        .await
        .unwrap();
    let archived = db.listing().await;
    sqlx::query("INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason) VALUES($1,100,$2,'Current investigation')")
        .bind(archived).bind(db.actor).execute(&db.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO bazaar_invalidation_requests(id,listing_id,hold_revision,requested_by,reason)
        SELECT uuidv7(),$1,n,$2,'Previous hold investigation' FROM generate_series(1,99) n",
    )
    .bind(archived)
    .bind(db.actor)
    .execute(&db.pool)
    .await
    .unwrap();

    let page = db
        .app()
        .oneshot(
            Request::get("/admin/en/bazaar")
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(page.into_body(), 2_000_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains(&format!(
        r#"data-invalidation="{pending}" data-request-state="pending""#
    )));
    assert!(html.contains("Approved invalidation history"));
    assert!(html.contains("Superseded invalidation history"));
    assert!(html.contains(&format!(
        r#"data-invalidation="{superseded}" data-request-state="superseded""#
    )));
    assert_eq!(
        html.matches(r#"data-request-state="superseded""#).count(),
        100
    );
    assert_eq!(html.matches(r#"data-request-state="pending""#).count(), 1);
    assert_eq!(
        html.matches(r#"data-request-state="approved""#).count(),
        100
    );
    assert!(!html.contains("pending_after="));

    sqlx::query(
        "WITH listings AS (
            INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
            SELECT uuidv7(),$1,'item','auction','coins',100,false,'active',clock_timestamp()+interval '2 days'
            FROM generate_series(1,100)
            RETURNING id
         ), holds AS (
            INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason)
            SELECT id,1,$1,'Active moderation hold' FROM listings RETURNING listing_id
         )
         INSERT INTO bazaar_invalidation_requests(id,listing_id,hold_revision,requested_by,reason)
         SELECT uuidv7(),listing_id,1,$1,'Further pending investigation' FROM holds",
    )
    .bind(db.actor)
    .execute(&db.pool)
    .await
    .unwrap();
    let mut conn = db.pool.acquire().await.unwrap();
    let [first, history, stale] = invalidation_sections(&mut conn, None).await.unwrap();
    assert_eq!(first.rows.len(), 100);
    let cursor = first.next.unwrap();
    assert_eq!(cursor, first.rows.last().unwrap().id);
    // The cursor must remain valid when a moderator approves a row between pages.
    sqlx::query(
        "UPDATE bazaar_invalidation_requests SET state='approved',approved_by=$2 WHERE id=$1",
    )
    .bind(cursor)
    .bind(approver)
    .execute(&mut *conn)
    .await
    .unwrap();
    let [second, next_history, next_stale] = invalidation_sections(&mut conn, Some(cursor))
        .await
        .unwrap();
    assert_eq!(second.rows.len(), 1);
    assert!(second.rows[0].id > cursor);
    assert!(second.next.is_none());
    assert_eq!(history.rows.len(), 100);
    assert_eq!(next_history.rows.len(), 100);
    assert_eq!(stale.rows.len(), 100);
    assert_eq!(next_stale.rows.len(), 100);
    assert!(
        next_history
            .rows
            .iter()
            .all(|row| row.request_state == "approved")
    );
    drop(conn);
    db.end().await;
}

#[tokio::test]
async fn approved_history_follows_the_hold_revision_and_preserves_the_audit() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::new().await.expect("PostgreSQL required");
    let listing = db.listing().await;
    let api = db.service();
    let approver = Uuid::now_v7();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(approver).execute(&db.pool).await.unwrap();
    let old = Uuid::now_v7();
    let current = Uuid::now_v7();
    let approval_reason = "Confirmed marketplace violation";
    for id in [old, current] {
        api.execute(db.context(), suspend(listing)).await.unwrap();
        api.execute(
            db.context(),
            StaffCommand::RequestInvalidation {
                id,
                listing,
                reason: "Request listing invalidation".into(),
            },
        )
        .await
        .unwrap();
        api.execute(
            CheckContext {
                account: approver,
                ..db.context()
            },
            StaffCommand::ApproveInvalidation {
                id,
                reason: approval_reason.into(),
            },
        )
        .await
        .unwrap();
    }
    let mut conn = db.pool.acquire().await.unwrap();
    let [_, approved, superseded] = invalidation_sections(&mut conn, None).await.unwrap();
    assert_eq!(
        approved.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        [current]
    );
    assert_eq!(
        superseded.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        [old]
    );
    assert_eq!(superseded.rows[0].listing_state, "active");
    let (actor, state, reason): (Uuid, String, String) = sqlx::query_as(
        "SELECT actor,after->'invalidation'->0->>'state',after->>'reason' FROM audit_log
         WHERE action='bazaar.invalidation.approve' AND target=$1",
    )
    .bind(old.to_string())
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(
        (actor, state.as_str(), reason.as_str()),
        (approver, "approved", approval_reason)
    );
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("DELETE FROM bazaar_moderation_holds WHERE listing_id=$1")
        .bind(listing)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE bazaar_listings SET state='cancelled' WHERE id=$1")
        .bind(listing)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let [_, approved, superseded] = invalidation_sections(&mut conn, None).await.unwrap();
    assert_eq!(
        approved.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        [current]
    );
    assert_eq!(approved.rows[0].listing_state, "cancelled");
    assert_eq!(
        superseded.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        [old]
    );
    drop(conn);
    db.end().await;
}

#[test]
fn item_policy_actions_are_explicit_and_reversible() {
    let command = |mode: &str, minimum: &str| {
        Input {
            action: "policy".into(),
            mode: mode.into(),
            minimum_value: minimum.into(),
            id: Uuid::now_v7().to_string(),
            world: Uuid::now_v7().to_string(),
            production_key: "sword".into(),
            revision_ref: "v1".into(),
            ..Default::default()
        }
        .command()
    };
    for (name, price, expected) in [
        ("deny", "", (true, 1)),
        ("minimum", "40", (false, 40)),
        ("restore", "", (false, 1)),
    ] {
        let StaffCommand::RestrictItem {
            denied,
            minimum_value,
            family,
            ..
        } = command(name, price).unwrap()
        else {
            panic!()
        };
        assert_eq!((denied, minimum_value), expected);
        assert_eq!(family, "item");
    }
    for (name, price) in [
        ("", "10"),
        ("allow", "1"),
        ("minimum", "0"),
        ("minimum", ""),
        ("minimum", "bad"),
    ] {
        assert_eq!(
            command(name, price).unwrap_err(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}

#[tokio::test]
async fn mounted_item_policy_tracks_catalogue_and_audit() {
    use oteryn_bazaar::game::{Outbox, Settings, runtime::Config};
    let world = Uuid::from_u128(0x0192a000_0000_7000_8000_000000000012);
    if std::env::var_os("BAZAAR_CATALOGUE_CHILD").is_none() {
        let dir = std::env::temp_dir().join(Uuid::now_v7().to_string());
        std::fs::create_dir(&dir).unwrap();
        let keys = dir.join("keys.json");
        let fence = dir.join("fence.json");
        std::fs::write(&keys,r#"[{"kid":"fixture","public_key_hex":"5866666666666666666666666666666666666666666666666666666666666666"}]"#).unwrap();
        std::fs::write(&fence,serde_json::json!({"projection_epoch":3,"recovery_generation":3,"incarnation":Uuid::now_v7()}).to_string()).unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::mounted_item_policy_tracks_catalogue_and_audit"),
            ])
            .env("BAZAAR_CATALOGUE_CHILD", "1")
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_BAZAAR_ENABLED", "true")
            .env("OTERYN_BAZAAR_FENCE_FILE", fence)
            .env("OTERYN_BAZAAR_SNAPSHOT_KEYS_FILE", keys)
            .env(
                "OTERYN_BAZAAR_RECEIPT_AUTHORITY",
                "oteryn:character-authority:primary",
            )
            .env("OTERYN_BAZAAR_SOURCE_AUTHORITY", "oteryn:game:primary")
            .env("OTERYN_BAZAAR_INTERNAL_BASE_URL", "https://internal.test")
            .env("OTERYN_BAZAAR_WORLD_IDS", world.to_string())
            .env("OTERYN_BAZAAR_CLIENT_SPKI_SHA256", "12".repeat(32))
            .env("OTERYN_BAZAAR_RECEIPT_CLIENT_SPKI_SHA256", "34".repeat(32))
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.test")
            .output()
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("running 1 test"),
            "{stdout}"
        );
        return;
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::new().await.unwrap();
    let rt = Runtime {
        pool: db.pool.clone(),
        config: Arc::new(Config::from_env().unwrap().unwrap()),
    };
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("UPDATE bazaar_game_issuer SET projection_epoch=3,recovery_generation=3")
        .execute(&mut *tx)
        .await
        .unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let outbox = Outbox {
        settings: Settings {
            preparation_enabled: true,
            game_enabled: false,
        },
    };
    for raw in [
        format!(
            r#"{{"contract_version":2,"operation":"PublishBazaarTransferabilityV1","source_authority":"oteryn:game:primary","world_id":"{world}","projection_epoch":"3","projection_revision":"4","source_observed_at":"{now}","eligibility_revision":"4","definitions":[{{"definition":{{"family":"item","production_key":"sword","revision_ref":"v1"}},"tradeable":true,"max_quantity":1,"allowed_attribute_keys":[]}}]}}"#
        ),
        format!(
            r#"{{"contract_version":2,"operation":"PublishBazaarWatermarkV1","source_authority":"oteryn:game:primary","projection_epoch":"3","complete_through":"{now}","observed_at":"{now}"}}"#
        ),
    ] {
        outbox
            .ingest(&mut tx, "oteryn:game:primary", raw.as_bytes(), now as u64)
            .await
            .unwrap();
    }
    rt.authority()
        .finish_resync(&mut tx, &[world])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let app = web::guarded(
        routes(db.pool.clone(), Identity(db.actor), true, Some(rt)),
        db.pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Identity(db.actor),
        Identity(db.actor),
        Permission::ManageMarketplace,
    );
    let path = "/admin/en/bazaar";
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let (_, policy) = html.split_once("name=\"action\" value=\"policy\"").unwrap();
    assert!(policy.contains("name=\"production_key\" value=\"sword\""));
    let csrf = html
        .split_once("name=\"_csrf\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let post = async |form: String| {
        app.clone()
            .oneshot(
                Request::post(path)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    };
    let mut previous = Uuid::nil();
    for (mode, denied, minimum) in [
        ("deny", true, 1),
        ("minimum", false, 50),
        ("restore", false, 1),
    ] {
        let id = Uuid::now_v7();
        let body = format!(
            "_csrf={csrf}&id={id}&action=policy&world={world}&revision=4&previous={previous}&production_key=sword&revision_ref=v1&mode={mode}&minimum_value=50&reason=Reviewed+trade+rules"
        );
        assert_eq!(
            post(body.replace("revision=4", "revision=3")).await,
            StatusCode::CONFLICT
        );
        let (first, second) = tokio::join!(
            post(body.clone()),
            post(body.replace(&id.to_string(), &Uuid::now_v7().to_string()))
        );
        assert!(matches!(
            (first, second),
            (StatusCode::SEE_OTHER, StatusCode::CONFLICT)
                | (StatusCode::CONFLICT, StatusCode::SEE_OTHER)
        ));
        assert_eq!(post(body).await, StatusCode::CONFLICT);
        let row:(Uuid,bool,i64)=sqlx::query_as("SELECT id,denied,minimum_value FROM bazaar_item_restrictions ORDER BY created_at DESC,id DESC LIMIT 1").fetch_one(&db.pool).await.unwrap();
        assert_eq!((row.1, row.2), (denied, minimum));
        previous = row.0;
    }
    let events:Vec<(Value,Value)>=sqlx::query_as("SELECT before->'restriction',after->'restriction' FROM audit_log WHERE action='bazaar.items.restrict' AND actor=$1 AND staff_reason='Reviewed trade rules' ORDER BY id")
        .bind(db.actor).fetch_all(&db.pool).await.unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].1, events[1].0);
    assert_eq!(events[1].1, events[2].0);
    db.end().await;
}
