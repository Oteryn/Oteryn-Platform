use super::*;
use crate::{
    support::{self, Area, Record},
    web::{self as admin_web, PortalIdentity, PortalNavigation},
};
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    middleware, routing,
};
use oteryn_web::session::{BrowserSession, SessionLayer};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use std::sync::Arc;
use tower::ServiceExt;

#[test]
fn character_cases_are_reachable_from_the_staff_panel() {
    assert!(include_str!("../../../templates/admin/roles.html").contains("/admin/character-cases"));
}

fn submission(operation: Operation) -> Submission {
    let create = matches!(operation, Operation::Create);
    Submission {
        _csrf: String::new(),
        id: Uuid::now_v7(),
        ticket: Uuid::now_v7(),
        world: Uuid::now_v7(),
        reviewer: Uuid::now_v7(),
        operation,
        evidence: "Ticket message reference".into(),
        character: operation.has_character().then(Uuid::now_v7),
        expected_revision: operation.has_character().then_some(42),
        name: operation.has_name().then(|| "Aria Stone".into()),
        sex: create.then(|| "Female".into()),
        vocation: create.then(|| "Paladin".into()),
        schedule: matches!(operation, Operation::Restore).then(Uuid::now_v7),
        destination: matches!(operation, Operation::Repair).then(Uuid::now_v7),
    }
}

#[test]
fn the_five_profiles_require_their_exact_fields() {
    for operation in Operation::ALL {
        assert!(submission(operation).validate().is_ok());
    }
    let mut restore = submission(Operation::Restore);
    restore.schedule = None;
    assert!(matches!(restore.validate(), Err(Error::Invalid)));
    let mut repair = submission(Operation::Repair);
    repair.expected_revision = Some(0);
    assert!(matches!(repair.validate(), Err(Error::Invalid)));
    let mut rename = submission(Operation::Rename);
    rename.destination = Some(Uuid::now_v7());
    assert!(matches!(rename.validate(), Err(Error::Invalid)));
    let mut create = submission(Operation::Create);
    create.vocation = Some("paladin".into());
    assert!(matches!(create.validate(), Err(Error::Invalid)));
    let mut create = submission(Operation::Create);
    create.name = Some(" gm ".into());
    assert!(matches!(create.validate(), Err(Error::Invalid)));
    assert!(serde_json::from_value::<Operation>(json!("finalize")).is_err());
    assert!(bounded(&"a".repeat(161), 160).is_err());
}

#[test]
fn review_note_preserves_paragraphs_within_the_length_limit() -> Result<(), Error> {
    assert_eq!(
        review_note("Review summary\r\n\r\nSecond paragraph")?,
        "Review summary\n\nSecond paragraph"
    );
    for invalid in [" \r\n ", "Summary\0detail", &"a".repeat(501)] {
        assert!(matches!(review_note(invalid), Err(Error::Invalid)));
    }
    Ok(())
}

#[test]
fn case_translations_match() {
    let locales = [
        include_str!("../../../templates/admin/en.ftl"),
        include_str!("../../../templates/admin/pl.ftl"),
    ];
    let names = |source: &str| -> Vec<String> {
        source
            .lines()
            .filter(|line| line.starts_with("character-case-"))
            .filter_map(|line| line.split_once(" = ").map(|(key, _)| key.to_owned()))
            .collect()
    };
    let keys = names(locales[0]);
    assert!(!keys.is_empty());
    assert_eq!(keys, names(locales[1]));
    for lang in ["en", "pl"] {
        for key in &keys {
            assert!(!crate::web::text(lang, key).is_empty(), "{lang}: {key}");
        }
    }
}

async fn account(pool: &PgPool, role: Option<&str>) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
         VALUES ($1,$2,'case-test','active','en',now())",
    )
    .bind(id)
    .bind(format!("{id}@example.invalid"))
    .execute(pool)
    .await?;
    if let Some(role) = role {
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
        )
        .bind(id)
        .bind(role)
        .execute(pool)
        .await?;
    }
    Ok(id)
}

async fn context(pool: &PgPool, actor: Uuid) -> Result<CheckContext, sqlx::Error> {
    Ok(CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(crate::test_staff::proof(pool, actor).await?),
    })
}

fn decision(revision: i64, decision: Decision) -> Review {
    Review {
        _csrf: String::new(),
        revision,
        decision,
        note: "Reviewed against the support ticket".into(),
    }
}

