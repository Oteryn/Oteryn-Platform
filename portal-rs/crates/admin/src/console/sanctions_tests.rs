use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use oteryn_web::session::COOKIE_NAME;
use tower::ServiceExt;

#[test]
fn validates_typed_review_inputs() {
    let now = OffsetDateTime::UNIX_EPOCH + time::Duration::hours(1);
    assert!(expiry(Kind::Mute, "1970-01-01T02:00", now).is_ok());
    assert!(expiry(Kind::Jail, "1970-01-01T01:00", now).is_err());
    assert!(expiry(Kind::Mute, "", now).is_err());
    assert!(expiry(Kind::Ban, "", now).is_ok());
    assert!(expiry(Kind::Ban, "1970-03-01T01:00", now).is_err());
    assert!(expiry(Kind::Ban, "1970-01-01T02:00+01:00", now).is_err());
    let target = Uuid::now_v7();
    let report = Uuid::now_v7();
    let form = format!(
        "_csrf=test&lang=en&target={target}&report={report}&kind=mute&expires=1970-01-01T02%3A00"
    );
    assert!(serde_urlencoded::from_str::<Apply>(&format!("{form}&reason=conduct")).is_ok());
    assert!(serde_urlencoded::from_str::<Apply>(&format!("{form}&reason=arbitrary")).is_err());
}

#[test]
fn review_lifecycle_requires_current_revision_and_independent_approval() {
    let requester = Uuid::now_v7();
    let reviewer = Uuid::now_v7();
    let advance = |stage, revision, action, actor, eligible| {
        transition(
            stage,
            i64::from(stage),
            revision,
            action,
            requester,
            actor,
            eligible,
        )
    };
    assert_eq!(advance(1, 1, Action::Approve, reviewer, true), Ok(2));
    assert_eq!(advance(2, 2, Action::Lift, requester, true), Ok(3));
    assert_eq!(advance(3, 3, Action::Approve, reviewer, true), Ok(4));
    assert_eq!(
        advance(1, 1, Action::Approve, requester, true),
        Err(Error::Denied)
    );
    assert_eq!(
        advance(3, 3, Action::Approve, requester, true),
        Err(Error::Denied)
    );
    assert_eq!(
        advance(3, 2, Action::Approve, reviewer, true),
        Err(Error::Conflict)
    );
    assert_eq!(
        advance(4, 4, Action::Lift, requester, true),
        Err(Error::Conflict)
    );
    assert_eq!(
        advance(1, 1, Action::Approve, reviewer, false),
        Err(Error::Conflict)
    );
}

#[tokio::test]
async fn persists_scoped_reviews_and_audits() -> Result<(), Box<dyn std::error::Error>> {
    with_review_db(exercise_review).await
}

async fn with_review_db(
    exercise: impl AsyncFnOnce(&PgPool) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("sanction_review_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result = exercise(&pool).await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

async fn account(pool: &PgPool) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES($1,'test-only','active',clock_timestamp(),'en') RETURNING id",
    )
    .bind(format!("{}@example.invalid", Uuid::now_v7()))
    .fetch_one(pool)
    .await
}

async fn staff(pool: &PgPool, seed: u8) -> Result<CheckContext, sqlx::Error> {
    let actor = account(pool).await?;
    let session_hash: [u8; 32] = Sha256::digest(browser_bearer(seed).as_bytes()).into();
    let grant = format!("{:064x}", 256 + u16::from(seed));
    use sha2::{Digest, Sha256};
    let grant_hash: [u8; 32] = Sha256::digest(grant.as_bytes()).into();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'",
    ).bind(actor).execute(pool).await?;
    sqlx::query(
        "WITH m AS (INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true) RETURNING generation)
         INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
         SELECT $3,$1,generation,sha256(convert_to('test-only','UTF8')),'grant',clock_timestamp()+interval '1 hour' FROM m",
    ).bind(actor).bind([0u8; 32].as_slice()).bind(grant_hash.as_slice()).execute(pool).await?;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,sudo_until,data,authorization_generation)
         SELECT $2,id,'review-test',repeat('a',64),clock_timestamp()+interval '1 hour',clock_timestamp()+interval '1 hour',
                clock_timestamp()+interval '14 minutes',jsonb_build_object('mfa_grant',$3::text),native_security_generation
         FROM accounts WHERE id=$1",
    ).bind(actor).bind(session_hash.as_slice()).bind(grant).execute(pool).await?;
    Ok(CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(rbac::SessionProof {
            session_hash,
            grant_hash,
        }),
    })
}

