use super::*;
use crate::dashboard::{self, Character, Source};
use std::sync::Mutex;

#[derive(Debug)]
struct Proven {
    cut: Cut,
    stale: bool,
    commercial: bool,
    opt_in: bool,
}
impl Authority for Proven {
    fn revalidate(&self, i: &Intent, now: i64) -> Result<Option<Evidence>> {
        Ok(Some(Evidence {
            observed_at_ms: if self.stale { now - 10001 } else { now },
            clock_uncertainty_ms: 0,
            current_cut: i.character.map(|_| self.cut),
            baseline_complete: true,
            active_account: true,
            channel_opt_in: self.opt_in,
            source_due_at_ms: Some(i.due_at_ms),
            premium_commercial_agrees: self.commercial,
            stamina_minutes: Some(2520),
        }))
    }
}
impl Source for Proven {
    fn characters(&self, _: Uuid, now: i64) -> Result<Option<Vec<Character>>> {
        Ok(Some(vec![Character {
            character: Uuid::from_u128(7),
            cut: self.cut,
            level: Some(20),
            online_at_observation: None,
            stamina_minutes: Some(2520),
            premium_until_ms: None,
            available_bosses: vec![],
            last_session_balance: Some(-10),
            observed_at_ms: if self.stale { now - 10001 } else { now },
        }]))
    }
    fn current_cut(&self, _: Uuid, _: Uuid, _: i64) -> Result<Option<Cut>> {
        Ok(Some(self.cut))
    }
}
fn proven() -> Proven {
    Proven {
        cut: Cut {
            character_revision: 9,
            projection_revision: 12,
            projection_epoch: 1,
            recovery_generation: 3,
        },
        stale: false,
        commercial: true,
        opt_in: true,
    }
}
fn flags() -> Flags {
    Flags {
        dashboard: true,
        reminders: true,
        email: true,
        web_push: true,
    }
}
fn actor(owner: Uuid) -> Actor {
    Actor {
        account: owner,
        active: true,
        staff_access: false,
    }
}
fn intent() -> Intent {
    Intent {
        owner: Uuid::now_v7(),
        character: Some(Uuid::now_v7()),
        cut: Some(proven().cut),
        kind: Kind::Boss,
        entity: "boss/example".into(),
        channel: Channel::Email,
        due_at_ms: 100_000,
    }
}