async fn case_database() -> Result<(PgPool, PgPool, String), Box<dyn std::error::Error>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("staff_cases_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = format!("SET search_path TO {schema}");
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query(AssertSqlSafe(search_path))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    Ok((root, pool, schema))
}

#[tokio::test]
async fn postgres_character_case_scope_review_and_audit() -> Result<(), Box<dyn std::error::Error>>
{
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await? else {
        return Ok(());
    };
    let (root, pool, schema) = case_database().await?;
    let requester = account(&pool, Some("support")).await?;
    let reviewer = account(&pool, Some("support")).await?;
    let outsider = account(&pool, Some("support")).await?;
    let owner = account(&pool, None).await?;
    let destination = account(&pool, None).await?;
    sqlx::query(
        "WITH r AS (INSERT INTO roles(key) VALUES ('case_review') RETURNING id),
         p AS (INSERT INTO role_permissions(role_id,permission) SELECT id,$2 FROM r)
         INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM r",
    )
    .bind(reviewer)
    .bind(REVIEW.as_str())
    .execute(&pool)
    .await?;
    let ticket: Uuid = sqlx::query_scalar(
        "INSERT INTO tickets(account_id,request_key,category,subject)
         VALUES ($1,uuidv7(),'character','Ownership review') RETURNING id",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    let auth = Arc::new(Authorizer::new(
        pool.clone(),
        PortalIdentity::configured_from(pool.clone(), &|_| None),
    ));
    let mutation = MutationAuthorization::new(auth.clone());
    let author = context(&pool, requester).await?;
    let independent = context(&pool, reviewer).await?;
    let mut form = submission(Operation::Repair);
    form.ticket = ticket;
    form.reviewer = reviewer;
    form.destination = Some(destination);
    let id = form.id;
    assert_eq!(
        submit(&pool, &auth, &mutation, author, form.clone()).await?,
        id
    );
    assert_eq!(
        submit(&pool, &auth, &mutation, author, form.clone()).await?,
        id
    );
    form.expected_revision = Some(43);
    assert!(matches!(
        submit(&pool, &auth, &mutation, author, form.clone()).await,
        Err(Error::Conflict)
    ));
    assert_eq!(load(&pool, reviewer, id).await?.state(), "pending");
    assert!(matches!(
        load(&pool, outsider, id).await,
        Err(Error::Missing)
    ));
    assert!(matches!(
        decide(
            &pool,
            &auth,
            &mutation,
            author,
            id,
            decision(1, Decision::Accept)
        )
        .await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        decide(
            &pool,
            &auth,
            &mutation,
            independent,
            id,
            decision(2, Decision::Accept)
        )
        .await,
        Err(Error::Conflict)
    ));
    decide(
        &pool,
        &auth,
        &mutation,
        independent,
        id,
        decision(1, Decision::Return),
    )
    .await?;
    let returned = load(&pool, requester, id).await?;
    assert_eq!(returned.state(), "return");
    assert_eq!(returned.revision, 2);
    assert!(matches!(
        decide(
            &pool,
            &auth,
            &mutation,
            independent,
            id,
            decision(1, Decision::Accept)
        )
        .await,
        Err(Error::Conflict)
    ));

    form.id = Uuid::now_v7();
    let replacement = submit(&pool, &auth, &mutation, author, form).await?;
    decide(
        &pool,
        &auth,
        &mutation,
        independent,
        replacement,
        decision(1, Decision::Accept),
    )
    .await?;
    assert_eq!(load(&pool, requester, replacement).await?.state(), "accept");
    let actions: Vec<String> =
        sqlx::query_scalar("SELECT action FROM audit_log WHERE target=$1 ORDER BY id")
            .bind(id.to_string())
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        actions,
        [
            "staff.character_case.submitted",
            "staff.character_case.reviewed"
        ]
    );

    sqlx::query(
        "UPDATE tickets SET status='closed', closed_at=now()-interval '181 days' WHERE id=$1",
    )
    .bind(ticket)
    .execute(&pool)
    .await?;
    let deleted = sqlx::query(
        "DELETE FROM tickets WHERE id=$1 AND status IN ('resolved','closed')
         AND closed_at < now()-interval '180 days'",
    )
    .bind(ticket)
    .execute(&pool)
    .await?;
    assert_eq!(deleted.rows_affected(), 1);
    assert!(matches!(
        load(&pool, requester, id).await,
        Err(Error::Missing)
    ));
    assert!(matches!(
        load(&pool, reviewer, replacement).await,
        Err(Error::Missing)
    ));

    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
         SELECT 'staff-character-case-write', sha256(uuid_send($1)), window_start, $2
         FROM generate_series(date_trunc('minute',statement_timestamp()),
           date_trunc('minute',statement_timestamp()) + interval '1 minute', interval '1 minute') AS window_start",
    )
    .bind(requester)
    .bind(web::WRITES_PER_MINUTE)
    .execute(&pool)
    .await?;
    assert!(matches!(
        web::charge_write(&pool, requester).await,
        Err(Error::Limited(1..=60))
    ));
    web::charge_write(&pool, reviewer).await?;

    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

