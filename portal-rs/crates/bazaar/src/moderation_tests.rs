#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
struct Db {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Db {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error + Send + Sync>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED T64 PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        let schema = format!("t64_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .after_connect(move |c, _| {
                let p = path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(format!("SET search_path TO {p}")))
                        .execute(c)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        sqlx::raw_sql("CREATE TABLE test_promotion_debits(id uuid PRIMARY KEY,actor uuid NOT NULL,amount bigint)")
            .execute(&pool)
            .await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    async fn listing(&self, owner: Uuid) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at) VALUES($1,$2,'item','auction','coins',100,false,'active',clock_timestamp()+interval '2 days')").bind(id).bind(owner).execute(&self.pool).await.unwrap();
        id
    }
    fn api(&self, view: View, ledger: Ledger) -> Moderation<Allow, View, Ledger> {
        Moderation::new(
            self.pool.clone(),
            Allow,
            view,
            ledger,
            Flags {
                enabled: true,
                public_profiles: true,
                promotions: true,
            },
        )
    }
    async fn staff(&self, actor: Uuid, command: StaffCommand) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        execute_staff(&mut tx, actor, &command).await?;
        tx.commit().await?;
        Ok(())
    }
    async fn end(self) {
        self.pool.close().await;
        sqlx::query(AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .unwrap();
        self.admin.close().await;
    }
}
#[derive(Clone)]
struct Allow;
impl Accounts for Allow {
    async fn state(
        &self,
        _: &mut PgConnection,
        _: Uuid,
    ) -> Result<Option<crate::AccountState>, Error> {
        Ok(Some(crate::AccountState {
            active: true,
            email_verified: true,
            mfa: true,
            sudo: true,
            bazaar_blocked: false,
        }))
    }
}
#[derive(Clone, Default)]
struct View {
    listings: Vec<PublicListing>,
    hidden: bool,
}
impl PublicViews for View {
    async fn seller(&self, _: &mut PgConnection, _: Uuid) -> Result<Option<SellerProfile>, Error> {
        Ok((!self.hidden).then(|| SellerProfile {
            character_name: "Selected Hero".into(),
            joined: "2026-11-05".into(),
            completed_transactions: 3,
            listings: self.listings.clone(),
        }))
    }
    async fn listing_visible(&self, _: &mut PgConnection, _: Uuid) -> Result<bool, Error> {
        Ok(!self.hidden)
    }
}
#[derive(Clone, Default)]
struct Ledger(Arc<AtomicBool>);
impl PromotionLedger for Ledger {
    async fn debit(
        &self,
        db: &mut PgConnection,
        actor: Uuid,
        amount: i64,
        key: Uuid,
    ) -> Result<(), Error> {
        sqlx::query("INSERT INTO test_promotion_debits(id,actor,amount) VALUES($1,$2,$3)")
            .bind(key)
            .bind(actor)
            .bind(amount)
            .execute(db)
            .await?;
        if self.0.load(Ordering::SeqCst) {
            Err(Error::InsufficientFunds)
        } else {
            Ok(())
        }
    }
}
fn report(listing: Uuid) -> ReportInput {
    ReportInput {
        id: Uuid::now_v7(),
        listing,
        category: "fraud".into(),
        detail: "Evidence for this report".into(),
    }
}
fn fees() -> StaffCommand {
    StaffCommand::Fees {
        id: Uuid::now_v7(),
        coin_bps: 1000,
        gold_bps: 250,
        listing_fee: 0,
        promotion_price: 25,
        reason: "Reviewed price configuration".into(),
    }
}
fn suspend(listing: Uuid) -> StaffCommand {
    StaffCommand::Suspend {
        id: Uuid::now_v7(),
        listing,
        reason: "Review requires suspension".into(),
    }
}
#[test]
fn bad_inputs_and_default_flags() {
    assert!(
        !Flags::default().enabled
            && !Flags::default().public_profiles
            && !Flags::default().promotions
    );
    assert!(report(Uuid::nil()).validate().is_err());
    let mut input = report(Uuid::now_v7());
    input.detail = "\0invalid input text".into();
    assert!(input.validate().is_err());
    input.detail = "Valid report detail".into();
    input.category = "unknown".into();
    assert!(input.validate().is_err());
    assert!(!definition_key("A"));
    assert!(!definition_key("../asset"));
    assert!(definition_key("item:rare/one"));
    for lang in ["pl", "en"] {
        for key in ["report", "staff", "promotion-help", "invalidation-help"] {
            assert!(!web::Locale::parse(lang).unwrap().text(key).is_empty());
        }
    }
}
#[tokio::test]
async fn postgres_reports_success_replay_refusal_and_bad_input() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let owner = Uuid::now_v7();
    let actor = Uuid::now_v7();
    let listing = db.listing(owner).await;
    let api = db.api(View::default(), Ledger::default());
    let input = report(listing);
    assert_eq!(api.report(actor, input.clone()).await?, input.id);
    assert_eq!(api.report(actor, input.clone()).await?, input.id);
    let mut changed = input.clone();
    changed.detail = "Different report evidence".into();
    assert!(matches!(
        api.report(actor, changed).await,
        Err(Error::IdempotencyConflict)
    ));
    assert!(matches!(
        api.report(owner, report(listing)).await,
        Err(Error::Denied)
    ));
    let mut invalid = report(listing);
    invalid.detail = "short".into();
    assert!(matches!(
        api.report(actor, invalid).await,
        Err(Error::InvalidInput)
    ));
    assert!(matches!(
        api.report(actor, report(listing)).await,
        Err(Error::Denied)
    ));
    db.end().await;
    Ok(())
}
#[tokio::test]
async fn postgres_hold_fences_every_trading_write() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let owner = Uuid::now_v7();
    let listing = db.listing(owner).await;
    db.staff(Uuid::now_v7(), suspend(listing)).await?;
    assert!(
        sqlx::query("UPDATE bazaar_listings SET state='cancelled' WHERE id=$1")
            .bind(listing)
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert!(sqlx::query("INSERT INTO bazaar_offers(id,listing_id,account,amount,idempotency_key) VALUES($1,$2,$3,100,'test')").bind(Uuid::now_v7()).bind(listing).bind(Uuid::now_v7()).execute(&db.pool).await.is_err());
    assert!(sqlx::query("INSERT INTO bazaar_bids(id,listing_id,account,maximum,idempotency_key,leader,price,ends_at) VALUES($1,$2,$3,100,'test',$3,100,clock_timestamp())").bind(Uuid::now_v7()).bind(listing).bind(Uuid::now_v7()).execute(&db.pool).await.is_err());
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM bazaar_audit WHERE relation_name='bazaar_moderation_holds'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(audit, 1);
    db.end().await;
    Ok(())
}
#[tokio::test]
async fn postgres_four_eyes_queues_once_and_retains_value() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let first = Uuid::now_v7();
    let second = Uuid::now_v7();
    let listing = db.listing(Uuid::now_v7()).await;
    let id = Uuid::now_v7();
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        lock_staff_target(
            &mut tx,
            &StaffCommand::ApproveInvalidation {
                id: Uuid::nil(),
                reason: "Reviewed invalidation evidence".into(),
            }
        )
        .await,
        Err(Error::InvalidInput)
    ));
    tx.rollback().await?;
    db.staff(first, suspend(listing)).await?;
    db.staff(
        first,
        StaffCommand::RequestInvalidation {
            id,
            listing,
            reason: "Confirmed policy violation".into(),
        },
    )
    .await?;
    assert!(matches!(
        db.staff(
            first,
            StaffCommand::ApproveInvalidation {
                id,
                reason: "Documented moderation decision".into()
            }
        )
        .await,
        Err(Error::Denied)
    ));
    db.staff(
        second,
        StaffCommand::ApproveInvalidation {
            id,
            reason: "Documented moderation decision".into(),
        },
    )
    .await?;
    db.staff(
        second,
        StaffCommand::ApproveInvalidation {
            id,
            reason: "Documented moderation decision".into(),
        },
    )
    .await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM bazaar_moderation_outbox")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    let state: State = sqlx::query_scalar("SELECT state FROM bazaar_listings WHERE id=$1")
        .bind(listing)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(state, State::Active);
    let mut tx = db.pool.begin().await?;
    assert!(held(&mut tx, listing).await?);
    tx.rollback().await?;
    db.end().await;
    Ok(())
}
#[tokio::test]
async fn postgres_changed_hold_and_started_transfer_refuse_invalidation() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let first = Uuid::now_v7();
    let listing = db.listing(Uuid::now_v7()).await;
    let id = Uuid::now_v7();
    db.staff(first, suspend(listing)).await?;
    db.staff(
        first,
        StaffCommand::RequestInvalidation {
            id,
            listing,
            reason: "Confirmed policy violation".into(),
        },
    )
    .await?;
    db.staff(first, suspend(listing)).await?;
    assert!(matches!(
        db.staff(
            Uuid::now_v7(),
            StaffCommand::ApproveInvalidation {
                id,
                reason: "Documented moderation decision".into()
            }
        )
        .await,
        Err(Error::Denied)
    ));
    let replacement = Uuid::now_v7();
    db.staff(
        first,
        StaffCommand::RequestInvalidation {
            id: replacement,
            listing,
            reason: "Current hold revision request".into(),
        },
    )
    .await?;
    db.staff(
        Uuid::now_v7(),
        StaffCommand::ApproveInvalidation {
            id: replacement,
            reason: "Documented moderation decision".into(),
        },
    )
    .await?;
    let requests: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bazaar_invalidation_requests WHERE listing_id=$1")
            .bind(listing)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(requests, 2);
    let dispatched: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM bazaar_moderation_outbox WHERE listing_id=$1")
            .bind(listing)
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(dispatched, vec![replacement]);
    eprintln!(
        "postgres_changed_hold_and_started_transfer_refuse_invalidation: {:?}",
        started.elapsed()
    );
    let late = db.listing(Uuid::now_v7()).await;
    sqlx::query("UPDATE bazaar_listings SET state='awaiting_delivery' WHERE id=$1")
        .bind(late)
        .execute(&db.pool)
        .await?;
    db.staff(first, suspend(late)).await?;
    assert!(matches!(
        db.staff(
            first,
            StaffCommand::RequestInvalidation {
                id: Uuid::now_v7(),
                listing: late,
                reason: "Must not reverse delivery".into()
            }
        )
        .await,
        Err(Error::IllegalTransition)
    ));
    db.end().await;
    Ok(())
}
async fn promotion_actor(pool: &PgPool) -> TestResult<(Uuid, String, String)> {
    use axum::{
        Extension, Router,
        body::{Body, to_bytes},
        extract::State,
        http::{Request, StatusCode, header},
        middleware,
        routing::get,
    };
    use oteryn_web::session::{self, BrowserSession, PrivilegeChange, SessionLayer};
    use tower::ServiceExt;

    async fn login(
        State(id): State<Uuid>,
        Extension(session): Extension<BrowserSession>,
    ) -> String {
        session::rotate(&session, PrivilegeChange::Login(id))
            .await
            .unwrap();
        session.csrf_token().await.unwrap()
    }

    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES($1,'unused','active',now(),'en') RETURNING id",
    )
    .bind(format!("{}@example.invalid", Uuid::now_v7()))
    .fetch_one(pool)
    .await?;
    let response = Router::new()
        .route("/test-login", get(login))
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            session::middleware,
        ))
        .with_state(id)
        .oneshot(Request::get("/test-login").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .unwrap()
        .into();
    let csrf = String::from_utf8(to_bytes(response.into_body(), 128).await?.to_vec())?;
    Ok((id, cookie, csrf))
}

