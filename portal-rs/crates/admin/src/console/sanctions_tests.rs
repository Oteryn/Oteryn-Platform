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
        transition(stage, revision, action, requester, actor, eligible)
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
    with_review_db(None).await
}

#[tokio::test]
async fn postgres_console_retries_expired_apply_review() -> Result<(), Box<dyn std::error::Error>> {
    with_review_db(Some(Action::Approve)).await
}

#[tokio::test]
async fn postgres_console_retries_expired_lift_review() -> Result<(), Box<dyn std::error::Error>> {
    with_review_db(Some(Action::Lift)).await
}

async fn with_review_db(retry: Option<Action>) -> Result<(), Box<dyn std::error::Error>> {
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
    let result = exercise_review(&pool, retry).await;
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
    use sha2::{Digest, Sha256};
    let session_hash: [u8; 32] = Sha256::digest(review_bearer(seed).as_bytes()).into();
    let grant = format!("{:02x}", seed + 16).repeat(32);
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

fn review_bearer(seed: u8) -> String {
    format!("{seed:02x}").repeat(32)
}

async fn exercise_review(
    pool: &PgPool,
    retry: Option<Action>,
) -> Result<(), Box<dyn std::error::Error>> {
    if retry.is_some() {
        // Install the base schema first so the browser retry exercises existing rows.
        let previous = oteryn_db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 20261215001070)
            .map(|migration| migration.version)
            .max()
            .ok_or("missing base migration")?;
        oteryn_db::MIGRATOR.run_to(previous, pool).await?;
    } else {
        oteryn_db::migrate(pool).await?;
    }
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
    if let Some(action) = retry {
        grant(reviewer).await?;
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO admin_sanction_reviews
             (target_id,report_id,kind,reason,requested_by,created_at)
             VALUES($1,$2,'ban','conduct',$3,clock_timestamp()-interval '32 minutes') RETURNING id",
        )
        .bind(target)
        .bind(report)
        .bind(proposer.account)
        .fetch_one(pool)
        .await?;
        if action == Action::Lift {
            sqlx::query(
                "UPDATE admin_sanction_reviews SET
                 apply_approved_by=$2,apply_approved_at=created_at+interval '30 seconds',
                 lift_requested_by=$3,lift_requested_at=created_at+interval '1 minute',lift_reason='review'
                 WHERE id=$1",
            ).bind(id).bind(reviewer.account).bind(proposer.account).execute(pool).await?;
        }
        oteryn_db::migrate(pool).await?;
        return exercise_browser_retry(pool, id, target, report, action).await;
    }
    let apply = || Apply {
        _csrf: String::new(),
        lang: "en".into(),
        target,
        report,
        kind: Kind::Ban,
        reason: Reason::Conduct,
        expires: String::new(),
        retry: None,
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

async fn exercise_browser_retry(
    pool: &PgPool,
    id: Uuid,
    target: Uuid,
    report: Uuid,
    action: Action,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::console::access::{Flags, StoredMetadata, router};
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request},
    };
    use tower::ServiceExt;
    let make = |console| {
        let flags = Flags { console };
        let identity = crate::web::PortalIdentity::configured_from(pool.clone(), &|name| {
            (name == "OTERYN_MFA_KEY").then(|| "11".repeat(32))
        });
        router(
            pool.clone(),
            flags,
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            identity.clone(),
            identity.clone(),
            StoredMetadata::new(pool.clone(), flags, identity, Default::default()),
        )
    };
    let app = make(true);
    let csrf = "a".repeat(64);
    let browser = async |app: &Router,
                         seed,
                         path: &str,
                         form: Option<&str>,
                         csrf: &str|
           -> Result<Response, Box<dyn std::error::Error>> {
        let request = Request::builder()
            .method(if form.is_some() {
                Method::POST
            } else {
                Method::GET
            })
            .uri(path)
            .header("host", "staff.test")
            .header(
                "cookie",
                format!("__Host-oteryn_session={}", review_bearer(seed)),
            )
            .header("origin", "https://staff.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form.map_or_else(Body::empty, |form| {
                Body::from(format!("_csrf={csrf}&{form}"))
            }))?;
        Ok(app.clone().oneshot(request).await?)
    };
    let details =
        async |app: &Router, id, lang: &str| -> Result<String, Box<dyn std::error::Error>> {
            let response = browser(app, 1, &review_url(lang, id), None, &csrf).await?;
            assert_eq!(response.status(), StatusCode::OK);
            Ok(String::from_utf8(
                to_bytes(response.into_body(), 131_072).await?.to_vec(),
            )?)
        };
    let row_path = format!("{PATH}/{id}");
    let original_revision = if action == Action::Approve { 1 } else { 3 };
    let approval = format!("lang=en&action=approve&revision={original_revision}");
    assert_eq!(
        browser(&make(false), 2, &row_path, Some(&approval), &csrf)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        browser(&app, 2, &row_path, Some(&approval), &csrf)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    for lang in ["en", "pl"] {
        let html = details(&app, id, lang).await?;
        assert!(html.contains(&format!("<html lang=\"{lang}\">")));
        assert!(!html.contains("value=\"approve\""));
        let field = if action == Action::Approve {
            "name=\"retry\""
        } else {
            "value=\"lift\""
        };
        assert!(html.contains(field), "missing retry for {lang}");
    }
    staff(pool, 3).await?;
    let (post_path, form) = if action == Action::Approve {
        (
            PATH,
            format!(
                "lang=pl&target={target}&report={report}&kind=ban&reason=conduct&expires=&retry={id}"
            ),
        )
    } else {
        (
            row_path.as_str(),
            "lang=pl&action=lift&revision=3&reason=correction".to_owned(),
        )
    };
    assert_eq!(
        browser(&app, 3, post_path, Some(&form), &csrf)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        browser(&app, 1, post_path, Some(&form), "wrong")
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let bad_form = if action == Action::Approve {
        form.replace("expires=", "expires=bad")
    } else {
        form.replace("revision=3", "revision=0")
    };
    assert_eq!(
        browser(&app, 1, post_path, Some(&bad_form), &csrf)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let session_hash = oteryn_identity::mfa::digest(&review_bearer(1));
    sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '9 minutes' WHERE id_hash=$1")
        .bind(&session_hash).execute(pool).await?;
    assert_eq!(
        browser(&app, 1, post_path, Some(&form), &csrf)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '14 minutes' WHERE id_hash=$1")
        .bind(&session_hash).execute(pool).await?;
    // An audit outage must leave the old attempt eligible for a fresh retry.
    sqlx::raw_sql(
        "CREATE FUNCTION reject_review_audit() RETURNS trigger LANGUAGE plpgsql AS
         'BEGIN RAISE EXCEPTION ''audit unavailable''; END';
         CREATE TRIGGER reject_review_audit BEFORE INSERT ON audit_log
           FOR EACH ROW EXECUTE FUNCTION reject_review_audit();",
    )
    .execute(pool)
    .await?;
    assert_eq!(
        browser(&app, 1, post_path, Some(&form), &csrf)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    sqlx::raw_sql("DROP TRIGGER reject_review_audit ON audit_log")
        .execute(pool)
        .await?;
    let (first, second) = tokio::join!(
        browser(&app, 1, post_path, Some(&form), &csrf),
        browser(&app, 2, post_path, Some(&form), &csrf),
    );
    let (first, second) = (first?, second?);
    let (success, requester, reviewer, refused) = if first.status() == StatusCode::SEE_OTHER {
        (first, 1, 2, second)
    } else {
        (second, 2, 1, first)
    };
    assert_eq!(success.status(), StatusCode::SEE_OTHER);
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let reload = make(true);
    assert_eq!(
        browser(&reload, requester, post_path, Some(&form), &csrf)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        browser(&reload, reviewer, &row_path, Some(&approval), &csrf)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    let (current, revision) = if action == Action::Approve {
        let location = success
            .headers()
            .get(header::LOCATION)
            .ok_or("missing redirect")?
            .to_str()?;
        let (_, current) = location.split_once("&id=").ok_or("missing new review ID")?;
        let current: Uuid = current.parse()?;
        assert_ne!(id, current);
        let history: Vec<(i64, bool, bool)> = sqlx::query_as(
            "SELECT apply_attempt,superseded_at IS NOT NULL,apply_approved_at IS NOT NULL
             FROM admin_sanction_reviews WHERE target_id=$1 ORDER BY apply_attempt",
        )
        .bind(target)
        .fetch_all(pool)
        .await?;
        assert_eq!(history, [(1, true, false), (2, false, false)]);
        assert!(!details(&reload, id, "pl").await?.contains("name=\"retry\""));
        let list = browser(&reload, 1, &format!("{PATH}?lang=en"), None, &csrf).await?;
        let list = to_bytes(list.into_body(), 131_072).await?;
        let list = std::str::from_utf8(&list)?;
        assert!(list.contains(&id.to_string()) && list.contains(&current.to_string()));
        (current, 1)
    } else {
        let archived: (i64, String) = sqlx::query_as(
            "SELECT attempt,reason FROM admin_sanction_lift_history WHERE review_id=$1",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        assert_eq!(archived, (1, "review".to_owned()));
        assert!(
            details(&reload, id, "en")
                .await?
                .contains("Lift review expired")
        );
        assert!(
            details(&reload, id, "pl")
                .await?
                .contains("Weryfikacja zniesienia kary wygasła")
        );
        (id, 4)
    };
    let current_path = format!("{PATH}/{current}");
    let approve = format!("lang=en&action=approve&revision={revision}");
    assert_eq!(
        browser(&reload, requester, &current_path, Some(&approve), &csrf)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        browser(&reload, reviewer, &current_path, Some(&approve), &csrf)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let row: Review = sqlx::query_as("SELECT * FROM admin_sanction_reviews WHERE id=$1")
        .bind(current)
        .fetch_one(pool)
        .await?;
    assert_eq!(row.revision(), revision + 1);
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT after->>'revision' FROM audit_log WHERE target=$1 ORDER BY after->>'revision'",
    )
    .bind(current.to_string())
    .fetch_all(pool)
    .await?;
    assert_eq!(audited, [revision.to_string(), (revision + 1).to_string()]);
    let effects: i64 = sqlx::query_scalar("SELECT (SELECT count(*) FROM support_enforcement_commands) + (SELECT count(*) FROM admin_control_requests)")
        .fetch_one(pool).await?;
    assert_eq!(effects, 0);
    Ok(())
}
