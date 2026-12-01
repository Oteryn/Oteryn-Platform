use super::*;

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
async fn persists_scoped_reviews_and_audits() -> TestResult {
    review_fixture(false).await
}

#[tokio::test]
async fn postgres_expired_lift_retry_preserves_history_and_fences_stale_approvals() -> TestResult {
    review_fixture(true).await
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn review_fixture(retry: bool) -> TestResult {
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
    let result = if retry {
        exercise_expired_lift(&pool).await
    } else {
        exercise_review(&pool).await
    };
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

fn review_bearer(seed: u8) -> String {
    format!("{seed:02x}").repeat(32)
}

async fn staff(pool: &PgPool, seed: u8) -> Result<CheckContext, sqlx::Error> {
    let actor = account(pool).await?;
    use sha2::{Digest, Sha256};
    let session_hash: [u8; 32] = Sha256::digest(review_bearer(seed)).into();
    let grant = oteryn_identity::mfa::random_token()?;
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
    let row: Review = sqlx::query_as("SELECT * FROM admin_sanction_reviews WHERE id=$1")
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

async fn exercise_expired_lift(pool: &PgPool) -> TestResult {
    use super::super::access::{self, Flags, StoredMetadata};
    use crate::web::{PanelConfig, PortalIdentity};
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    // Seed a genuine pre-migration row with the old version-3 form outstanding.
    oteryn_db::MIGRATOR.run_to(20261206103040, pool).await?;
    let proposer = staff(pool, 3).await?;
    let reviewer = staff(pool, 4).await?;
    staff(pool, 5).await?;
    let subject = account(pool).await?;
    let (target, report): (Uuid, Uuid) = sqlx::query_as(
        "WITH w AS (INSERT INTO world_status(id,name) VALUES(uuidv7(),'Retry world') RETURNING id),
          t AS (INSERT INTO admin_sanction_review_targets(world_id,account_id,character_id)
                SELECT id,$1,uuidv7() FROM w RETURNING id),
          r AS (INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
                VALUES($1,uuidv7(),'player','conduct',($1::uuid)::text) RETURNING id)
         SELECT t.id,r.id FROM t,r",
    ).bind(subject).fetch_one(pool).await?;
    for actor in [proposer, reviewer] {
        sqlx::query("INSERT INTO admin_sanction_review_grants(staff_id,target_id) VALUES($1,$2)")
            .bind(actor.account)
            .bind(target)
            .execute(pool)
            .await?;
    }
    let (id, expired_at): (Uuid, OffsetDateTime) = sqlx::query_as(
        "INSERT INTO admin_sanction_reviews
         (target_id,report_id,kind,reason,requested_by,created_at,apply_approved_by,apply_approved_at,
          lift_requested_by,lift_requested_at,lift_reason)
         VALUES($1,$2,'ban','conduct',$3,now()-interval '1 hour',$4,now()-interval '50 minutes',
                $3,now()-interval '31 minutes','correction')
         RETURNING id,lift_requested_at",
    ).bind(target).bind(report).bind(proposer.account).bind(reviewer.account).fetch_one(pool).await?;
    let timed: Uuid = sqlx::query_scalar(
        "INSERT INTO admin_sanction_reviews
         (target_id,report_id,kind,reason,expires_at,requested_by,created_at,apply_approved_by,
          apply_approved_at,lift_requested_by,lift_requested_at,lift_reason)
         VALUES($1,$2,'mute','conduct',now()-interval '1 minute',$3,now()-interval '1 hour',
                $4,now()-interval '50 minutes',$3,now()-interval '31 minutes','correction')
         RETURNING id",
    )
    .bind(target)
    .bind(report)
    .bind(proposer.account)
    .bind(reviewer.account)
    .fetch_one(pool)
    .await?;
    oteryn_db::migrate(pool).await?;

    let app = |console| {
        let flags = Flags { console };
        let identity = PortalIdentity::configured_from(pool.clone(), &|key| {
            (key == "OTERYN_MFA_KEY").then(|| "ab".repeat(32))
        });
        access::router(
            pool.clone(),
            flags,
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            identity.clone(),
            identity.clone(),
            StoredMetadata::new(pool.clone(), flags, identity, Default::default()),
        )
    };
    let get = async |app: Router, path: String, seed| -> TestResult<Response> {
        let request = Request::get(path)
            .header("host", "staff.test")
            .header(
                "cookie",
                format!("__Host-oteryn_session={}", review_bearer(seed)),
            )
            .body(Body::empty())?;
        Ok(app.oneshot(request).await?)
    };
    let post = async |app: Router, id, seed, fields: &str, csrf: &str| -> TestResult<StatusCode> {
        let request = Request::post(format!("{PATH}/{id}"))
            .header("host", "staff.test")
            .header(
                "cookie",
                format!("__Host-oteryn_session={}", review_bearer(seed)),
            )
            .header("origin", "https://staff.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={csrf}&{fields}")))?;
        Ok(app.oneshot(request).await?.status())
    };
    let csrf = "a".repeat(64);
    let retry = "lang=en&revision=3&action=lift&reason=appeal";
    let old_approval = "lang=pl&revision=3&action=approve";
    let active = app(true);
    assert_eq!(
        get(app(false), review_url("en", id), 3).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(app(false), id, 3, retry, &csrf).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(active.clone(), review_url("en", id), 5).await?.status(),
        StatusCode::FORBIDDEN
    );
    for lang in ["pl", "en"] {
        let list = get(active.clone(), format!("{PATH}?lang={lang}"), 3).await?;
        assert_eq!(list.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(list.into_body(), 100000).await?.to_vec())?;
        assert!(html.contains(&format!("{PATH}?lang={lang}&amp;id={id}")));
        let expired = tr(lang, "sanctions-lift-window-expired");
        assert!(html.contains(&expired));
        let detail = get(active.clone(), review_url(lang, id), 3).await?;
        assert_eq!(detail.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(detail.into_body(), 100000).await?.to_vec())?;
        assert!(html.contains(&expired));
        assert!(html.contains("name=\"action\" value=\"lift\""));
        assert!(html.contains("name=\"revision\" value=\"3\""));
        assert!(!html.contains("name=\"action\" value=\"approve\""));
        let timed = get(active.clone(), review_url(lang, timed), 3).await?;
        let html = String::from_utf8(to_bytes(timed.into_body(), 100000).await?.to_vec())?;
        assert!(!html.contains("name=\"action\" value=\"lift\""));
    }
    assert_eq!(
        post(active.clone(), id, 4, old_approval, &csrf).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(active.clone(), timed, 3, retry, &csrf).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(active.clone(), id, 5, retry, &csrf).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(active.clone(), id, 3, retry, "invalid").await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            active.clone(),
            id,
            3,
            "lang=en&revision=3&action=lift",
            &csrf
        )
        .await?,
        StatusCode::BAD_REQUEST
    );

    // An audit failure must roll back both the archive and the new attempt.
    sqlx::raw_sql(
        "CREATE FUNCTION reject_lift_audit() RETURNS trigger LANGUAGE plpgsql
                   AS 'BEGIN RAISE EXCEPTION ''test audit failure''; END';
                   CREATE TRIGGER reject_lift_audit BEFORE INSERT ON audit_log
                   FOR EACH ROW EXECUTE FUNCTION reject_lift_audit()",
    )
    .execute(pool)
    .await?;
    assert_eq!(
        post(active.clone(), id, 3, retry, &csrf).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let rollback: (i64, i64) = sqlx::query_as(
        "SELECT lift_retry_count,(SELECT count(*) FROM admin_sanction_expired_lifts)
         FROM admin_sanction_reviews WHERE id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    assert_eq!(rollback, (0, 0));
    sqlx::query("DROP TRIGGER reject_lift_audit ON audit_log")
        .execute(pool)
        .await?;

    let (left, right) = tokio::join!(
        post(active.clone(), id, 3, retry, &csrf),
        post(active.clone(), id, 3, retry, &csrf),
    );
    assert!(matches!(
        (left?, right?),
        (StatusCode::SEE_OTHER, StatusCode::CONFLICT)
            | (StatusCode::CONFLICT, StatusCode::SEE_OTHER)
    ));
    let restarted = app(true);
    assert_eq!(
        post(restarted.clone(), id, 4, old_approval, &csrf).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(restarted.clone(), id, 3, retry, &csrf).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(
            restarted.clone(),
            id,
            3,
            "lang=pl&revision=4&action=lift&reason=review",
            &csrf
        )
        .await?,
        StatusCode::CONFLICT
    );
    let approval = "lang=pl&revision=4&action=approve";
    assert_eq!(
        post(restarted.clone(), id, 3, approval, &csrf).await?,
        StatusCode::FORBIDDEN
    );
    let detail = get(restarted.clone(), review_url("pl", id), 4).await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(detail.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("name=\"action\" value=\"approve\""));
    assert!(html.contains("name=\"revision\" value=\"4\""));
    assert!(html.contains(&tr("pl", "sanctions-lift-window-expired")));
    assert!(html.contains(&tr("pl", "sanctions-lift-correction")));
    assert_eq!(
        post(restarted.clone(), id, 4, approval, &csrf).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(restarted, id, 4, approval, &csrf).await?,
        StatusCode::CONFLICT
    );

    let history: Vec<(i64, Uuid, OffsetDateTime, String)> = sqlx::query_as(
        "SELECT revision,requested_by,requested_at,reason FROM admin_sanction_expired_lifts WHERE review_id=$1"
    ).bind(id).fetch_all(pool).await?;
    assert_eq!(
        history,
        [(3, proposer.account, expired_at, "correction".into())]
    );
    let row: Review = sqlx::query_as("SELECT * FROM admin_sanction_reviews WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    assert_eq!(row.stage(), 4);
    assert_eq!(row.revision(), 5);
    assert_eq!(row.lift_approved_by, Some(reviewer.account));
    assert_eq!(row.lift_reason.as_deref(), Some("appeal"));
    let audits: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT (before->>'revision')::bigint,(after->>'revision')::bigint FROM audit_log
         WHERE target=$1 ORDER BY (after->>'revision')::bigint",
    )
    .bind(id.to_string())
    .fetch_all(pool)
    .await?;
    assert_eq!(audits, [(3, 4), (4, 5)]);
    Ok(())
}
