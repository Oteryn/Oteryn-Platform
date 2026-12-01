use super::*;
use sqlx::postgres::PgPoolOptions;

#[tokio::test]
async fn postgres_confirmed_sanction_history_and_player_actions()
-> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("player_appeal_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', $1, false)")
                    .bind(path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;

    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    for id in [owner, other] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'fixture','active','en')")
            .bind(id).bind(format!("{id}@example.invalid")).execute(&pool).await?;
    }
    let active: Uuid = sqlx::query_scalar(
        "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by)
         VALUES ($1,'restriction','active','Timed decision',now()-interval '1 hour',now()+interval '1 hour',$2)
         RETURNING id",
    ).bind(owner).bind(other).fetch_one(&pool).await?;
    let pending: Uuid = sqlx::query_scalar(
        "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,created_by)
         VALUES ($1,'restriction','pending','Awaiting approval',now(),$2) RETURNING id",
    )
    .bind(owner)
    .bind(other)
    .fetch_one(&pool)
    .await?;
    let expired: Uuid = sqlx::query_scalar(
        "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by,acknowledged_at)
         VALUES ($1,'restriction','active','Earlier decision',now()-interval '2 hours',now()-interval '1 hour',$2,now())
         RETURNING id",
    ).bind(owner).bind(other).fetch_one(&pool).await?;

    let rows = history(&pool, owner, 1).await?;
    assert_eq!(
        rows.iter().map(|row| row.id).collect::<Vec<_>>(),
        [expired, active]
    );
    assert_eq!(rows[0].state, "expired");
    assert!(rows[0].acknowledged_at.is_some());
    assert_eq!(rows[1].public_reason, "Timed decision");
    assert_eq!(rows[1].state, "active");
    assert!(rows[1].can_appeal());
    assert!(history(&pool, other, 1).await?.is_empty());
    assert!(matches!(
        history(&pool, owner, 0).await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        detail(&pool, other, active).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        detail(&pool, owner, pending).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        detail(&pool, owner, Uuid::nil()).await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        change(&pool, other, active, 1, PlayerAction::Acknowledge, None).await,
        Err(Error::NotFound)
    ));

    for message in ["  ".into(), "x".repeat(4001)] {
        assert!(matches!(
            change(
                &pool,
                owner,
                active,
                1,
                PlayerAction::Appeal(&message),
                None
            )
            .await,
            Err(Error::Invalid)
        ));
    }
    let initialized: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM support_appeal_workflows WHERE sanction_id=$1)",
    )
    .bind(active)
    .fetch_one(&pool)
    .await?;
    assert!(!initialized);

    let (first, replay) = tokio::join!(
        change(&pool, owner, active, 1, PlayerAction::Acknowledge, None),
        change(&pool, owner, active, 1, PlayerAction::Acknowledge, None),
    );
    first?;
    replay?;
    let acknowledged = detail(&pool, owner, active).await?;
    assert!(acknowledged.acknowledged_at.is_some());
    assert_eq!(acknowledged.version, 2);
    assert!(matches!(
        change(
            &pool,
            owner,
            active,
            1,
            PlayerAction::Appeal("Outdated"),
            None
        )
        .await,
        Err(Error::Conflict)
    ));
    change(
        &pool,
        owner,
        active,
        2,
        PlayerAction::Appeal("  Please review  "),
        None,
    )
    .await?;
    let filed = detail(&pool, owner, active).await?;
    assert_eq!(filed.acknowledged_at, acknowledged.acknowledged_at);
    assert_eq!(filed.appeal_status, "requested");
    assert_eq!(filed.message.as_deref(), Some("Please review"));
    assert!(!filed.can_appeal());
    assert!(matches!(
        change(
            &pool,
            owner,
            active,
            filed.version,
            PlayerAction::Appeal("Another reason"),
            None
        )
        .await,
        Err(Error::Conflict)
    ));

    let reason = "🌳".repeat(4000);
    change(
        &pool,
        owner,
        expired,
        1,
        PlayerAction::Appeal(&reason),
        None,
    )
    .await?;
    let prior = detail(&pool, owner, expired).await?;
    assert_eq!(prior.message.as_deref(), Some(reason.as_str()));
    assert_eq!(prior.acknowledged_at, rows[0].acknowledged_at);

    let mut writer = pool.begin().await?;
    sqlx::query("SELECT id FROM sanctions WHERE id = $1 FOR UPDATE")
        .bind(active)
        .execute(&mut *writer)
        .await?;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(6),
        change(
            &pool,
            owner,
            active,
            filed.version,
            PlayerAction::Acknowledge,
            None,
        ),
    )
    .await?;
    assert!(matches!(result, Err(Error::Database(_))));
    writer.rollback().await?;
    assert_eq!(detail(&pool, owner, active).await?.version, filed.version);

    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

