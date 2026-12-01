use super::*;
use axum::{body::Body, http::Request};
use tower::ServiceExt;
#[derive(Clone)]
struct Active;
impl AccountStateReader for Active {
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

    async fn state(
        &self,
        _: Uuid,
    ) -> Result<crate::rbac::AccountState, crate::rbac::AccountStateUnavailable> {
        Ok(crate::rbac::AccountState::Active)
    }
}
#[derive(Clone)]
struct Queue(Option<Record>);
impl Backend for Queue {
    async fn list(&self, area: Area, page: u32) -> Result<Vec<Record>, Error> {
        Ok(queue_records(area, if page == 10000 { 30 } else { 0 }))
    }

    async fn list_filtered(
        &self,
        area: Area,
        page: u32,
        filter: &TicketFilter,
    ) -> Result<Vec<Record>, Error> {
        if filter.is_empty() {
            return self.list(area, page).await;
        }
        assert_eq!(area, Area::Tickets);
        assert_eq!(filter.status, "open");
        assert_eq!(filter.category, "character");
        Ok(queue_records(
            area,
            match page {
                1 => 30,
                2 => 1,
                _ => 0,
            },
        ))
    }

    async fn load(&self, area: Area, id: Uuid, _: Option<Uuid>) -> Result<Record, Error> {
        self.0
            .as_ref()
            .filter(|record| area == Area::Enforcement && record.id == id)
            .cloned()
            .ok_or(Error::NotFound)
    }
    async fn apply(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        _: crate::rbac::CheckContext,
        id: Uuid,
        version: i64,
        command: &Command,
    ) -> Result<(serde_json::Value, serde_json::Value), Error> {
        let Command::Appeal {
            appeal_status,
            appeal_outcome,
        } = command
        else {
            return Err(Error::Unavailable);
        };
        let record = self.load(Area::Enforcement, id, None).await?;
        let current = record.appeal_status.as_deref().ok_or(Error::Conflict)?;
        if version != record.version {
            return Err(Error::Conflict);
        }
        command.transition(current)?;
        let updated = sqlx::query(
            "UPDATE support_appeal_workflows SET status=$2,outcome=NULLIF($3,''),version=version+1
             WHERE sanction_id=$1 AND status=$4",
        )
        .bind(id)
        .bind(appeal_status)
        .bind(appeal_outcome)
        .bind(current)
        .execute(&mut **tx)
        .await
        .map_err(|_| Error::Unavailable)?;
        if updated.rows_affected() != 1 {
            return Err(Error::Conflict);
        }
        Ok((
            serde_json::json!({"appeal_status": current}),
            serde_json::json!({"appeal_status": appeal_status}),
        ))
    }
}
fn queue_records(area: Area, count: usize) -> Vec<Record> {
    (0..count)
        .map(|_| Record {
            id: Uuid::now_v7(),
            version: 1,
            title: "Queue record".into(),
            status: match area {
                Area::Tickets => "open",
                Area::Reports => "submitted",
                Area::Enforcement => "active",
            }
            .into(),
            appeal_status: None,
            messages: vec![],
            next_message: None,
            forum_post: None,
            enforcement: None,
        })
        .collect()
}

const FILTERED_TICKETS: &str = "/admin/support/tickets?status=open&category=character";

fn staff_get(path: &str) -> Result<Request<Body>, axum::http::Error> {
    Request::get(path)
        .header("host", "staff.test")
        .header("accept-language", "en")
        .body(Body::empty())
}