#[tokio::test]
async fn postgres_promotion_router_binds_session_actor_and_path_listing() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let app = web::router(
        db.pool.clone(),
        Allow,
        View::default(),
        Ledger::default(),
        Flags {
            enabled: true,
            public_profiles: true,
            promotions: true,
        },
    );
    for lang in ["en", "pl"] {
        let path = format!("/{lang}/account/bazaar/{}/promote", Uuid::now_v7());
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{lang}/login")
        );
    }

    let (owner, owner_cookie, owner_csrf) = promotion_actor(&db.pool).await?;
    let (foreign, foreign_cookie, foreign_csrf) = promotion_actor(&db.pool).await?;
    let other_listing = db.listing(foreign).await;
    let cases = [
        ("en", db.listing(owner).await, "Feature listing"),
        ("pl", db.listing(owner).await, "Wyróżnij ofertę"),
    ];
    let get_quote = |path: &str, cookie: &str| {
        Request::get(path)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
    };
    for (lang, listing, _) in cases {
        let path = format!("/{lang}/account/bazaar/{listing}/promote");
        let cold = app
            .clone()
            .oneshot(get_quote(&path, &owner_cookie)?)
            .await?;
        assert_eq!(cold.status(), StatusCode::FORBIDDEN);
    }

    let fee = fees();
    let StaffCommand::Fees {
        id: revision,
        promotion_price: amount,
        ..
    } = fee
    else {
        return Err("expected a fee revision fixture".into());
    };
    db.staff(Uuid::now_v7(), fee).await?;
    let effect_counts = || async {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM bazaar_promotions),
                    (SELECT count(*) FROM test_promotion_debits)",
        )
        .fetch_one(&db.pool)
        .await
    };
    for (lang, listing, title) in cases {
        let quote = db
            .api(View::default(), Ledger::default())
            .promotion_quote(owner, listing)
            .await?;
        let path = format!("/{lang}/account/bazaar/{listing}/promote");
        let response = app
            .clone()
            .oneshot(get_quote(&path, &owner_cookie)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 64 * 1024).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(html.contains(&format!("<html lang=\"{lang}\">")));
        assert!(html.contains(&format!("<h2>{title}</h2>")));
        assert!(html.contains(&format!("name=\"fee_revision\" value=\"{revision}\"")));
        assert!(html.contains(&format!("name=\"amount\" value=\"{amount}\"")));
        let refused = app
            .clone()
            .oneshot(get_quote(&path, &foreign_cookie)?)
            .await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let body = to_bytes(refused.into_body(), 64 * 1024).await?;
        assert!(!std::str::from_utf8(&body)?.contains(&revision.to_string()));

        let id = Uuid::now_v7();
        let post = |cookie: &str, csrf: &str, path: &str| {
            Request::post(path)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&id={id}&fee_revision={}&amount={}",
                    quote.revision, quote.amount
                )))
        };
        let (promotions, debits) = effect_counts().await?;
        for request in [
            post(&foreign_cookie, &foreign_csrf, &path)?,
            post(
                &owner_cookie,
                &owner_csrf,
                &format!("/{lang}/account/bazaar/{other_listing}/promote"),
            )?,
        ] {
            assert_eq!(
                app.clone().oneshot(request).await?.status(),
                StatusCode::FORBIDDEN
            );
            assert_eq!(effect_counts().await?, (promotions, debits));
        }

        let response = app
            .clone()
            .oneshot(post(&owner_cookie, &owner_csrf, &path)?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{lang}/bazaar/{listing}")
        );
        let stored: (Uuid, Uuid, Uuid, Uuid, i64) = sqlx::query_as(
            "SELECT p.listing_id,p.owner,p.fee_revision,d.actor,d.amount
             FROM bazaar_promotions p JOIN test_promotion_debits d USING(id) WHERE p.id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(
            stored,
            (listing, owner, quote.revision, owner, quote.amount)
        );
        assert_eq!(effect_counts().await?, (promotions + 1, debits + 1));
    }
    db.end().await;
    Ok(())
}