#[tokio::test]
async fn owner_history_and_appeal_submission() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let root = PgPool::connect(&url).await?;
    let schema = format!("sanction_history_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |db, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(db)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    for id in [owner, other] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'fixture','active','en')")
            .bind(id).bind(format!("{id}@example.invalid")).execute(&pool).await?;
    }
    let sanction: Uuid = sqlx::query_scalar(
        "INSERT INTO sanctions(account_id,category,status,public_reason,moderator_notes,effective_at,expires_at,created_by)
         VALUES ($1,'restriction','active','Public reason','Staff note',now(),now()+interval '1 day',$2) RETURNING id",
    )
    .bind(owner).bind(other).fetch_one(&pool).await?;
    let pending: Uuid = sqlx::query_scalar(
        "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,created_by)
         VALUES ($1,'restriction','pending','Second decision',now(),$2) RETURNING id",
    )
    .bind(owner)
    .bind(other)
    .fetch_one(&pool)
    .await?;

    let items = history(&pool, owner, 1).await?;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, sanction);
    assert!(history(&pool, other, 1).await?.is_empty());
    assert!(matches!(
        history(&pool, owner, 0).await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        detail(&pool, owner, pending).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        change(&pool, other, sanction, 1, PlayerAction::Acknowledge, None).await,
        Err(Error::NotFound)
    ));

    fn submit(message: &str) -> PlayerAction<'_> {
        PlayerAction::Appeal(message)
    }
    assert!(matches!(
        change(&pool, owner, sanction, 1, submit("   "), None).await,
        Err(Error::Invalid)
    ));
    assert_eq!(detail(&pool, owner, sanction).await?.version, 1);
    change(&pool, owner, sanction, 1, PlayerAction::Acknowledge, None).await?;
    assert!(matches!(
        change(&pool, owner, sanction, 1, submit("Please review"), None).await,
        Err(Error::Conflict)
    ));
    change(&pool, owner, sanction, 2, submit("Please review"), None).await?;
    let item = detail(&pool, owner, sanction).await?;
    assert!(item.acknowledged_at.is_some());
    assert_eq!(item.appeal_status, "requested");
    assert_eq!(item.message.as_deref(), Some("Please review"));
    assert!(matches!(
        change(
            &pool,
            owner,
            sanction,
            3,
            submit("Please review again"),
            None
        )
        .await,
        Err(Error::Conflict)
    ));

    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_linked_history_routes_retained_typed_and_n009_decisions()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use std::net::SocketAddr;
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("retained_history_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |db, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(db)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let origin = "https://portal.test";
    let app =
        crate::appeals::with_browser_deadline(crate::appeals::router(pool.clone(), origin).merge(
            crate::appeals::panel_web::router(pool.clone(), origin, true),
        ));
    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    let csrf = "a".repeat(64);
    let mut cookies = Vec::new();
    for account in [owner, other] {
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale)
                     VALUES($1,$2,'fixture','active','en')",
        )
        .bind(account)
        .bind(format!("{account}@example.invalid"))
        .execute(&pool)
        .await?;
        let bearer = oteryn_identity::mfa::random_token()?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                      user_agent_summary,csrf_token,authorization_generation)
                     SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour','test',$3,
                            native_security_generation FROM accounts WHERE id=$2",
        )
        .bind(oteryn_identity::mfa::digest(&bearer))
        .bind(account)
        .bind(&csrf)
        .execute(&pool)
        .await?;
        cookies.push(format!("__Host-oteryn_session={bearer}"));
    }
    let (start, end): (i64, i64) = sqlx::query_as(
        "SELECT (extract(epoch FROM now()-interval '1 hour')*1000)::bigint,
                (extract(epoch FROM now()+interval '1 hour')*1000)::bigint",
    )
    .fetch_one(&pool)
    .await?;
    let typed = Uuid::now_v7();
    let n009 = Uuid::now_v7();
    let unregistered = Uuid::now_v7();
    let legacy_panel = Uuid::now_v7();
    let character = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO support_enforcement_decisions(id,account_id,character_id,profile,
                    revision,local_only,revoked,effective_at_ms,expires_at_ms,
                    policy_revision,reason_code,public_reason)
                 VALUES($1,$2,$3,'MUTE',3,true,false,$4,$5,9,7,'Retained typed decision')",
    )
    .bind(typed)
    .bind(owner)
    .bind(character)
    .bind(start)
    .bind(end)
    .execute(&pool)
    .await?;
    for id in [n009, unregistered, legacy_panel] {
        sqlx::query(
            "SELECT support_sanction_export_append($1,$2,$3,2::smallint,7,
                         'Retained export decision',$4,$5,false)",
        )
        .bind(id)
        .bind(owner)
        .bind(character)
        .bind(start)
        .bind(end)
        .execute(&pool)
        .await?;
    }
    for (id, is_typed) in [(typed, true), (n009, false), (legacy_panel, false)] {
        sqlx::query(
            "INSERT INTO support_appeal_workflows(sanction_id,owner_id,typed_enforcement)
                     VALUES($1,$2,$3)",
        )
        .bind(id)
        .bind(owner)
        .bind(is_typed)
        .execute(&pool)
        .await?;
    }

    let send = async |uri: &str, cookie: usize, form: Option<String>, source: u8| {
        let request = Request::builder()
            .method(if form.is_some() { "POST" } else { "GET" })
            .uri(uri)
            .header("cookie", &cookies[cookie])
            .header("origin", origin)
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, source], 12345))))
            .body(form.map_or_else(Body::empty, Body::from))?;
        let response = app.clone().oneshot(request).await?;
        let status = response.status();
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        Ok::<_, Box<dyn std::error::Error>>((status, html))
    };

    for (lang, id, revision, label) in [("en", typed, 3, "Mute"), ("pl", n009, 1, "Uwięzienie")] {
        let index = format!("/{lang}/account/sanctions");
        let detail = format!("{index}/{id}");
        let (status, html) = send(&index, 0, None, 1).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&detail) && html.contains(label));
        assert!(!html.contains(&unregistered.to_string()));
        assert!(!send(&index, 1, None, 1).await?.1.contains(&id.to_string()));
        assert_eq!(send(&detail, 1, None, 1).await?.0, StatusCode::NOT_FOUND);
        let (status, html) = send(&detail, 0, None, 1).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&character.to_string()));
        assert!(html.contains("name=\"action\" value=\"submit\""));

        let ack = format!("{detail}/acknowledge");
        let ack_body = format!("_csrf={csrf}&version={revision}");
        assert_eq!(
            send(&ack, 0, Some(format!("version={revision}")), 2)
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(&ack, 1, Some(ack_body.clone()), 3).await?.0,
            StatusCode::NOT_FOUND
        );
        for source in [4, 5] {
            assert_eq!(
                send(&ack, 0, Some(ack_body.clone()), source).await?.0,
                StatusCode::SEE_OTHER
            );
        }
        let appeal = format!("{detail}/appeal");
        let form = |version, message| format!("_csrf={csrf}&version={version}&message={message}");
        assert_eq!(
            send(&appeal, 0, Some(form(revision, "Stale")), 6).await?.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            send(&appeal, 0, Some(form(revision + 1, "+++")), 7)
                .await?
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            send(&appeal, 0, Some(form(revision + 1, "Please+review")), 8)
                .await?
                .0,
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            send(&appeal, 0, Some(form(revision + 1, "Replay")), 9)
                .await?
                .0,
            StatusCode::CONFLICT
        );
        let workflow: (bool, bool, i64, String, String) = sqlx::query_as(
            "SELECT typed_enforcement,acknowledged,version,status,message
             FROM support_appeal_workflows WHERE sanction_id=$1 AND owner_id=$2",
        )
        .bind(id)
        .bind(owner)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            workflow,
            (
                id == typed,
                true,
                3,
                "requested".into(),
                "Please review".into()
            )
        );
        let staff_queue: (i64, String) = sqlx::query_as(
            "SELECT lock_version,appeal_status FROM support_staff_sanction_queue WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(staff_queue, (revision + 2, "requested".into()));
    }

    let panel = format!("/en/support/appeals/{legacy_panel}");
    assert_eq!(send(&panel, 0, None, 10).await?.0, StatusCode::OK);
    let form = format!("_csrf={csrf}&sanction_version=1&version=1&message=Legacy+panel");
    assert_eq!(
        send(&panel, 0, Some(form), 10).await?.0,
        StatusCode::SEE_OTHER
    );
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='support.enforcement_appeal_submitted'",
    ).bind(owner).fetch_one(&pool).await?;
    assert_eq!(audits, 3);

    sqlx::query(
        "SELECT support_sanction_export_append($1,$2,$3,2::smallint,7,
                     'Retained export decision',$4,$5,true)",
    )
    .bind(n009)
    .bind(owner)
    .bind(character)
    .bind(start)
    .bind(end)
    .execute(&pool)
    .await?;
    let page = format!("/pl/account/sanctions/{n009}");
    let (status, html) = send(&page, 0, None, 11).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Please review"));
    assert!(!html.contains("name=\"action\" value=\"submit\""));
    assert_eq!(
        send(
            &page,
            0,
            Some(format!(
                "_csrf={csrf}&version=4&action=submit&message=Too+late"
            )),
            11
        )
        .await?
        .0,
        StatusCode::CONFLICT
    );

    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}