#[tokio::test]
async fn ticket_queue_renders_filters_and_preserves_them_on_every_page()
-> Result<(), Box<dyn std::error::Error>> {
    let pool = PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")?;
    let state = Arc::new(Panel {
        pool: pool.clone(),
        auth: Authorizer::new(pool, Active),
        backend: Queue(None),
        game_enforcement: false,
    });
    let app = area_routes(Area::Tickets, state, false);
    let mut html_pages = Vec::new();
    for (path, count) in [
        ("/admin/support/tickets".to_owned(), 0),
        (FILTERED_TICKETS.to_owned(), 30),
        (format!("{FILTERED_TICKETS}&page=2"), 1),
    ] {
        let response = app.clone().oneshot(staff_get(&path)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 100_000).await?;
        let html = std::str::from_utf8(&bytes)?;
        assert!(html.contains(r#"<form method="get" action="/admin/support/tickets">"#));
        assert!(html.contains(r#"name="status""#));
        assert!(html.contains(r#"name="category""#));
        assert_eq!(html.matches("Queue record").count(), count);
        for option in [
            r#"<option value="open" selected>Open</option>"#,
            r#"<option value="character" selected>Character</option>"#,
        ] {
            assert_eq!(html.contains(option), count > 0);
        }
        html_pages.push(html.replace("&#38;", "&").replace("&amp;", "&"));
    }
    assert!(
        html_pages[1]
            .contains(r#"href="/admin/support/tickets?page=2&status=open&category=character""#)
    );
    assert!(
        html_pages[2]
            .contains(r#"href="/admin/support/tickets?page=1&status=open&category=character""#)
    );
    assert!(!html_pages[2].contains("?page=3"));

    for (query, status) in [
        ("status=invalid", StatusCode::UNPROCESSABLE_ENTITY),
        ("category=invalid", StatusCode::UNPROCESSABLE_ENTITY),
        ("page=invalid", StatusCode::BAD_REQUEST),
    ] {
        let path = format!("/admin/support/tickets?{query}");
        let response = app.clone().oneshot(staff_get(&path)?).await?;
        assert_eq!(response.status(), status);
    }
    Ok(())
}

#[tokio::test]
async fn pagination_admin_queue_caps_and_empty() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let pool = PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")?;
    let state = Arc::new(Panel {
        pool: pool.clone(),
        auth: Authorizer::new(pool, Active),
        backend: Queue(None),
        game_enforcement: false,
    });
    for area in [Area::Tickets, Area::Reports, Area::Enforcement] {
        for page in [1, 10000] {
            let response = list(
                State(state.clone()),
                Extension(area),
                Query(Paging { page: Some(page) }),
                HeaderMap::new(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 100000).await?;
            let html = std::str::from_utf8(&bytes)?;
            assert!(!html.contains("?page="));
        }
        let response = list(
            State(state.clone()),
            Extension(area),
            Query(Paging { page: Some(10001) }),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    Ok(())
}

#[derive(Clone)]
struct Staff(Uuid, PgPool);

impl StaffSession for Staff {
    async fn resolve(&self, session: &BrowserSession) -> Option<web::StaffIdentity> {
        crate::test_staff_authenticate(&self.1, session, self.0)
            .await
            .ok()?;
        Some(web::StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}

#[tokio::test]
async fn postgres_staff_ticket_filters_require_permission() -> Result<(), Box<dyn std::error::Error>>
{
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((pool, root, schema)) = crate::audit::control_tests::database().await else {
        return Ok(());
    };
    let results = async {
        let actor = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'unused','active','en',now())")
            .bind(actor).bind(format!("{actor}@local.test")).execute(&pool).await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_support'")
            .bind(actor).execute(&pool).await?;

        let app = router(
            pool.clone(),
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Staff(actor, pool.clone()),
            Active,
            Queue(None),
        );
        let denied = app.clone().oneshot(staff_get(FILTERED_TICKETS)?).await?;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
            .bind(actor).execute(&pool).await?;
        let success = app.clone().oneshot(staff_get(FILTERED_TICKETS)?).await?;
        assert_eq!(success.status(), StatusCode::OK);
        let body = axum::body::to_bytes(success.into_body(), 100_000).await?;
        assert!(std::str::from_utf8(&body)?.contains(r#"<option value="character" selected>"#));

        let invalid = app
            .oneshot(staff_get("/admin/support/tickets?status=invalid")?)
            .await?;
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        Ok::<_, Box<dyn std::error::Error>>(())
    }
    .await;
    crate::audit::control_tests::close(pool, root, schema).await;
    results
}

#[tokio::test]
async fn postgres_staff_appeal_queue_pages_only_open_owned_workflows()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(_database_guard) = oteryn_db::test_support::global_lock_guard().await? else {
        eprintln!("Skipping PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("support_queue_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect({
            let schema = schema.clone();
            move |connection, _| {
                let statement = format!("SET search_path TO {schema}");
                Box::pin(async move {
                    sqlx::query(sqlx::AssertSqlSafe(statement))
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            }
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;

    let staff = Uuid::now_v7();
    let owner = Uuid::now_v7();
    let visitor = Uuid::now_v7();
    for id in [staff, owner, visitor] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'unused','active','en',now())")
            .bind(id).bind(format!("{id}@local.test")).execute(&pool).await?;
    }
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(staff).execute(&pool).await?;
    let mut rows = sqlx::query_as::<_, (Uuid, String)>(
        "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by)
         SELECT $1,'restriction','active','Appeal ' || n,now(),now() + interval '1 hour',$2
         FROM generate_series(2,33) n RETURNING id,public_reason",
    )
    .bind(owner)
    .bind(staff)
    .fetch_all(&pool)
    .await?;
    // Put a typed decision at the start of the queue and a legacy decision on page two.
    let typed = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO support_enforcement_decisions
            (id,account_id,character_id,profile,revision,local_only,revoked,effective_at_ms,expires_at_ms,
             policy_revision,reason_code,public_reason)
         VALUES($1,$2,$3,'MUTE',1,true,false,
             floor(extract(epoch FROM now())*1000)::bigint,
             floor(extract(epoch FROM now()+interval '1 hour')*1000)::bigint,9,42,'Typed appeal')",
    )
    .bind(typed)
    .bind(owner)
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message,typed_enforcement)
                 VALUES($1,$2,'requested','Review my character decision',true)")
        .bind(typed).bind(owner).execute(&pool).await?;
    for (id, title) in &rows {
        let (state, workflow_owner) = match title.as_str() {
            "Appeal 31" => ("reviewing", owner),
            "Appeal 32" => ("rejected", owner),
            "Appeal 33" => ("requested", visitor),
            _ => ("requested", owner),
        };
        sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message,outcome,created_at)
                     VALUES($1,$2,$3,'Player reason',CASE WHEN $3='rejected' THEN 'Closed' END,now() - interval '1 second' * $4::integer)")
            .bind(id).bind(workflow_owner).bind(state).bind(title.trim_start_matches("Appeal ").parse::<i32>()?)
            .execute(&pool).await?;
    }
    rows.push((typed, "Typed appeal".into()));
    let typed_appeal = Uuid::now_v7();
    let foreign_typed_appeal = Uuid::now_v7();
    for (id, workflow_owner) in [(typed_appeal, owner), (foreign_typed_appeal, visitor)] {
        sqlx::query(
            "INSERT INTO support_enforcement_decisions
                 (id, account_id, character_id, profile, revision, local_only, revoked,
                  effective_at_ms, expires_at_ms, policy_revision, reason_code, public_reason)
             VALUES ($1, $2, $3, 'MUTE', 1, true, false,
                     (extract(epoch FROM now()) * 1000)::bigint,
                     (extract(epoch FROM now() + interval '1 hour') * 1000)::bigint,
                     1, 1, 'Typed appeal reason')",
        )
        .bind(id)
        .bind(owner)
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO support_appeal_workflows
                 (sanction_id, owner_id, status, message, created_at, typed_enforcement)
             VALUES ($1, $2, 'requested', 'Player reason', now() - interval '40 seconds', true)",
        )
        .bind(id)
        .bind(workflow_owner)
        .execute(&pool)
        .await?;
    }
    let reviewing = rows
        .iter()
        .find(|(_, title)| title == "Appeal 31")
        .ok_or("missing reviewing appeal")?;
    let make_app = |actor, (id, title): &(Uuid, String), appeal_status: &str, admin_panel| {
        router(
            pool.clone(),
            PanelConfig {
                admin_panel,
                host: "staff.test".into(),
            },
            Staff(actor, pool.clone()),
            Active,
            Queue(Some(Record {
                id: *id,
                version: 4,
                title: title.clone(),
                status: "active".into(),
                appeal_status: Some(appeal_status.into()),
                messages: vec![],
                next_message: None,
                forum_post: None,
                enforcement: None,
            })),
        )
    };
    let get = |path: &str| {
        Request::get(path)
            .header("host", "staff.test")
            .header("accept-language", "en")
            .body(Body::empty())
    };
    let path = "/admin/moderation/enforcement/appeals";
    let results = async {
        let app = make_app(staff, reviewing, "reviewing", true);
        let list = app
            .clone()
            .oneshot(get("/admin/moderation/enforcement")?)
            .await?;
        let html = String::from_utf8(
            axum::body::to_bytes(list.into_body(), 100_000)
                .await?
                .to_vec(),
        )?;
        let first = app.clone().oneshot(get(path)?).await?;
        assert_eq!(first.status(), StatusCode::OK);
        assert!(html.contains(path));

        let first = String::from_utf8(
            axum::body::to_bytes(first.into_body(), 100_000)
                .await?
                .to_vec(),
        )?;
        let next_path = "/admin/moderation/enforcement/appeals?page=2";
        assert!(first.contains(next_path));
        let second = app.clone().oneshot(get(next_path)?).await?;
        assert_eq!(second.status(), StatusCode::OK);
        let second = String::from_utf8(
            axum::body::to_bytes(second.into_body(), 100_000)
                .await?
                .to_vec(),
        )?;
        for (id, title) in &rows {
            let link = format!("/admin/moderation/enforcement/{id}");
            assert_eq!(
                first.contains(&link),
                !matches!(title.as_str(), "Appeal 31" | "Appeal 32" | "Appeal 33")
            );
            assert_eq!(second.contains(&link), title == "Appeal 31");
        }
        let typed_link = format!("/admin/moderation/enforcement/{typed_appeal}");
        let foreign_typed_link = format!("/admin/moderation/enforcement/{foreign_typed_appeal}");
        assert!(!first.contains(&typed_link));
        assert!(second.contains(&typed_link));
        assert!(!first.contains(&foreign_typed_link));
        assert!(!second.contains(&foreign_typed_link));
        assert!(second.contains("Appeal under review"));
        assert!(!second.contains("?page=3"));

        let appeal_id = reviewing.0;
        let detail = app
            .clone()
            .oneshot(get(&format!("/admin/moderation/enforcement/{appeal_id}"))?)
            .await?;
        assert_eq!(detail.status(), StatusCode::OK);
        let detail = String::from_utf8(
            axum::body::to_bytes(detail.into_body(), 100_000)
                .await?
                .to_vec(),
        )?;
        assert!(detail.contains("name=\"lock_version\" value=\"4\""));
        assert!(detail.contains("name=\"action\" value=\"appeal\""));

        let beyond = app
            .oneshot(get("/admin/moderation/enforcement/appeals?page=10001")?)
            .await?;
        assert_eq!(beyond.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let refused = make_app(visitor, reviewing, "reviewing", true)
            .oneshot(get(path)?)
            .await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let disabled = make_app(staff, reviewing, "reviewing", false);
        for url in [
            base(Area::Enforcement),
            path,
            &format!("{}/{appeal_id}", base(Area::Enforcement)),
        ] {
            let response = disabled.clone().oneshot(get(url)?).await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        for (lang, title) in [("en", "Appeal 2"), ("pl", "Appeal 3")] {
            let requested = rows
                .iter()
                .find(|(_, candidate)| candidate == title)
                .ok_or("missing requested appeal")?;
            browser_takes_appeal_under_review(
                &pool,
                make_app(staff, requested, "requested", true),
                staff,
                requested.0,
                lang,
            )
            .await?;
        }
        assert!(detail.contains("<option value=\"reviewing\">Under review</option>"));
        assert!(detail.contains(
            "name=\"appeal_outcome\" rows=\"3\" cols=\"24\" maxlength=\"4000\" required"
        ));
        Ok::<_, Box<dyn std::error::Error>>(())
    }
    .await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    results
}

async fn browser_takes_appeal_under_review(
    pool: &PgPool,
    app: Router,
    staff: Uuid,
    appeal_id: Uuid,
    lang: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let (_, cookie) = crate::test_staff::proof_with_cookie(pool, staff).await?;
    let path = format!("/admin/moderation/enforcement/{appeal_id}");
    let page = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("host", "staff.test")
                .header("accept-language", lang)
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let body = axum::body::to_bytes(page.into_body(), 100_000).await?;
    let (_, form) = std::str::from_utf8(&body)?
        .split("</form>")
        .find(|form| form.contains("name=\"action\" value=\"appeal\""))
        .and_then(|form| form.rsplit_once("<form "))
        .ok_or("missing appeal form")?;
    let (prompt, reviewing, overturn, uphold, invalid, conflict, back) = if lang == "pl" {
        (
            "Wybierz decyzję",
            "W trakcie rozpatrywania",
            "Uchylenie sankcji",
            "Utrzymanie sankcji",
            "Uzasadnienie nie może być puste",
            "Ta strona uległa zmianie",
            "Wróć do odwołania",
        )
    } else {
        (
            "Choose a decision",
            "Under review",
            "Overturn sanction",
            "Uphold sanction",
            "enter a non-blank decision reason",
            "This page has changed",
            "Back to appeal",
        )
    };
    for (value, label) in [
        ("reviewing", reviewing),
        ("accepted", overturn),
        ("rejected", uphold),
    ] {
        assert!(form.contains(&format!("<option value=\"{value}\">{label}</option>")));
    }
    assert!(form.contains("name=\"appeal_status\" required"));
    assert!(form.contains(&format!(
        "<option value=\"\" selected disabled>{prompt}</option>"
    )));
    assert!(
        form.contains("name=\"appeal_outcome\" rows=\"3\" cols=\"24\" maxlength=\"4000\" required")
    );
    let field = |name: &str| {
        form.split_once(&format!("name=\"{name}\" value=\""))
            .and_then(|(_, value)| value.split_once('"'))
            .map(|(value, _)| value)
            .ok_or("missing appeal form field")
    };
    let csrf = field("_csrf")?;
    let version = field("lock_version")?;
    let post = |csrf: &str, status: &str, outcome: &str| {
        Request::post(&path)
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("accept-language", lang)
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&lock_version={version}&action=appeal&appeal_status={status}&appeal_outcome={outcome}"
            )))
    };
    let refused = app
        .clone()
        .oneshot(post("bad-token", "reviewing", "")?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    for (decision, outcome) in [
        ("requested", ""),
        ("accepted", "+%09"),
        ("rejected", &"x".repeat(4001)),
    ] {
        let refused = app.clone().oneshot(post(csrf, decision, outcome)?).await?;
        assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(refused.headers()["cache-control"], "no-store");
        let body = axum::body::to_bytes(refused.into_body(), 100_000).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(html.contains(invalid));
        assert!(html.contains(&format!("href=\"{path}\">{back}</a>")));
    }
    // Browsers encode textarea line breaks as CRLF even though maxlength counts one LF.
    // The other locale exercises compatibility with older empty review submissions.
    let (wire_note, note) = if lang == "pl" {
        let prefix = "x".repeat(3998);
        (format!("{prefix}%0D%0Ax"), Some(format!("{prefix}\nx")))
    } else {
        (String::new(), None)
    };
    let response = app
        .clone()
        .oneshot(post(csrf, "reviewing", &wire_note)?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["location"], path);
    let repeated = app.oneshot(post(csrf, "reviewing", &wire_note)?).await?;
    assert_eq!(repeated.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(repeated.into_body(), 100_000).await?;
    assert!(std::str::from_utf8(&body)?.contains(conflict));
    let workflow: (String, Option<String>, i64) = sqlx::query_as(
        "SELECT status,outcome,version FROM support_appeal_workflows WHERE sanction_id=$1",
    )
    .bind(appeal_id)
    .fetch_one(pool)
    .await?;
    assert_eq!(workflow, ("reviewing".into(), note, 2));
    let audit_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log
         WHERE actor=$1 AND target=$2 AND action='support.enforcement_appeal_updated'",
    )
    .bind(staff)
    .bind(appeal_id.to_string())
    .fetch_one(pool)
    .await?;
    assert_eq!(audit_count, 1);
    Ok(())
}