#[test]
fn evidence_refusals_and_bad_input() -> Result<()> {
    let mut i = intent();
    assert!(eligible(flags(), &i, &proven(), 100_000)?);
    assert!(!eligible(Flags::default(), &i, &proven(), 100_000)?);
    assert!(!eligible(flags(), &i, &Unavailable, 100_000)?);
    let mut p = proven();
    p.stale = true;
    assert!(!eligible(flags(), &i, &p, 100_000)?);
    p.stale = false;
    p.cut.projection_epoch += 1;
    assert!(!eligible(flags(), &i, &p, 100_000)?);
    p = proven();
    p.opt_in = false;
    assert!(!eligible(flags(), &i, &p, 100_000)?);
    i.kind = Kind::Rent;
    assert!(!eligible(flags(), &i, &proven(), 100_000)?);
    i.kind = Kind::Premium;
    i.character = None;
    i.cut = None;
    p = proven();
    p.commercial = false;
    assert!(!eligible(flags(), &i, &p, 100_000)?);
    i.entity = "\ninvalid".into();
    assert!(eligible(flags(), &i, &proven(), 100_000).is_err());
    assert!(!dashboard::fresh(100_001, 100_000));
    Ok(())
}
#[test]
fn dashboard_owner_only_and_locales() -> Result<()> {
    let owner = Uuid::now_v7();
    assert_eq!(
        dashboard::load(flags(), actor(owner), owner, &proven(), 100_000)?.len(),
        1
    );
    assert!(dashboard::load(flags(), actor(Uuid::now_v7()), owner, &proven(), 100_000).is_err());
    let mut staff = actor(owner);
    staff.staff_access = true;
    assert!(dashboard::load(flags(), staff, owner, &proven(), 100_000).is_err());
    assert!(dashboard::load(Flags::default(), actor(owner), owner, &proven(), 100_000).is_err());
    assert!(
        dashboard::load(
            flags(),
            actor(owner),
            owner,
            &dashboard::Unavailable,
            100_000
        )
        .is_err()
    );
    for lang in ["pl", "en"] {
        for kind in [
            Kind::Rent,
            Kind::Premium,
            Kind::Boss,
            Kind::Stamina,
            Kind::Bazaar,
        ] {
            assert!(!message(lang, kind)?.is_empty());
        }
    }
    assert!(message("xx", Kind::Boss).is_err());
    for lang in ["pl", "en"] {
        let html = dashboard::render(flags(), actor(owner), owner, &proven(), 100_000, lang)?;
        assert!(html.contains("<dl>"));
        assert!(html.contains("2520 / 2520"));
    }
    Ok(())
}
#[derive(Debug, Default)]
struct Capture(Mutex<Vec<Uuid>>);
impl Delivery for Capture {
    fn enqueue<'a>(
        &'a self,
        _: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        id: Uuid,
        _: &'a Intent,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let mut ids = self.0.lock().map_err(|_| denied())?;
            if !ids.contains(&id) {
                ids.push(id);
            }
            Ok(())
        })
    }
}
async fn database() -> Result<Option<PgPool>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("PostgreSQL reminder test skipped: PORTAL_TEST_DATABASE_URL unset");
        return Ok(None);
    };
    let admin = PgPool::connect(&url).await?;
    let schema = format!("t79_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |c, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(schema)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    Ok(Some(pool))
}
#[tokio::test]
async fn postgres_idempotency_delivery_refusal_and_cancellation() -> Result<()> {
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let service = Reminders {
        pool: pool.clone(),
        flags: flags(),
    };
    let i = intent();
    let owner = actor(i.owner);
    let p = proven();
    let capture = Capture::default();
    let id = service.schedule(owner, &i, &p, 100_000).await?;
    assert_eq!(service.schedule(owner, &i, &p, 100_000).await?, id);
    assert!(
        service
            .schedule(actor(Uuid::now_v7()), &i, &p, 100_000)
            .await
            .is_err()
    );
    let mut bad = i.clone();
    bad.due_at_ms = -1;
    assert!(service.schedule(owner, &bad, &p, 100_000).await.is_err());
    assert!(!service.dispatch(id, &i, &p, &capture, 99_999).await?);
    assert!(service.dispatch(id, &i, &p, &capture, 100_000).await?);
    assert!(!service.dispatch(id, &i, &p, &capture, 100_000).await?);
    assert_eq!(capture.0.lock().map_err(|_| denied())?.len(), 1);
    let mut next = i.clone();
    next.channel = Channel::WebPush;
    let id2 = service.schedule(owner, &next, &p, 100_000).await?;
    let mut stale = proven();
    stale.stale = true;
    assert!(
        !service
            .dispatch(id2, &next, &stale, &capture, 100_000)
            .await?
    );
    assert!(!service.dispatch(id2, &next, &p, &capture, 100_000).await?);
    next.entity = "boss/other".into();
    let id3 = service.schedule(owner, &next, &p, 100_000).await?;
    assert!(
        service
            .cancel(actor(Uuid::now_v7()), i.owner, id3)
            .await
            .is_err()
    );
    assert!(service.cancel(owner, i.owner, id3).await?);
    sqlx::query("DELETE FROM pd_reminders WHERE account_id=$1")
        .bind(i.owner)
        .execute(&pool)
        .await?;
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&pool)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await?;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn dashboard_http_success_disabled_anonymous_staff_and_bad_language() -> Result<()> {
    use axum::{
        Extension,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let owner = Uuid::now_v7();
    let app = dashboard::router(flags(), std::sync::Arc::new(proven()));
    let response = app
        .clone()
        .layer(Extension(actor(owner)))
        .oneshot(Request::get("/en/account/dashboard").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Account dashboard"));
    assert!(html.contains("width=device-width"));
    let response = app
        .clone()
        .oneshot(Request::get("/en/account/dashboard").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let mut staff = actor(owner);
    staff.staff_access = true;
    let response = app
        .clone()
        .layer(Extension(staff))
        .oneshot(Request::get("/en/account/dashboard").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .layer(Extension(actor(owner)))
        .oneshot(Request::get("/xx/account/dashboard").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = dashboard::router(
        Flags::default(),
        std::sync::Arc::new(dashboard::Unavailable),
    )
    .layer(Extension(actor(owner)))
    .oneshot(Request::get("/en/account/dashboard").body(Body::empty())?)
    .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.headers()[axum::http::header::CONTENT_LANGUAGE],
        "en"
    );
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Journal data is unavailable"));
    assert!(!html.contains(&owner.to_string()));
    Ok(())
}

#[test]
fn premium_units_round_conservatively_and_unknown_stays_unknown() -> Result<()> {
    assert_eq!(premium_deadline_ms(None)?, None);
    assert_eq!(
        premium_deadline_ms(Some(1_790_086_400_000_001))?,
        Some(1_790_086_400_001)
    );
    assert_eq!(
        premium_deadline_ms(Some(1_790_086_400_000_000))?,
        Some(1_790_086_400_000)
    );
    assert!(premium_deadline_ms(Some(u64::MAX)).is_err());
    Ok(())
}

#[tokio::test]
async fn postgres_reminder_identity_includes_character_and_cut() -> Result<()> {
    let started = std::time::Instant::now();
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let service = Reminders {
        pool: pool.clone(),
        flags: flags(),
    };
    let first = intent();
    let mut second = first.clone();
    second.character = Some(Uuid::now_v7());
    let p = proven();
    let owner = actor(first.owner);
    let one = service.schedule(owner, &first, &p, 100_000).await?;
    let two = service.schedule(owner, &second, &p, 100_000).await?;
    assert_ne!(one, two);
    assert_eq!(service.schedule(owner, &first, &p, 100_000).await?, one);
    assert_eq!(service.schedule(owner, &second, &p, 100_000).await?, two);
    let mut next_cut = proven();
    next_cut.cut.character_revision += 1;
    let mut third = first.clone();
    third.cut = Some(next_cut.cut);
    let three = service.schedule(owner, &third, &next_cut, 100_000).await?;
    assert_ne!(one, three);
    let capture = Capture::default();
    assert!(service.dispatch(one, &first, &p, &capture, 100_000).await?);
    assert!(
        service
            .dispatch(two, &second, &p, &capture, 100_000)
            .await?
    );
    assert!(!service.dispatch(one, &first, &p, &capture, 100_000).await?);
    assert!(
        !service
            .dispatch(two, &second, &p, &capture, 100_000)
            .await?
    );
    assert_eq!(capture.0.lock().map_err(|_| denied())?.len(), 2);
    let mut account = first.clone();
    account.kind = Kind::Premium;
    account.character = None;
    account.cut = None;
    let account_id = service.schedule(owner, &account, &p, 100_000).await?;
    assert_eq!(
        service.schedule(owner, &account, &p, 100_000).await?,
        account_id
    );
    // New-first rolling upgrade retries must return the durable scoped ID,
    // including when the new worker has already delivered it.
    for expected_state in ["pending", "delivered", "cancelled"] {
        let mut retry = first.clone();
        retry.entity = format!("boss/new-first-{expected_state}");
        let canonical = service.schedule(owner, &retry, &p, 100_000).await?;
        if expected_state == "delivered" {
            assert!(
                service
                    .dispatch(canonical, &retry, &p, &capture, 100_000)
                    .await?
            );
        }
        if expected_state == "cancelled" {
            assert!(service.cancel(owner, retry.owner, canonical).await?);
        }
        for _ in 0..2 {
            let returned: Uuid = sqlx::query_scalar("INSERT INTO pd_reminders(id,account_id,character_id,kind,entity_key,channel,due_at_ms,cut) VALUES($1,$2,$3,'boss',$4,'email',$5,$6) ON CONFLICT(account_id,kind,entity_key,channel,due_at_ms) DO UPDATE SET updated_at=pd_reminders.updated_at RETURNING id")
                .bind(Uuid::now_v7()).bind(retry.owner).bind(retry.character).bind(&retry.entity).bind(retry.due_at_ms).bind(retry.cut.map(serde_json::to_value).transpose()?).fetch_one(&pool).await?;
            assert_eq!(returned, canonical);
            assert_eq!(
                service.schedule(owner, &retry, &p, 100_000).await?,
                canonical
            );
            let states: (String, String) = sqlx::query_as("SELECT l.state,s.state FROM pd_reminders l JOIN pd_scoped_reminders s USING(id) WHERE l.id=$1")
                .bind(canonical).fetch_one(&pool).await?;
            assert_eq!(states, (expected_state.into(), expected_state.into()));
        }
    }
    // Old binaries retain their original table and conflict target. Their
    // pending IDs remain dispatchable by the new scheduler during an upgrade.
    let mut legacy = first.clone();
    legacy.entity = "boss/legacy".into();
    let legacy_id = Uuid::now_v7();
    sqlx::query("INSERT INTO pd_reminders(id,account_id,character_id,kind,entity_key,channel,due_at_ms,cut) VALUES($1,$2,$3,'boss',$4,'email',$5,$6)")
        .bind(legacy_id).bind(legacy.owner).bind(legacy.character).bind(&legacy.entity).bind(legacy.due_at_ms).bind(legacy.cut.map(serde_json::to_value).transpose()?).execute(&pool).await?;
    assert_eq!(
        service.schedule(owner, &legacy, &p, 100_000).await?,
        legacy_id
    );
    assert!(
        service
            .dispatch(legacy_id, &legacy, &p, &capture, 100_000)
            .await?
    );
    let legacy_state: String = sqlx::query_scalar("SELECT state FROM pd_reminders WHERE id=$1")
        .bind(legacy_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(legacy_state, "delivered");
    let rejected_character = Uuid::now_v7();
    let rejected: Option<Uuid> = sqlx::query_scalar("INSERT INTO pd_reminders(id,account_id,character_id,kind,entity_key,channel,due_at_ms,cut) VALUES($1,$2,$3,'boss',$4,'email',$5,$6) ON CONFLICT(account_id,kind,entity_key,channel,due_at_ms) DO UPDATE SET updated_at=pd_reminders.updated_at WHERE pd_reminders.character_id IS NOT DISTINCT FROM EXCLUDED.character_id AND pd_reminders.cut IS NOT DISTINCT FROM EXCLUDED.cut RETURNING id")
        .bind(Uuid::now_v7()).bind(legacy.owner).bind(rejected_character).bind(&legacy.entity).bind(legacy.due_at_ms).bind(legacy.cut.map(serde_json::to_value).transpose()?).fetch_optional(&pool).await?;
    assert!(rejected.is_none());
    let refused_intents: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pd_scoped_reminders WHERE character_id=$1")
            .bind(rejected_character)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        refused_intents, 0,
        "a legacy scope refusal must not schedule work"
    );
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&pool)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await?;
    pool.close().await;
    eprintln!(
        "PG postgres_reminder_identity_includes_character_and_cut {:?}",
        started.elapsed()
    );
    Ok(())
}

async fn auction(pool: &PgPool, owner: Uuid, end_in_seconds: f64) -> Result<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
         VALUES(uuidv7(),$1,'item','auction','coins',100,false,'active',
                clock_timestamp()+make_interval(secs=>$2)) RETURNING id",
    )
    .bind(owner)
    .bind(end_in_seconds)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
async fn postgres_local_reminder_jobs_revalidate_at_dispatch() -> Result<()> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&pool)
        .await?;
    let result = local_reminder_jobs(&pool).await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await?;
    result
}