#[tokio::test]
async fn postgres_configured_portal_never_offers_unavailable_promotion() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let (owner, owner_cookie, owner_csrf) = promotion_actor(&db.pool).await?;
    let (_, foreign_cookie, foreign_csrf) = promotion_actor(&db.pool).await?;
    let listing = db.listing(owner).await;
    let fee = fees();
    let StaffCommand::Fees {
        id: revision,
        promotion_price: amount,
        ..
    } = fee
    else {
        return Err("expected a fee revision fixture".into());
    };
    db.staff(Uuid::now_v7(), fee).await?;
    let id = Uuid::now_v7();
    let effects = || async {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM bazaar_promotions),
                    (SELECT count(*) FROM wallet_entries),
                    (SELECT count(*) FROM bazaar_fee_revisions WHERE id=$1 AND promotion_price=$2)",
        )
        .bind(revision)
        .bind(amount)
        .fetch_one(&db.pool)
        .await
    };
    assert_eq!(effects().await?, (0, 0, 1));

    for (enabled, promotions) in [(true, true), (true, false), (false, true)] {
        let app = web::configured_router_with_flags(
            db.pool.clone(),
            Flags {
                enabled,
                promotions,
                ..Flags::default()
            },
        );
        let flags_on = enabled && promotions;
        let refusal = if flags_on {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::NOT_FOUND
        };
        for (lang, denied) in [
            ("en", "You do not have permission to view this page."),
            ("pl", "Nie masz uprawnień do wyświetlenia tej strony."),
        ] {
            let path = format!("/{lang}/account/bazaar/{listing}/promote");
            for cookie in [&owner_cookie, &foreign_cookie] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(&path)
                            .header(header::COOKIE, cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), refusal, "{path}");
                let body = to_bytes(response.into_body(), 64 * 1024).await?;
                let html = std::str::from_utf8(&body)?;
                if flags_on {
                    assert!(html.contains(denied));
                }
                assert!(!html.contains("<form"));
                assert!(!html.contains(&revision.to_string()));
            }
            let guest = app
                .clone()
                .oneshot(Request::get(&path).body(Body::empty())?)
                .await?;
            if flags_on {
                assert_eq!(guest.status(), StatusCode::SEE_OTHER);
                assert_eq!(guest.headers()[header::LOCATION], format!("/{lang}/login"));
            } else {
                assert_eq!(guest.status(), StatusCode::NOT_FOUND);
            }

            // A stale or hand-crafted form still cannot spend, even on replay.
            for (cookie, csrf, posted_amount, expected) in [
                (
                    &owner_cookie,
                    owner_csrf.as_str(),
                    amount.to_string(),
                    refusal,
                ),
                (
                    &owner_cookie,
                    owner_csrf.as_str(),
                    amount.to_string(),
                    refusal,
                ),
                (
                    &foreign_cookie,
                    foreign_csrf.as_str(),
                    amount.to_string(),
                    refusal,
                ),
                (&owner_cookie, "invalid", amount.to_string(), refusal),
                (
                    &owner_cookie,
                    owner_csrf.as_str(),
                    "invalid".into(),
                    if flags_on {
                        StatusCode::UNPROCESSABLE_ENTITY
                    } else {
                        refusal
                    },
                ),
            ] {
                let response = app.clone().oneshot(
                    Request::post(&path)
                        .header(header::COOKIE, cookie)
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(format!(
                            "_csrf={csrf}&id={id}&fee_revision={revision}&amount={posted_amount}"
                        )))?,
                ).await?;
                assert_eq!(response.status(), expected, "{path}");
                assert_eq!(effects().await?, (0, 0, 1));
            }
            if enabled {
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(format!("/{lang}/account/bazaar/{listing}/report"))
                            .header(header::COOKIE, &foreign_cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
                let body = to_bytes(response.into_body(), 64 * 1024).await?;
                assert!(!std::str::from_utf8(&body)?.contains("/promote"));
            }
        }
    }
    db.end().await;
    Ok(())
}

