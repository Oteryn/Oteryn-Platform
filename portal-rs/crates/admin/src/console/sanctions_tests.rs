use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, request::Builder},
};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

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
    with_review_schema(async |pool| exercise_review(pool).await).await
}

async fn with_review_schema(run: impl AsyncFnOnce(&PgPool) -> TestResult) -> TestResult {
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
    let result = run(&pool).await;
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
    let session_hash = [seed; 32];
    let grant = format!("grant-{seed}");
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

const STAFF_HOST: &str = "staff.example.test";
const CONFIRM: &str = "/admin/console/sanctions/confirm";
const PASSWORD: &str = "staff review test password";

fn browser(pool: &PgPool, console: bool) -> Router {
    let identity = crate::web::PortalIdentity::configured_from(pool.clone(), &|key| {
        (key == "OTERYN_MFA_KEY").then(|| "07".repeat(32))
    });
    let flags = super::super::access::Flags { console };
    super::super::access::router(
        pool.clone(),
        flags,
        crate::web::PanelConfig {
            admin_panel: true,
            host: STAFF_HOST.to_owned(),
        },
        identity.clone(),
        identity.clone(),
        super::super::access::StoredMetadata::new(
            pool.clone(),
            flags,
            identity,
            crate::control::Config { enabled: false },
        ),
    )
}

async fn browser_staff(pool: &PgPool, role: &str) -> TestResult<(Uuid, String)> {
    let actor = account(pool).await?;
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(actor)
        .bind(oteryn_identity::password::hash(PASSWORD)?)
        .execute(pool)
        .await?;
    let grant = sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
    )
    .bind(actor)
    .bind(role)
    .execute(pool)
    .await?;
    assert_eq!(grant.rows_affected(), 1);
    let proof = crate::test_staff::proof(pool, actor).await?;
    let bearer = format!("{:x}", Sha256::digest(actor.as_bytes()));
    let bearer_hash: [u8; 32] = Sha256::digest(bearer.as_bytes()).into();
    sqlx::query("UPDATE web_sessions SET id_hash=$2 WHERE id_hash=$1")
        .bind(proof.session_hash.as_slice())
        .bind(bearer_hash.as_slice())
        .execute(pool)
        .await?;
    Ok((
        actor,
        format!("{}={bearer}", oteryn_web::session::COOKIE_NAME),
    ))
}

fn request(path: &str, cookie: &str, host: &str) -> Builder {
    Request::builder()
        .uri(path)
        .header(header::HOST, host)
        .header(header::COOKIE, cookie)
        .header(header::ACCEPT, "text/html")
        .extension(ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            1234,
        ))))
}

fn post(path: &str, cookie: &str, origin: &str, form: String) -> TestResult<Request<Body>> {
    Ok(request(path, cookie, STAFF_HOST)
        .method("POST")
        .header(header::ORIGIN, origin)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))?)
}

async fn send(app: &Router, request: Request<Body>) -> TestResult<Response> {
    Ok(app.clone().oneshot(request).await?)
}

async fn browser_get(app: &Router, path: &str, cookie: &str, host: &str) -> TestResult<Response> {
    send(app, request(path, cookie, host).body(Body::empty())?).await
}

async fn html(response: Response) -> TestResult<String> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 128 * 1024).await?.to_vec(),
    )?)
}

async fn page_html(app: &Router, path: &str, cookie: &str) -> TestResult<String> {
    let response = browser_get(app, path, cookie, STAFF_HOST).await?;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    html(response).await
}

fn returned_cookie<'a>(response: &'a Response, path: &str) -> TestResult<&'a str> {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], path);
    Ok(response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing cookie")?)
}

fn csrf(html: &str) -> TestResult<&str> {
    Ok(html
        .split_once("name=\"_csrf\" value=\"")
        .and_then(|(_, value)| value.split_once('"'))
        .ok_or("missing CSRF token")?
        .0)
}

fn confirmation_form(csrf: &str, password: &str) -> TestResult<String> {
    Ok(serde_urlencoded::to_string([
        ("_csrf", csrf),
        ("current_password", password),
    ])?)
}

#[tokio::test]
async fn postgres_staff_sanction_confirmation_returns_to_list_and_detail() -> TestResult {
    with_review_schema(exercise_browser_confirmation).await
}