async fn exercise_review(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    oteryn_db::migrate(pool).await?;
    let service = Service {
        pool: pool.clone(),
        auth: Authorizer::new(
            pool.clone(),
            crate::web::PortalIdentity::configured(pool.clone()),
        )
        .with_game_flags(rbac::GamePermissionFlags {
            enabled: true,
            deploy: false,
        }),
    };
    let proposer = staff(pool, 1).await?;
    let reviewer = staff(pool, 2).await?;
    let (target, report) = review_scope(pool).await?;
    let grant = |staff: CheckContext| async move {
        sqlx::query("INSERT INTO admin_sanction_review_grants(staff_id,target_id) VALUES($1,$2)")
            .bind(staff.account)
            .bind(target)
            .execute(pool)
            .await
    };
    grant(proposer).await?;
    let apply = || Apply {
        _csrf: String::new(),
        lang: "en".into(),
        target,
        report,
        kind: Kind::Ban,
        reason: Reason::Conduct,
        expires: String::new(),
    };
    let advance = |revision, action, reason| Advance {
        _csrf: String::new(),
        lang: "en".into(),
        revision,
        action,
        reason,
    };
    assert_eq!(service.propose(reviewer, apply()).await, Err(Error::Denied));
    let id = service.propose(proposer, apply()).await?;
    assert_eq!(
        service.propose(proposer, apply()).await,
        Err(Error::Conflict)
    );
    assert_eq!(
        service
            .advance(proposer, id, advance(1, Action::Approve, None))
            .await,
        Err(Error::Denied)
    );
    assert_eq!(
        service
            .advance(reviewer, id, advance(1, Action::Approve, None))
            .await,
        Err(Error::Denied)
    );
    grant(reviewer).await?;
    service
        .advance(reviewer, id, advance(1, Action::Approve, None))
        .await?;
    service
        .advance(
            proposer,
            id,
            advance(2, Action::Lift, Some(LiftReason::Review)),
        )
        .await?;
    service
        .advance(reviewer, id, advance(3, Action::Approve, None))
        .await?;
    let row: Review = sqlx::query_as("SELECT * FROM admin_sanction_review_history WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    assert_eq!(row.stage(), 4);
    let revisions: Vec<String> = sqlx::query_scalar(
        "SELECT after->>'revision' FROM audit_log WHERE target=$1 ORDER BY after->>'revision'",
    )
    .bind(id.to_string())
    .fetch_all(pool)
    .await?;
    assert_eq!(revisions, ["1", "2", "3", "4"]);
    let game_commands: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM support_enforcement_commands) + (SELECT count(*) FROM admin_control_requests)",
    ).fetch_one(pool).await?;
    assert_eq!(game_commands, 0);
    Ok(())
}

fn browser_bearer(seed: u8) -> String {
    format!("{seed:064x}")
}

async fn review_scope(pool: &PgPool) -> Result<(Uuid, Uuid), sqlx::Error> {
    let subject = account(pool).await?;
    let target: Uuid = sqlx::query_scalar(
        "WITH w AS (INSERT INTO world_status(id,name) VALUES(uuidv7(),'Review world') RETURNING id)
         INSERT INTO admin_sanction_review_targets(world_id,account_id,character_id)
         SELECT id,$1,uuidv7() FROM w RETURNING admin_sanction_review_targets.id",
    )
    .bind(subject)
    .fetch_one(pool)
    .await?;
    let report = sqlx::query_scalar(
        "INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
         VALUES($1,uuidv7(),'player','conduct',($1::uuid)::text) RETURNING id",
    ).bind(subject).fetch_one(pool).await?;
    Ok((target, report))
}

async fn migrate_review_predecessor(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    let version = oteryn_db::MIGRATOR
        .iter()
        .map(|m| m.version)
        .filter(|version| *version < 20261215001030)
        .max()
        .ok_or(sqlx::migrate::MigrateError::VersionMissing(20261215001030))?;
    oteryn_db::MIGRATOR.run_to(version, pool).await
}

fn review_browser(pool: &PgPool) -> Router {
    let identity = crate::web::PortalIdentity::configured_from(pool.clone(), &|key| {
        (key == "OTERYN_MFA_KEY").then(|| "07".repeat(32))
    });
    crate::web::guarded(
        routes(pool.clone(), identity.clone()),
        pool.clone(),
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity,
        Permission::Access,
    )
}

async fn browser(
    app: &Router,
    seed: u8,
    method: Method,
    path: &str,
    body: &str,
) -> Result<Response, Box<dyn std::error::Error>> {
    Ok(app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", format!("{COOKIE_NAME}={}", browser_bearer(seed)))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body.to_owned()))?,
        )
        .await?)
}