#[tokio::test]
async fn postgres_promotion_debit_is_atomic_and_idempotent() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let owner = Uuid::now_v7();
    let listing = db.listing(owner).await;
    db.staff(Uuid::now_v7(), fees()).await?;
    let ledger = Ledger::default();
    let api = db.api(View::default(), ledger.clone());
    let id = Uuid::now_v7();
    let quote = api.promotion_quote(owner, listing).await?;
    let foreign = Uuid::now_v7();
    assert!(matches!(
        api.promotion_quote(foreign, listing).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        api.promote(foreign, listing, id, quote).await,
        Err(Error::Denied)
    ));
    ledger.0.store(true, Ordering::SeqCst);
    assert!(matches!(
        api.promote(owner, listing, id, quote).await,
        Err(Error::InsufficientFunds)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM bazaar_promotions")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    let wrong_quote = PromotionQuote {
        amount: quote.amount + 1,
        ..quote
    };
    assert!(matches!(
        api.promote(owner, listing, id, wrong_quote).await,
        Err(Error::IdempotencyConflict)
    ));
    ledger.0.store(false, Ordering::SeqCst);
    let (a, b) = tokio::join!(
        api.promote(owner, listing, id, quote),
        api.promote(owner, listing, id, quote)
    );
    a?;
    b?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM test_promotion_debits")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    assert!(matches!(
        api.promote(Uuid::now_v7(), listing, id, quote).await,
        Err(Error::Denied)
    ));
    assert!(
        sqlx::query("DELETE FROM bazaar_promotions")
            .execute(&db.pool)
            .await
            .is_err()
    );
    db.end().await;
    Ok(())
}
#[tokio::test]
async fn postgres_fees_cannot_override_owner_economics() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let mut command = fees();
    if let StaffCommand::Fees { gold_bps, .. } = &mut command {
        *gold_bps = 1000;
    }
    assert!(matches!(
        db.staff(Uuid::now_v7(), command).await,
        Err(Error::InvalidInput)
    ));
    db.staff(Uuid::now_v7(), fees()).await?;
    assert!(
        sqlx::query("UPDATE bazaar_fee_revisions SET coin_bps=1000")
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("TRUNCATE bazaar_item_restrictions")
            .execute(&db.pool)
            .await
            .is_err()
    );
    db.end().await;
    Ok(())
}
#[tokio::test]
async fn postgres_item_policy_only_narrows_and_fences_unknown_bindings() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let listing = db.listing(Uuid::now_v7()).await;
    let world = Uuid::now_v7();
    db.staff(
        Uuid::now_v7(),
        StaffCommand::RestrictItem {
            id: Uuid::now_v7(),
            world,
            family: "item".into(),
            production_key: "rare".into(),
            revision_ref: "v1".into(),
            minimum_value: 100,
            denied: false,
            reason: "Restrict low value trading".into(),
        },
    )
    .await?;
    let mut c = db.pool.acquire().await?;
    assert!(!item_allowed(&mut c, world, ("item", "rare", "v1"), None, 1000).await?);
    assert!(!item_allowed(&mut c, world, ("item", "rare", "v1"), Some(false), 1000).await?);
    assert!(!item_allowed(&mut c, world, ("item", "rare", "v1"), Some(true), 99).await?);
    assert!(item_allowed(&mut c, world, ("item", "rare", "v1"), Some(true), 100).await?);
    drop(c);
    assert!(
        sqlx::query("UPDATE bazaar_listings SET price=101 WHERE id=$1")
            .bind(listing)
            .execute(&db.pool)
            .await
            .is_err()
    );
    let future = Uuid::now_v7();
    sqlx::query("INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,ends_at) VALUES($1,$2,'item','auction','coins',100,false,clock_timestamp()+interval '2 days')").bind(future).bind(Uuid::now_v7()).execute(&db.pool).await?;
    assert!(
        sqlx::query("UPDATE bazaar_listings SET state='active' WHERE id=$1")
            .bind(future)
            .execute(&db.pool)
            .await
            .is_err()
    );
    db.end().await;
    Ok(())
}
#[tokio::test]
async fn postgres_seller_profile_filters_holds_foreign_and_hidden_listings() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let owner = Uuid::now_v7();
    let good = db.listing(owner).await;
    let held_listing = db.listing(owner).await;
    let foreign = db.listing(Uuid::now_v7()).await;
    db.staff(Uuid::now_v7(), suspend(held_listing)).await?;
    let view = View {
        hidden: false,
        listings: [good, held_listing, foreign]
            .into_iter()
            .map(|id| PublicListing {
                id,
                title: "Public listing".into(),
                featured: false,
            })
            .collect(),
    };
    let api = db.api(view, Ledger::default());
    let profile = api.seller(owner).await?;
    assert_eq!(profile.listings.len(), 1);
    assert_eq!(profile.listings[0].id, good);
    let api = db.api(
        View {
            hidden: true,
            ..View::default()
        },
        Ledger::default(),
    );
    assert!(matches!(api.seller(owner).await, Err(Error::NotFound)));
    let api = Moderation::new(
        db.pool.clone(),
        PendingIntegration,
        PendingIntegration,
        PendingIntegration,
        Flags {
            enabled: true,
            public_profiles: true,
            promotions: true,
        },
    );
    assert!(matches!(api.seller(owner).await, Err(Error::NotFound)));
    assert!(matches!(
        api.report(owner, report(good)).await,
        Err(Error::Denied)
    ));
    db.end().await;
    Ok(())
}
#[tokio::test]
async fn postgres_report_limit_serializes_concurrent_submissions() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let actor = Uuid::now_v7();
    let listing = db.listing(Uuid::now_v7()).await;
    let api = db.api(View::default(), Ledger::default());
    let (a, b) = tokio::join!(
        api.report(actor, report(listing)),
        api.report(actor, report(listing))
    );
    assert!(a.is_ok() ^ b.is_ok());
    for _ in 0..4 {
        let l = db.listing(Uuid::now_v7()).await;
        api.report(actor, report(l)).await?;
    }
    let l = db.listing(Uuid::now_v7()).await;
    assert!(matches!(
        api.report(actor, report(l)).await,
        Err(Error::Denied)
    ));
    db.end().await;
    Ok(())
}