async fn exercise_browser_confirmation(pool: &PgPool) -> TestResult {
    oteryn_db::migrate(pool).await?;
    let app = browser(pool, true);
    let (actor, cookie) = browser_staff(pool, "game_master_senior").await?;
    let (reviewer, reviewer_cookie) = browser_staff(pool, "game_master_senior").await?;
    let subject = account(pool).await?;
    let target: Uuid = sqlx::query_scalar(
        "WITH w AS (INSERT INTO world_status(id,name) VALUES(uuidv7(),'Review world') RETURNING id)
         INSERT INTO admin_sanction_review_targets(world_id,account_id,character_id)
         SELECT id,$1,uuidv7() FROM w RETURNING admin_sanction_review_targets.id",
    )
    .bind(subject)
    .fetch_one(pool)
    .await?;
    for staff in [actor, reviewer] {
        sqlx::query("INSERT INTO admin_sanction_review_grants(staff_id,target_id) VALUES($1,$2)")
            .bind(staff)
            .bind(target)
            .execute(pool)
            .await?;
    }
    let report: Uuid = sqlx::query_scalar(
        "INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
         VALUES($1,uuidv7(),'player','conduct',($1::uuid)::text) RETURNING id",
    ).bind(subject).fetch_one(pool).await?;

    let staff_origin = format!("https://{STAFF_HOST}");
    let form_request = |path: &str, cookie: &str, data| post(path, cookie, &staff_origin, data);
    let disabled = browser(pool, false);
    assert_eq!(
        browser_get(&disabled, PATH, &cookie, STAFF_HOST)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let form = form_request(CONFIRM, &cookie, confirmation_form("invalid", PASSWORD)?)?;
    assert_eq!(send(&disabled, form).await?.status(), StatusCode::NOT_FOUND);
    let navigation = "/admin/console/players?lang=pl";
    let response = browser_get(&disabled, navigation, &cookie, STAFF_HOST).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!html(response).await?.contains(PATH));
    assert!(page_html(&app, navigation, &cookie).await?.contains(PATH));

    let list = format!("{PATH}?lang=pl");
    let start = format!("{CONFIRM}?lang=pl");
    let page = page_html(&app, &list, &cookie).await?;
    assert!(page.contains(&format!("action=\"{start}\"")));
    assert!(!page.contains("id=\"review-target\""));
    let old_csrf = csrf(&page)?;
    let confirm_list = || form_request(&start, &cookie, confirmation_form(old_csrf, PASSWORD)?);
    let proposal = |token: &str| {
        format!(
            "_csrf={token}&lang=pl&target={target}&report={report}&kind=ban&reason=conduct&expires="
        )
    };
    let unconfirmed = form_request(PATH, &cookie, proposal(old_csrf))?;
    assert_eq!(
        send(&app, unconfirmed).await?.status(),
        StatusCode::FORBIDDEN
    );

    let wrong_origin = post(
        &start,
        &cookie,
        "https://public.example.test",
        confirmation_form(old_csrf, PASSWORD)?,
    )?;
    let wrong_token = form_request(&start, &cookie, confirmation_form("invalid", PASSWORD)?)?;
    let wrong_query = form_request(
        &format!("{start}&next=https%3A%2F%2Foutside.test"),
        &cookie,
        confirmation_form(old_csrf, PASSWORD)?,
    )?;
    let wrong_password = form_request(
        &start,
        &cookie,
        confirmation_form(old_csrf, "wrong password")?,
    )?;
    for (form, expected) in [
        (wrong_origin, StatusCode::FORBIDDEN),
        (wrong_token, StatusCode::FORBIDDEN),
        (wrong_query, StatusCode::BAD_REQUEST),
        (wrong_password, StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let response = send(&app, form).await?;
        assert_eq!(response.status(), expected);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
    }
    let events = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM credential_security_events WHERE kind='sudo_confirmed'",
        )
        .fetch_one(pool)
    };
    assert_eq!(events().await?, 0);

    let (viewer, viewer_cookie) = browser_staff(pool, "game_viewer").await?;
    assert!(
        !page_html(&app, &list, &viewer_cookie)
            .await?
            .contains(CONFIRM)
    );
    let viewer_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(viewer)
            .fetch_one(pool)
            .await?;
    let forbidden = form_request(
        &start,
        &viewer_cookie,
        confirmation_form(&viewer_csrf, PASSWORD)?,
    )?;
    assert_eq!(send(&app, forbidden).await?.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        browser_get(&app, &list, &cookie, "public.example.test")
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(events().await?, 0);

    // Fail rotation after recording the event to prove both writes roll back together.
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_test_rotation() RETURNS trigger LANGUAGE plpgsql AS $$
                   BEGIN RAISE EXCEPTION 'test rotation failure'; END $$;
                   CREATE TRIGGER refuse_test_rotation BEFORE UPDATE OF id_hash ON web_sessions
                   FOR EACH ROW EXECUTE FUNCTION refuse_test_rotation()",
    )
    .execute(pool)
    .await?;
    let response = send(&app, confirm_list()?).await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    assert_eq!(events().await?, 0);
    sqlx::raw_sql(
        "DROP TRIGGER refuse_test_rotation ON web_sessions; DROP FUNCTION refuse_test_rotation()",
    )
    .execute(pool)
    .await?;

    let response = send(&app, confirm_list()?).await?;
    let actor_cookie = returned_cookie(&response, &list)?;
    assert_ne!(actor_cookie, cookie);
    assert_eq!(
        send(&app, confirm_list()?).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(events().await?, 1);
    let restarted = browser(pool, true);
    let page = page_html(&restarted, &list, actor_cookie).await?;
    assert!(page.contains("id=\"review-target\""));
    assert!(!page.contains(&start));
    let new_csrf = csrf(&page)?;
    assert_ne!(new_csrf, old_csrf);
    let response = send(
        &restarted,
        form_request(PATH, actor_cookie, proposal(new_csrf))?,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let review: Uuid =
        sqlx::query_scalar("SELECT id FROM admin_sanction_reviews WHERE requested_by=$1")
            .bind(actor)
            .fetch_one(pool)
            .await?;

    let detail = review_url("en", review);
    let confirm_detail = format!("{CONFIRM}?lang=en&id={review}");
    let page = page_html(&app, &detail, &reviewer_cookie).await?;
    assert!(page.contains(&confirm_detail.replace('&', "&#38;")));
    assert!(!page.contains("value=\"approve\""));
    let confirmation = |cookie: &str, page: &str, password: &str| {
        form_request(
            &confirm_detail,
            cookie,
            confirmation_form(csrf(page)?, password)?,
        )
    };
    let response = send(&app, confirmation(&reviewer_cookie, &page, PASSWORD)?).await?;
    let reviewer_cookie = returned_cookie(&response, &detail)?;
    let page = page_html(&app, &detail, reviewer_cookie).await?;
    assert!(page.contains("value=\"approve\""));
    let advance = format!("{PATH}/{review}");
    let action = |cookie: &str, token: &str, revision: u8, action: &str| {
        form_request(
            &advance,
            cookie,
            format!("_csrf={token}&lang=en&revision={revision}&action={action}"),
        )
    };
    sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '10 minutes' WHERE account_id=$1")
        .bind(reviewer).execute(pool).await?;
    let expired = action(reviewer_cookie, csrf(&page)?, 1, "approve")?;
    assert_eq!(send(&app, expired).await?.status(), StatusCode::FORBIDDEN);
    let page = page_html(&app, &detail, reviewer_cookie).await?;
    let confirm = || confirmation(reviewer_cookie, &page, PASSWORD);
    let (left, right) = tokio::join!(send(&app, confirm()?), send(&app, confirm()?));
    let (left, right) = (left?, right?);
    let (response, refused) = if left.status() == StatusCode::SEE_OTHER {
        (left, right)
    } else {
        (right, left)
    };
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let reviewer_cookie = returned_cookie(&response, &detail)?;
    let page = page_html(&app, &detail, reviewer_cookie).await?;
    let approve = || action(reviewer_cookie, csrf(&page)?, 1, "approve");
    assert_eq!(
        send(&app, approve()?).await?.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(send(&app, approve()?).await?.status(), StatusCode::CONFLICT);

    let page = page_html(&app, &detail, actor_cookie).await?;
    assert!(page.contains("value=\"lift\""));
    let lift = action(actor_cookie, csrf(&page)?, 2, "lift&reason=review")?;
    assert_eq!(send(&app, lift).await?.status(), StatusCode::SEE_OTHER);
    let page = page_html(&app, &detail, reviewer_cookie).await?;
    assert!(page.contains("value=\"approve\""));
    let approve_lift = action(reviewer_cookie, csrf(&page)?, 3, "approve")?;
    assert_eq!(
        send(&app, approve_lift).await?.status(),
        StatusCode::SEE_OTHER
    );

    let row: Review = sqlx::query_as("SELECT * FROM admin_sanction_reviews WHERE id=$1")
        .bind(review)
        .fetch_one(pool)
        .await?;
    assert_eq!(row.apply_approved_by, Some(reviewer));
    assert_eq!(row.lift_approved_by, Some(reviewer));
    let revisions: Vec<String> = sqlx::query_scalar(
        "SELECT after->>'revision' FROM audit_log WHERE target=$1 ORDER BY after->>'revision'",
    )
    .bind(review.to_string())
    .fetch_all(pool)
    .await?;
    assert_eq!(revisions, ["1", "2", "3", "4"]);
    assert_eq!(events().await?, 3);

    for _ in 0..=10 {
        let response = send(&app, confirmation(reviewer_cookie, &page, "")?).await?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            assert!(response.headers().contains_key(header::RETRY_AFTER));
            assert_eq!(events().await?, 3);
            return Ok(());
        }
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    Err("expected the security mutation rate limit".into())
}