async fn html(response: Response, lang: &str) -> Result<String, Box<dyn std::error::Error>> {
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(body.contains(&format!("<html lang=\"{lang}\"")));
    Ok(body)
}

async fn scoped_staff(pool: &PgPool, target: Uuid, seed: u8) -> Result<Uuid, sqlx::Error> {
    let actor = staff(pool, seed).await?.account;
    sqlx::query("INSERT INTO admin_sanction_review_grants(staff_id,target_id) VALUES($1,$2)")
        .bind(actor)
        .bind(target)
        .execute(pool)
        .await?;
    Ok(actor)
}

#[tokio::test]
async fn postgres_expired_apply_review_allows_one_new_generation()
-> Result<(), Box<dyn std::error::Error>> {
    with_review_db(exercise_expired_apply).await
}

async fn exercise_expired_apply(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    migrate_review_predecessor(pool).await?;
    let (target, report) = review_scope(pool).await?;
    let proposer = scoped_staff(pool, target, 1).await?;
    scoped_staff(pool, target, 2).await?;
    let old: Uuid = sqlx::query_scalar(
        "INSERT INTO admin_sanction_reviews(target_id,report_id,kind,reason,requested_by,created_at)
         VALUES($1,$2,'ban','conduct',$3,now()-interval '31 minutes') RETURNING id",
    ).bind(target).bind(report).bind(proposer).fetch_one(pool).await?;
    oteryn_db::migrate(pool).await?;
    let app = review_browser(pool);
    let csrf = "a".repeat(64);
    let approve = format!("_csrf={csrf}&lang=pl&revision=1&action=approve");
    let old_path = format!("{PATH}/{old}");
    assert_eq!(
        browser(&app, 2, Method::POST, &old_path, &approve)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    let proposal = format!(
        "_csrf={csrf}&lang=en&target={target}&report={report}&kind=ban&reason=cheating&expires="
    );
    sqlx::query("ALTER TABLE admin_sanction_reviews ADD CONSTRAINT test_refuse_reproposal CHECK (reason <> 'cheating')")
        .execute(pool).await?;
    assert_eq!(
        browser(&app, 1, Method::POST, PATH, &proposal)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let still_current: bool =
        sqlx::query_scalar("SELECT NOT archived FROM admin_sanction_review_history WHERE id=$1")
            .bind(old)
            .fetch_one(pool)
            .await?;
    assert!(still_current);
    sqlx::query("ALTER TABLE admin_sanction_reviews DROP CONSTRAINT test_refuse_reproposal")
        .execute(pool)
        .await?;
    let (a, b) = tokio::join!(
        browser(&app, 1, Method::POST, PATH, &proposal),
        browser(&app, 2, Method::POST, PATH, &proposal),
    );
    let (a, b) = (a?, b?);
    let (created, refused, proposer_seed, reviewer_seed) = if a.status() == StatusCode::SEE_OTHER {
        (a, b, 1, 2)
    } else {
        (b, a, 2, 1)
    };
    assert_eq!(created.status(), StatusCode::SEE_OTHER);
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let new_path = created.headers()[header::LOCATION].to_str()?.to_owned();
    let new_id = Uuid::parse_str(new_path.split_once("id=").ok_or("review redirect")?.1)?;
    assert_ne!(old, new_id);
    assert_eq!(
        browser(&app, 2, Method::POST, &old_path, &approve)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    let new_post = format!("{PATH}/{new_id}");
    assert_eq!(
        browser(&app, proposer_seed, Method::POST, &new_post, &approve)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        browser(&app, reviewer_seed, Method::POST, &new_post, &approve)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let list = html(
        browser(&app, 1, Method::GET, &format!("{PATH}?lang=en"), "").await?,
        "en",
    )
    .await?;
    for id in [old, new_id] {
        assert!(list.contains(&id.to_string()));
    }
    let old_detail = html(
        browser(&app, 2, Method::GET, &review_url("pl", old), "").await?,
        "pl",
    )
    .await?;
    assert!(old_detail.contains(&tr("pl", "sanctions-expired")));
    assert!(!old_detail.contains("value=\"approve\""));
    let preserved: (bool, bool, String) = sqlx::query_as(
        "SELECT archived, apply_approved_by IS NULL, reason FROM admin_sanction_review_history WHERE id=$1",
    ).bind(old).fetch_one(pool).await?;
    assert_eq!(preserved, (true, true, "conduct".into()));

    // An archived attempt still counts in the proposer's rolling budget.
    let recent_active: i32 = 19 - i32::from(proposer_seed == 1);
    sqlx::query(
        "WITH reports AS (
             INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
             SELECT reporter_account_id,uuidv7(),report_type,category,target_reference
             FROM player_reports CROSS JOIN generate_series(1,$4::integer) WHERE id=$2
             RETURNING id
         )
         INSERT INTO admin_sanction_reviews(target_id,report_id,kind,reason,requested_by,created_at)
         SELECT $1,id,'ban','conduct',$3,now()-interval '35 minutes' FROM reports",
    ).bind(target).bind(report).bind(proposer).bind(recent_active).execute(pool).await?;
    assert_eq!(
        browser(&app, 1, Method::POST, PATH, &proposal)
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    Ok(())
}

#[tokio::test]
async fn postgres_expired_lift_review_reopens_without_replaying_approval()
-> Result<(), Box<dyn std::error::Error>> {
    with_review_db(exercise_expired_lift).await
}

async fn exercise_expired_lift(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    migrate_review_predecessor(pool).await?;
    let (target, report) = review_scope(pool).await?;
    let proposer = scoped_staff(pool, target, 1).await?;
    let reviewer = scoped_staff(pool, target, 2).await?;
    let review_id: Uuid = sqlx::query_scalar(
        "INSERT INTO admin_sanction_reviews(target_id,report_id,kind,reason,requested_by,created_at,
            apply_approved_by,apply_approved_at,lift_requested_by,lift_requested_at,lift_reason)
         VALUES($1,$2,'ban','conduct',$3,now()-interval '40 minutes',$4,now()-interval '39 minutes',
            $3,now()-interval '31 minutes','appeal') RETURNING id",
    ).bind(target).bind(report).bind(proposer).bind(reviewer).fetch_one(pool).await?;
    oteryn_db::migrate(pool).await?;
    let app = review_browser(pool);
    let path = format!("{PATH}/{review_id}");
    let csrf = "a".repeat(64);
    let lift = format!("_csrf={csrf}&lang=pl&revision=3&action=lift&reason=correction");
    let old_approve = format!("_csrf={csrf}&lang=en&revision=3&action=approve");
    let detail_path = review_url("pl", review_id);
    let expired = html(browser(&app, 1, Method::GET, &detail_path, "").await?, "pl").await?;
    assert!(expired.contains("value=\"lift\""));
    assert!(expired.contains(&tr("pl", "sanctions-expired")));
    assert_eq!(
        browser(&app, 2, Method::POST, &path, &old_approve)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    // Force failure after the archive insert so neither generation nor history can commit.
    sqlx::query("ALTER TABLE admin_sanction_reviews ADD CONSTRAINT test_refuse_lift_generation CHECK (lift_generation = 0)")
        .execute(pool).await?;
    assert_eq!(
        browser(&app, 1, Method::POST, &path, &lift).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let archived: i64 =
        sqlx::query_scalar("SELECT count(*) FROM admin_sanction_expired_lift_reviews")
            .fetch_one(pool)
            .await?;
    assert_eq!(archived, 0);
    sqlx::query("ALTER TABLE admin_sanction_reviews DROP CONSTRAINT test_refuse_lift_generation")
        .execute(pool)
        .await?;
    let (a, b) = tokio::join!(
        browser(&app, 1, Method::POST, &path, &lift),
        browser(&app, 1, Method::POST, &path, &lift),
    );
    let mut results = [a?.status(), b?.status()];
    results.sort();
    assert_eq!(results, [StatusCode::SEE_OTHER, StatusCode::CONFLICT]);
    assert_eq!(
        browser(&app, 2, Method::POST, &path, &old_approve)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    let detail = html(
        browser(&app, 2, Method::GET, &review_url("en", review_id), "").await?,
        "en",
    )
    .await?;
    assert!(detail.contains("name=\"revision\" value=\"5\""));
    assert!(detail.contains(&tr("en", "sanctions-lift-appeal")));
    let approve = format!("_csrf={csrf}&lang=en&revision=5&action=approve");
    assert_eq!(
        browser(&app, 1, Method::POST, &path, &approve)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        browser(&app, 2, Method::POST, &path, &approve)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let durable: (Option<Uuid>, Vec<String>, Vec<i32>) = sqlx::query_as(
        "SELECT lift_approved_by,
           ARRAY(SELECT reason FROM admin_sanction_expired_lift_reviews WHERE review_id=r.id),
           ARRAY(SELECT (after->>'revision')::integer FROM audit_log
                 WHERE target=r.id::text ORDER BY (after->>'revision')::integer)
         FROM admin_sanction_reviews r WHERE id=$1",
    )
    .bind(review_id)
    .fetch_one(pool)
    .await?;
    assert_eq!(durable, (Some(reviewer), vec!["appeal".into()], vec![5, 6]));
    Ok(())
}
