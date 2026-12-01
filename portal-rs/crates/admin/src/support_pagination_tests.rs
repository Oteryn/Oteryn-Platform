use super::*;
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
        Ok(if page == 10000 {
            (0..30)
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
        } else {
            vec![]
        })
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
        _: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        _: crate::rbac::CheckContext,
        _: Uuid,
        _: i64,
        _: &Command,
    ) -> Result<(serde_json::Value, serde_json::Value), Error> {
        Err(Error::Unavailable)
    }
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

async fn appeal_queue_database() -> Result<(PgPool, String, PgPool), Box<dyn std::error::Error>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("support_queue_{}", Uuid::now_v7().simple());
    oteryn_db::test_support::create_fixture_schema(&root, &schema).await?;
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
    Ok((root, schema, pool))
}

#[tokio::test]
async fn postgres_staff_appeal_queue_pages_only_open_owned_workflows()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let Some(_database_guard) = oteryn_db::test_support::global_lock_guard().await? else {
        eprintln!("Skipping PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let (root, schema, pool) = appeal_queue_database().await?;

    let staff = Uuid::now_v7();
    let owner = Uuid::now_v7();
    let visitor = Uuid::now_v7();
    for id in [staff, owner, visitor] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'unused','active','en',now())")
            .bind(id).bind(format!("{id}@local.test")).execute(&pool).await?;
    }
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(staff).execute(&pool).await?;
    let rows = sqlx::query_as::<_, (Uuid, String)>(
        "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by)
         SELECT $1,'restriction',CASE WHEN n=34 THEN 'pending' ELSE 'active' END,
                'Appeal ' || n,now(),now() + interval '1 hour',$2
         FROM generate_series(1,34) n RETURNING id,public_reason",
    )
    .bind(owner)
    .bind(staff)
    .fetch_all(&pool)
    .await?;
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
    let (appeal_id, title) = rows
        .iter()
        .find(|(_, title)| title == "Appeal 31")
        .ok_or("missing reviewing appeal")?;
    let make_app = |actor| {
        router(
            pool.clone(),
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Staff(actor, pool.clone()),
            Active,
            Queue(Some(Record {
                id: *appeal_id,
                version: 4,
                title: title.clone(),
                status: "active".into(),
                appeal_status: Some("reviewing".into()),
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
        let app = make_app(staff);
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
                !matches!(
                    title.as_str(),
                    "Appeal 31" | "Appeal 32" | "Appeal 33" | "Appeal 34"
                )
            );
            assert_eq!(second.contains(&link), title == "Appeal 31");
        }
        assert!(second.contains("Appeal under review"));
        assert!(!second.contains("?page=3"));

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
        let refused = make_app(visitor).oneshot(get(path)?).await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        Ok::<_, Box<dyn std::error::Error>>(())
    }
    .await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    results
}

#[tokio::test]
async fn postgres_staff_appeal_queue_includes_typed_and_registered_n009()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let Some(_database_guard) = oteryn_db::test_support::global_lock_guard().await? else {
        eprintln!("Skipping PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let (root, schema, pool) = appeal_queue_database().await?;
    let results = async {
        let moderator = Uuid::now_v7();
        let support = Uuid::now_v7();
        let owner = Uuid::now_v7();
        for id in [moderator, support, owner] {
            sqlx::query(
                "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                 VALUES($1,$2,'unused','active','en',now())",
            )
            .bind(id)
            .bind(format!("{id}@local.test"))
            .execute(&pool)
            .await?;
        }
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id)
             SELECT CASE WHEN key='moderator' THEN $1::uuid ELSE $2::uuid END,id
             FROM roles WHERE key IN ('moderator','support')",
        )
        .bind(moderator)
        .bind(support)
        .execute(&pool)
        .await?;

        let typed = Uuid::now_v7();
        let registered = Uuid::now_v7();
        let other_owner = Uuid::now_v7();
        let character = Uuid::now_v7();
        let mut tx = pool.begin().await?;
        sqlx::query(
            "INSERT INTO support_enforcement_decisions
             (id,account_id,character_id,profile,revision,command_revision,local_only,revoked,
              effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
             VALUES($1,$2,$3,'MUTE',2,1,false,false,1794000000000,1794003600000,1,7,'Typed reason')",
        )
        .bind(typed)
        .bind(owner)
        .bind(character)
        .execute(&mut *tx)
        .await?;
        for (id, reason) in [
            (typed, "Superseded export reason"),
            (registered, "Registered reason"),
            (other_owner, "Mismatched owner reason"),
        ] {
            sqlx::query(
                "SELECT support_sanction_export_append(
                    $1,$2,$3,1::smallint,7,$4,1794000000000,1794003600000,false
                 )",
            )
            .bind(id)
            .bind(owner)
            .bind(character)
            .bind(reason)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO support_appeal_workflows
             (sanction_id,owner_id,status,message,typed_enforcement,created_at)
             VALUES ($1,$4,'requested','Please review',true,now()-interval '2 days'),
                    ($2,$4,'reviewing','Please review',false,now()-interval '1 day'),
                    ($3,$5,'requested','Please review',false,now())",
        )
        .bind(typed)
        .bind(registered)
        .bind(other_owner)
        .bind(owner)
        .bind(support)
        .execute(&mut *tx)
        .await?;
        // Place legacy appeals between the registered and typed cases so the
        // two kinds cross the same page boundary in appeal submission order.
        sqlx::query(
            "WITH legacy AS (
                INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by)
                SELECT $1,'restriction','active','Legacy appeal ' || n,now(),now()+interval '1 hour',$2
                FROM generate_series(1,29) n RETURNING id
             ) INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message,created_at)
             SELECT id,$1,'requested','Please review',now()-interval '36 hours' FROM legacy",
        )
        .bind(owner)
        .bind(moderator)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let (_, moderator_cookie) = crate::test_staff::proof_with_cookie(&pool, moderator).await?;
        let (_, support_cookie) = crate::test_staff::proof_with_cookie(&pool, support).await?;
        let make_app = |panel: bool, game: bool| {
            configured_router_from(pool.clone(), Queue(None), &|key| match key {
                "OTERYN_ADMIN_PANEL" if panel => Some("true".into()),
                "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
                "OTERYN_MFA_KEY" => Some("12".repeat(32)),
                "PORTAL_GAME_ENFORCEMENT_ENABLED" | CHARACTER_ENFORCEMENT_FLAG if game => {
                    Some("true".into())
                }
                _ => None,
            })
        };
        let get = |path: &str, lang: &str, cookie: &str| {
            Request::get(path)
                .header("host", "staff.test")
                .header("accept-language", lang)
                .header("cookie", cookie)
                .body(Body::empty())
        };
        for game in [false, true] {
            let app = make_app(true, game)?;
            for (lang, requested, reviewing) in [
                ("en", "Appeal submitted", "Appeal under review"),
                ("pl", "Odwołanie złożone", "Odwołanie w trakcie rozpatrywania"),
            ] {
                let read = |path| {
                    let request = get(path, lang, &moderator_cookie);
                    let app = app.clone();
                    async move {
                        let inbox = app.oneshot(request?).await?;
                        assert_eq!(inbox.status(), StatusCode::OK);
                        let body = axum::body::to_bytes(inbox.into_body(), 100_000).await?;
                        Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(body.to_vec())?)
                    }
                };
                let first = read(APPEALS_PATH).await?;
                let next_path = format!("{APPEALS_PATH}?page=2");
                let second = read(&next_path).await?;
                let base = base(Area::Enforcement);
                let typed_link = format!("<a href=\"{base}/{typed}\">MUTE · Typed reason</a> · {requested}");
                let registered_link = format!("<a href=\"{base}/{registered}\">Registered reason</a> · {reviewing}");
                assert_eq!(
                    (first.matches(&registered_link).count(), second.matches(&typed_link).count()),
                    (1, 1),
                    "missing registered case on page 1 or typed case on page 2"
                );
                assert!(first.contains(&next_path));
                assert!(first.contains("Legacy appeal 29"));
                assert!(!first.contains(&typed.to_string()));
                assert!(!second.contains(&registered.to_string()));
                assert!(!second.contains("Legacy appeal"));
                assert!(!second.contains("Superseded export reason"));
                for html in [&first, &second] {
                    assert!(!html.contains(&other_owner.to_string()));
                }
            }
            for path in [base(Area::Enforcement), APPEALS_PATH] {
                let refused = app.clone().oneshot(get(path, "en", &support_cookie)?).await?;
                assert_eq!(refused.status(), StatusCode::FORBIDDEN);
            }
        }
        let disabled = make_app(false, false)?;
        for path in [base(Area::Enforcement), APPEALS_PATH] {
            let response = disabled.clone().oneshot(get(path, "en", &moderator_cookie)?).await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let body = axum::body::to_bytes(response.into_body(), 100_000).await?;
            assert!(!std::str::from_utf8(&body)?.contains(APPEALS_PATH));
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    }
    .await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    results
}