#[derive(Clone)]
struct ReadOnlyTicket(Record);

impl support::Backend for ReadOnlyTicket {
    async fn list(&self, area: Area, page: u32) -> Result<Vec<Record>, support::Error> {
        Ok(if area == Area::Tickets && page == 1 {
            vec![self.0.clone()]
        } else {
            Vec::new()
        })
    }

    async fn load(&self, area: Area, id: Uuid, _: Option<Uuid>) -> Result<Record, support::Error> {
        (area == Area::Tickets && id == self.0.id)
            .then(|| self.0.clone())
            .ok_or(support::Error::NotFound)
    }

    async fn apply(
        &self,
        _: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        _: CheckContext,
        _: Uuid,
        _: i64,
        _: &support::Command,
    ) -> Result<(serde_json::Value, serde_json::Value), support::Error> {
        Err(support::Error::Denied)
    }
}

#[tokio::test]
async fn postgres_character_case_ticket_link_matches_staff_route()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await? else {
        return Ok(());
    };
    let (root, pool, schema) = case_database().await?;
    let requester = account(&pool, Some("support")).await?;
    let reviewer = account(&pool, Some("support")).await?;
    let owner = account(&pool, None).await?;
    sqlx::query(
        "WITH r AS (INSERT INTO roles(key) VALUES ('review_only') RETURNING id),
         p AS (INSERT INTO role_permissions(role_id,permission)
               SELECT id,unnest($2::text[]) FROM r)
         INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM r",
    )
    .bind(reviewer)
    .bind([Permission::Access.as_str(), REVIEW.as_str()])
    .execute(&pool)
    .await?;
    let (ticket, title, status, version) = sqlx::query_as(
        "INSERT INTO tickets(account_id,request_key,category,subject)
         VALUES ($1,uuidv7(),'character','Character support fixture')
         RETURNING id,subject,status,lock_version",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    let mut form = submission(Operation::Create);
    form.ticket = ticket;
    form.reviewer = reviewer;
    let identity = PortalIdentity::configured_from(pool.clone(), &|_| None);
    let auth = Arc::new(Authorizer::new(pool.clone(), identity));
    let mutation = MutationAuthorization::new(auth.clone());
    let author = context(&pool, requester).await?;
    let case = submit(&pool, &auth, &mutation, author, form).await?;
    let case_path = format!("/admin/character-cases?id={case}");
    let ticket_path = format!("/admin/support/tickets/{ticket}");
    let anchor = format!("<a href=\"{ticket_path}\">{ticket}</a>");
    let backend = ReadOnlyTicket(Record {
        id: ticket,
        version,
        title,
        status,
        appeal_status: None,
        messages: Vec::new(),
        next_message: None,
        forum_post: None,
        enforcement: None,
    });
    let fixture_pool = pool.clone();
    let cookie_response = Router::new()
        .route(
            "/fixture",
            routing::get(
                move |Extension(session): Extension<BrowserSession>| async move {
                    match crate::test_staff_authenticate(&fixture_pool, &session, reviewer).await {
                        Ok(()) => StatusCode::OK,
                        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
                    }
                },
            ),
        )
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            oteryn_web::session::middleware,
        ))
        .oneshot(Request::get("/fixture").body(Body::empty())?)
        .await?;
    assert_eq!(cookie_response.status(), StatusCode::OK);
    let cookie = cookie_response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("missing fixture cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("invalid fixture cookie")?;

    let app = |tickets_enabled: bool| -> Result<Router, Box<dyn std::error::Error>> {
        let lookup = |key: &str| match key {
            "OTERYN_ADMIN_PANEL" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("19".repeat(32)),
            "OTERYN_SUPPORT_TICKETS" => Some(tickets_enabled.to_string()),
            _ => None,
        };
        let identity = PortalIdentity::configured_from(pool.clone(), &lookup);
        Ok(admin_web::router(
            pool.clone(),
            admin_web::config_from(&lookup)?,
            identity.clone(),
            identity,
        )
        .layer(Extension(PortalNavigation::configured_from(&lookup)))
        .merge(support::web::configured_router_from(
            pool.clone(),
            backend.clone(),
            &lookup,
        )?))
    };
    let request = |path: &str, lang: &str| {
        Request::get(path)
            .header(header::HOST, "staff.test")
            .header(header::ACCEPT_LANGUAGE, lang)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
    };
    for enabled in [false, true] {
        let app = app(enabled)?;
        for (lang, label) in [
            ("pl", "Identyfikator zgłoszenia dotyczącego postaci"),
            ("en", "Character support ticket ID"),
        ] {
            let panel = app.clone().oneshot(request("/admin", lang)?).await?;
            assert_eq!(panel.status(), StatusCode::OK);
            let panel = String::from_utf8(to_bytes(panel.into_body(), 100_000).await?.to_vec())?;
            assert!(panel.contains("href=\"/admin/character-cases\""));
            assert_eq!(panel.contains("href=\"/admin/support/tickets\""), enabled);

            let tickets = app
                .clone()
                .oneshot(request("/admin/support/tickets", lang)?)
                .await?;
            if enabled {
                assert_eq!(tickets.status(), StatusCode::OK);
                let tickets =
                    String::from_utf8(to_bytes(tickets.into_body(), 100_000).await?.to_vec())?;
                assert!(tickets.contains(&format!("href=\"{ticket_path}\"")));
            } else {
                assert_eq!(tickets.status(), StatusCode::NOT_FOUND);
            }

            let queue = app
                .clone()
                .oneshot(request("/admin/character-cases", lang)?)
                .await?;
            assert_eq!(queue.status(), StatusCode::OK);
            let queue = String::from_utf8(to_bytes(queue.into_body(), 100_000).await?.to_vec())?;
            assert!(queue.contains(&format!("href=\"{case_path}\"")));
            let detail = app.clone().oneshot(request(&case_path, lang)?).await?;
            assert_eq!(detail.status(), StatusCode::OK);
            let detail = String::from_utf8(to_bytes(detail.into_body(), 100_000).await?.to_vec())?;
            assert!(detail.contains(&format!("<html lang=\"{lang}\">")));
            assert!(detail.contains(&format!("/admin/character-cases/review?id={case}")));
            if enabled {
                assert!(detail.contains(&format!("<dt>{label}</dt><dd>{anchor}</dd>")));
            } else {
                assert!(
                    !detail.contains(&ticket_path),
                    "{lang}: disabled ticket is linked"
                );
                assert!(detail.contains(&format!("<dt>{label}</dt><dd>{ticket}</dd>")));
            }
            let target = app.clone().oneshot(request(&ticket_path, lang)?).await?;
            if enabled {
                assert_eq!(target.status(), StatusCode::OK);
                let target =
                    String::from_utf8(to_bytes(target.into_body(), 100_000).await?.to_vec())?;
                assert!(target.contains(&backend.0.title));
                assert!(
                    target.contains(&format!("href=\"/admin/character-cases?ticket={ticket}\""))
                );
            } else {
                assert_eq!(target.status(), StatusCode::NOT_FOUND);
            }
        }
        assert_eq!(
            app.oneshot(request("/admin/character-cases?id=invalid", "en")?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
    }

    // Keep case review and panel access while removing the shared ticket permission.
    sqlx::query(
        "DELETE FROM account_roles WHERE account_id=$1
         AND role_id=(SELECT id FROM roles WHERE key='support')",
    )
    .bind(reviewer)
    .execute(&pool)
    .await?;
    let app = app(true)?;
    for path in [&case_path, &ticket_path] {
        assert_eq!(
            app.clone().oneshot(request(path, "en")?).await?.status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(load(&pool, reviewer, case).await?.ticket_id, ticket);

    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}