#[tokio::test]
async fn postgres_report_review_requires_independent_staff_and_pending_state() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let actor = Uuid::now_v7();
    let listing = db.listing(Uuid::now_v7()).await;
    let input = report(listing);
    let id = input.id;
    db.api(View::default(), Ledger::default())
        .report(actor, input)
        .await?;
    assert!(matches!(
        db.staff(
            actor,
            StaffCommand::ReviewReport {
                id,
                accepted: true,
                reason: "Documented moderation decision".into()
            }
        )
        .await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        db.staff(
            Uuid::now_v7(),
            StaffCommand::ReviewReport {
                id,
                accepted: true,
                reason: " ".into()
            },
        )
        .await,
        Err(Error::InvalidInput)
    ));
    db.staff(
        Uuid::now_v7(),
        StaffCommand::ReviewReport {
            id,
            accepted: true,
            reason: "Documented moderation decision".into(),
        },
    )
    .await?;
    assert!(matches!(
        db.staff(
            Uuid::now_v7(),
            StaffCommand::ReviewReport {
                id,
                accepted: false,
                reason: "Documented moderation decision".into()
            }
        )
        .await,
        Err(Error::IllegalTransition)
    ));
    db.end().await;
    Ok(())
}

#[tokio::test]
async fn postgres_restriction_does_not_wait_for_or_lock_listing_history() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let listing = db.listing(Uuid::now_v7()).await;
    let mut trading = db.pool.begin().await?;
    sqlx::query("SELECT id FROM bazaar_listings WHERE id=$1 FOR UPDATE")
        .bind(listing)
        .execute(&mut *trading)
        .await?;
    let command = StaffCommand::RestrictItem {
        id: Uuid::now_v7(),
        world: Uuid::now_v7(),
        family: "item".into(),
        production_key: "rare".into(),
        revision_ref: "v1".into(),
        minimum_value: 100,
        denied: false,
        reason: "Restrict low value trading".into(),
    };
    tokio::time::timeout(
        std::time::Duration::from_millis(200),
        db.staff(Uuid::now_v7(), command),
    )
    .await??;
    let refused = sqlx::query("UPDATE bazaar_listings SET price=101 WHERE id=$1")
        .bind(listing)
        .execute(&mut *trading)
        .await;
    assert!(
        matches!(refused,Err(sqlx::Error::Database(ref e)) if e.code().as_deref()==Some("23514"))
    );
    trading.rollback().await?;
    db.end().await;
    eprintln!(
        "postgres_restriction_does_not_wait_for_or_lock_listing_history: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_raw_trading_waits_before_rows_and_observes_committed_restriction() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let listing = db.listing(Uuid::now_v7()).await;
    let mut staff = db.pool.begin().await?;
    let command = StaffCommand::RestrictItem {
        id: Uuid::now_v7(),
        world: Uuid::now_v7(),
        family: "item".into(),
        production_key: "rare".into(),
        revision_ref: "v1".into(),
        minimum_value: 100,
        denied: false,
        reason: "Restrict low value trading".into(),
    };
    execute_staff(&mut staff, Uuid::now_v7(), &command).await?;
    let pool = db.pool.clone();
    let (started_tx, ready) = tokio::sync::oneshot::channel();
    let mut trading = tokio::spawn(async move {
        let _ = started_tx.send(());
        sqlx::query("UPDATE bazaar_listings SET state='matched',leader=$2,leader_max=100,reservation=id WHERE id=$1").bind(listing).bind(Uuid::now_v7()).execute(&pool).await
    });
    ready.await?;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut trading)
            .await
            .is_err()
    );
    staff.commit().await?;
    let outcome = trading.await?;
    assert!(
        matches!(outcome,Err(sqlx::Error::Database(ref e)) if e.code().as_deref()==Some("23514"))
    );
    db.end().await;
    eprintln!(
        "postgres_raw_trading_waits_before_rows_and_observes_committed_restriction: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_tick_completes_approved_invalidation_once() -> TestResult {
    use crate::game::{
        Authority, AuthorityConfig, CoinReservations, PINNED_CONTRACT_SHA256, RecoveryFence,
        runtime::{Config, Runtime},
    };
    use crate::{Reservation, Reservations};

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let authority = Authority {
        config: AuthorityConfig {
            enabled: true,
            contract_sha256: Some(PINNED_CONTRACT_SHA256),
            v2_receipts_accepted: true,
            eligibility_and_escrow_accepted: true,
            inbox_and_item_classes_accepted: true,
            gold_fee_and_headroom_accepted: true,
            common_recovery_scope_qualified: true,
            signing_and_retention_accepted: true,
            receipt_authority: "test:receipt".into(),
            projection_authority: "test:projection".into(),
            snapshot_keys: vec![(
                "test-key".into(),
                ed25519_dalek::SigningKey::from_bytes(&[9; 32]).verifying_key(),
            )],
            ..Default::default()
        },
        fence: RecoveryFence {
            projection_epoch: 3,
            recovery_generation: 3,
        },
    };
    let directory = std::env::temp_dir().join(format!("bazaar-invalidation-{}", Uuid::now_v7()));
    std::fs::create_dir(&directory)?;
    let runtime = Runtime {
        pool: db.pool.clone(),
        config: Arc::new(Config::fixture(authority.clone(), &directory)),
    };
    sqlx::query("UPDATE bazaar_game_issuer SET projection_epoch=3,recovery_generation=3")
        .execute(&db.pool)
        .await?;
    let listing = db.listing(Uuid::now_v7()).await;
    let bidders = [Uuid::now_v7(), Uuid::now_v7()];
    let funds = CoinReservations { authority };
    let mut tx = db.pool.begin().await?;
    for bidder in bidders {
        let seed = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$1::text||'@example.invalid','test','active',now(),'en')").bind(bidder).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
            .bind(bidder)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,200)")
            .bind(seed).bind(bidder).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta) VALUES($1,$2,$3,200,0)")
            .bind(Uuid::now_v7()).bind(seed).bind(bidder).execute(&mut *tx).await?;
        funds
            .reserve(
                &mut tx,
                Reservation {
                    id: listing,
                    listing_id: listing,
                    account: bidder,
                    amount: 150,
                    currency: crate::Currency::Coins,
                },
            )
            .await?;
    }
    sqlx::query("UPDATE bazaar_listings SET leader=$2,leader_max=150,reservation=id WHERE id=$1")
        .bind(listing)
        .bind(bidders[0])
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let requester = Uuid::now_v7();
    let approval = Uuid::now_v7();
    db.staff(requester, suspend(listing)).await?;
    db.staff(
        requester,
        StaffCommand::RequestInvalidation {
            id: approval,
            listing,
            reason: "Confirmed policy violation".into(),
        },
    )
    .await?;
    db.staff(
        Uuid::now_v7(),
        StaffCommand::ApproveInvalidation {
            id: approval,
            reason: "Documented moderation decision".into(),
        },
    )
    .await?;

    // A later suspension invalidates an already-approved request for another listing.
    let stale = db.listing(Uuid::now_v7()).await;
    let stale_request = Uuid::now_v7();
    db.staff(requester, suspend(stale)).await?;
    db.staff(
        requester,
        StaffCommand::RequestInvalidation {
            id: stale_request,
            listing: stale,
            reason: "Confirmed policy violation".into(),
        },
    )
    .await?;
    db.staff(
        Uuid::now_v7(),
        StaffCommand::ApproveInvalidation {
            id: stale_request,
            reason: "Documented moderation decision".into(),
        },
    )
    .await?;
    db.staff(requester, suspend(stale)).await?;

    runtime.tick().await?;
    runtime.tick().await?;
    let state: State = sqlx::query_scalar("SELECT state FROM bazaar_listings WHERE id=$1")
        .bind(listing)
        .fetch_one(&db.pool)
        .await?;
    let stale_state: State = sqlx::query_scalar("SELECT state FROM bazaar_listings WHERE id=$1")
        .bind(stale)
        .fetch_one(&db.pool)
        .await?;
    let balances: Vec<(i64,i64)> = sqlx::query_as("SELECT sum(available_delta)::bigint,sum(reserved_delta)::bigint FROM wallet_entries WHERE account_id=ANY($1) GROUP BY account_id").bind(&bidders[..]).fetch_all(&db.pool).await?;
    let releases: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wallet_operations WHERE kind='release' AND reference_id=$1",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        state,
        State::Cancelled,
        "approved invalidation must end the listing"
    );
    assert_eq!(stale_state, State::Active);
    assert_eq!(balances, [(200, 0), (200, 0)]);
    assert_eq!(releases, 2);

    // The worker may have selected the old request before a new hold and
    // approval took effect. Rechecking must match the selected request itself.
    let current_request = Uuid::now_v7();
    db.staff(
        requester,
        StaffCommand::RequestInvalidation {
            id: current_request,
            listing: stale,
            reason: "Confirmed policy violation".into(),
        },
    )
    .await?;
    db.staff(
        Uuid::now_v7(),
        StaffCommand::ApproveInvalidation {
            id: current_request,
            reason: "Documented moderation decision".into(),
        },
    )
    .await?;
    runtime.invalidate(stale_request, stale).await?;
    let state = || {
        sqlx::query_scalar::<_, State>("SELECT state FROM bazaar_listings WHERE id=$1")
            .bind(stale)
            .fetch_one(&db.pool)
    };
    assert_eq!(state().await?, State::Active);
    runtime.invalidate(current_request, stale).await?;
    assert_eq!(state().await?, State::Cancelled);
    std::fs::remove_dir_all(directory)?;
    db.end().await;
    Ok(())
}

#[test]
fn moderation_reason_fits_persisted_character_limit() {
    let at_limit = format!("{}{}", "Reason for moderation", " ".repeat(479));
    assert_eq!(at_limit.chars().count(), 500);
    assert!(reason_valid(&at_limit).is_ok());
    let beyond_limit = format!("{at_limit} ");
    assert!(matches!(
        reason_valid(&beyond_limit),
        Err(Error::InvalidInput)
    ));
}