async fn local_reminder_jobs(pool: &PgPool) -> Result<()> {
    use oteryn_db::outbox;
    use oteryn_notify::CaptureSender;

    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
         VALUES('reminders@example.invalid',now(),'fixture','active','pl') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let service = Reminders {
        pool: pool.clone(),
        flags: flags(),
    };
    let disabled = Reminders {
        pool: pool.clone(),
        flags: Flags::default(),
    };
    let owner_actor = actor(owner);
    auction(pool, owner, 3600.0).await?;
    let first = auction(pool, owner, 240.0).await?;
    assert!(
        !service
            .preference(owner_actor, owner, Kind::Bazaar, Channel::Email)
            .await?
    );
    assert_eq!(service.schedule_bazaar_reminders().await?, 0);
    assert!(
        service
            .set_preference(
                actor(Uuid::now_v7()),
                owner,
                Kind::Bazaar,
                Channel::Email,
                true
            )
            .await
            .is_err()
    );
    assert!(
        service
            .set_preference(owner_actor, owner, Kind::Rent, Channel::Email, true)
            .await
            .is_err()
    );
    assert!(
        disabled
            .set_preference(owner_actor, owner, Kind::Bazaar, Channel::Email, true)
            .await
            .is_err()
    );
    service
        .set_preference(owner_actor, owner, Kind::Bazaar, Channel::Email, true)
        .await?;
    assert!(
        service
            .preference(owner_actor, owner, Kind::Bazaar, Channel::Email)
            .await?
    );
    assert_eq!(disabled.schedule_bazaar_reminders().await?, 0);
    let (left, right) = tokio::join!(
        service.schedule_bazaar_reminders(),
        service.schedule_bazaar_reminders()
    );
    assert_eq!(left? + right?, 1);
    assert_eq!(service.schedule_bazaar_reminders().await?, 0);

    let sender = CaptureSender::default();
    let jobs = outbox::claim(pool, 10, 60).await?;
    assert_eq!(jobs.len(), 1);
    assert!(!disabled.dispatch_bazaar_reminder(&jobs[0], &sender).await?);
    let (left, right) = tokio::join!(
        service.dispatch_bazaar_reminder(&jobs[0], &sender),
        service.dispatch_bazaar_reminder(&jobs[0], &sender)
    );
    assert_ne!(left?, right?);
    assert!(!service.dispatch_bazaar_reminder(&jobs[0], &sender).await?);
    assert!(outbox::finish(pool, &jobs[0], None, false).await?);

    // An active listing past its deadline is stale even if Bazaar expiry has not run.
    sqlx::query(
        "UPDATE bazaar_listings SET ends_at=clock_timestamp()-interval '1 second' WHERE id=$1",
    )
    .bind(first)
    .execute(pool)
    .await?;
    for change in [
        "deadline",
        "expired",
        "held",
        "closed",
        "opt_out",
        "new_consent",
    ] {
        let listing = auction(pool, owner, 240.0).await?;
        assert_eq!(service.schedule_bazaar_reminders().await?, 1, "{change}");
        let jobs = outbox::claim(pool, 10, 60).await?;
        assert_eq!(jobs.len(), 1);
        match change {
            "deadline" => {
                sqlx::query(
                    "UPDATE bazaar_listings SET ends_at=ends_at+interval '1 hour' WHERE id=$1",
                )
                .bind(listing)
                .execute(pool)
                .await?;
            }
            "expired" => {
                // Move the entire fixture back in time so the deadline still
                // matches the queued evidence. Only freshness should fail.
                sqlx::query(
                    "WITH source AS (
                         UPDATE bazaar_listings SET ends_at=date_trunc('second',now())-interval '1 second'
                         WHERE id=$1 RETURNING id,extract(epoch FROM ends_at)::bigint AS ends_at_s
                     ), job AS (
                         UPDATE outbox SET payload=jsonb_set(payload,'{ends_at_us}',to_jsonb(source.ends_at_s*1000000))
                         FROM source WHERE outbox.id=$2
                         RETURNING (payload->>'reminder')::uuid AS reminder,source.*
                     )
                     UPDATE pd_scoped_reminders r SET entity_key=concat('bazaar/',job.id,'/',job.ends_at_s*1000000),
                         due_at_ms=(job.ends_at_s-300)*1000
                     FROM job WHERE r.id=job.reminder",
                )
                .bind(listing)
                .bind(jobs[0].id)
                .execute(pool)
                .await?;
            }
            "closed" => {
                sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
                    .bind(owner)
                    .execute(pool)
                    .await?;
            }
            "held" => {
                sqlx::query("INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason) VALUES($1,1,$2,'Fixture moderation hold')")
                    .bind(listing).bind(owner).execute(pool).await?;
            }
            _ => {
                disabled
                    .set_preference(owner_actor, owner, Kind::Bazaar, Channel::Email, false)
                    .await?;
                if change == "new_consent" {
                    service
                        .set_preference(owner_actor, owner, Kind::Bazaar, Channel::Email, true)
                        .await?;
                }
            }
        }
        assert!(
            !service.dispatch_bazaar_reminder(&jobs[0], &sender).await?,
            "{change}"
        );
        assert!(outbox::finish(pool, &jobs[0], None, false).await?);
        sqlx::query("DELETE FROM bazaar_moderation_holds WHERE listing_id=$1")
            .bind(listing)
            .execute(pool)
            .await?;
        sqlx::query("UPDATE bazaar_listings SET state='cancelled' WHERE id=$1")
            .bind(listing)
            .execute(pool)
            .await?;
        sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
            .bind(owner)
            .execute(pool)
            .await?;
        service
            .set_preference(owner_actor, owner, Kind::Bazaar, Channel::Email, true)
            .await?;
    }
    auction(pool, owner, 360.0).await?;
    assert_eq!(service.schedule_bazaar_reminders().await?, 1);
    assert!(outbox::claim(pool, 10, 60).await?.is_empty());
    let emails = sender.emails.lock().map_err(|_| denied())?;
    assert_eq!(emails.len(), 1);
    assert_eq!(emails[0].recipient, "reminders@example.invalid");
    assert_eq!(emails[0].subject, "Licytacja na bazarze wkrótce się kończy");
    Ok(())
}
