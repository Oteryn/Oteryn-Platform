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
        change(&pool, other, active, 1, PlayerAction::Acknowledge).await,
        Err(Error::NotFound)
    ));

    for message in ["  ".into(), "x".repeat(4001)] {
        assert!(matches!(
            change(&pool, owner, active, 1, PlayerAction::Appeal(&message)).await,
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
        change(&pool, owner, active, 1, PlayerAction::Acknowledge),
        change(&pool, owner, active, 1, PlayerAction::Acknowledge),
    );
    first?;
    replay?;
    let acknowledged = detail(&pool, owner, active).await?;
    assert!(acknowledged.acknowledged_at.is_some());
    assert_eq!(acknowledged.version, 2);
    assert!(matches!(
        change(&pool, owner, active, 1, PlayerAction::Appeal("Outdated")).await,
        Err(Error::Conflict)
    ));
    change(
        &pool,
        owner,
        active,
        2,
        PlayerAction::Appeal("  Please review  "),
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
            PlayerAction::Appeal("Another reason")
        )
        .await,
        Err(Error::Conflict)
    ));

    let reason = "🌳".repeat(4000);
    change(&pool, owner, expired, 1, PlayerAction::Appeal(&reason)).await?;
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
    let (root, pool, schema) = owner_database(&url).await?;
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
        change(&pool, other, sanction, 1, PlayerAction::Acknowledge).await,
        Err(Error::NotFound)
    ));

    fn submit(message: &str) -> PlayerAction<'_> {
        PlayerAction::Appeal(message)
    }
    assert!(matches!(
        change(&pool, owner, sanction, 1, submit("   ")).await,
        Err(Error::Invalid)
    ));
    assert_eq!(detail(&pool, owner, sanction).await?.version, 1);
    change(&pool, owner, sanction, 1, PlayerAction::Acknowledge).await?;
    assert!(matches!(
        change(&pool, owner, sanction, 1, submit("Please review")).await,
        Err(Error::Conflict)
    ));
    change(&pool, owner, sanction, 2, submit("Please review")).await?;
    let item = detail(&pool, owner, sanction).await?;
    assert!(item.acknowledged_at.is_some());
    assert_eq!(item.appeal_status, "requested");
    assert_eq!(item.message.as_deref(), Some("Please review"));
    assert!(matches!(
        change(&pool, owner, sanction, 3, submit("Please review again")).await,
        Err(Error::Conflict)
    ));

    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

async fn owner_database(url: &str) -> Result<(PgPool, PgPool, String), sqlx::Error> {
    let root = PgPool::connect(url).await?;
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
        .connect(url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    Ok((root, pool, schema))
}

#[tokio::test]
async fn postgres_character_sanctions_in_owner_browser() -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Request, StatusCode, header},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (root, pool, schema) = owner_database(&url).await?;
    let (owner, cookie, csrf) = browser_account(&pool).await?;
    let (_, foreign_cookie, foreign_csrf) = browser_account(&pool).await?;
    let app = crate::appeals::router(pool.clone(), "https://portal.test");
    let typed = Uuid::now_v7();
    let registered = Uuid::now_v7();
    let character = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO support_enforcement_decisions
             (id,account_id,character_id,profile,revision,local_only,revoked,
              effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
         VALUES ($1,$2,$3,'MUTE',4,true,false,1700000000000,253402300799000,1,7,'Typed reason')",
    )
    .bind(typed)
    .bind(owner)
    .bind(character)
    .execute(&pool)
    .await?;
    sqlx::query(
        "SELECT support_sanction_export_append($1,$2,$3,2::smallint,7,'Registered reason',1700000000000,253402300799000,false)",
    ).bind(registered).bind(owner).bind(character).execute(&pool).await?;
    sqlx::query(
        "INSERT INTO support_appeal_workflows(sanction_id,owner_id,typed_enforcement)
         VALUES($1,$3,true),($2,$3,false)",
    )
    .bind(typed)
    .bind(registered)
    .bind(owner)
    .execute(&pool)
    .await?;

    let get = |path: &str, cookie: &str| {
        Request::get(path)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
    };
    let post = |path: &str, cookie: &str, token: &str, form: &str, peer| {
        Request::post(path)
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, "https://portal.test")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, peer],
                3210,
            ))))
            .body(Body::from(format!("_csrf={token}&{form}")))
    };
    for (lang, id, label, revision) in
        [("en", typed, "Mute", 4), ("pl", registered, "Więzienie", 1)]
    {
        let list = format!("/{lang}/account/sanctions");
        let path = format!("{list}/{id}");
        let list = app.clone().oneshot(get(&list, &cookie)?).await?;
        assert_eq!(list.status(), StatusCode::OK);
        let list = String::from_utf8(to_bytes(list.into_body(), 65536).await?.to_vec())?;
        assert!(list.contains(&path));
        for (who, expected) in [
            (&cookie, StatusCode::OK),
            (&foreign_cookie, StatusCode::NOT_FOUND),
        ] {
            let response = app.clone().oneshot(get(&path, who)?).await?;
            assert_eq!(response.status(), expected);
            if expected == StatusCode::OK {
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
                assert!(html.contains(label));
                assert!(html.contains(&character.to_string()));
                assert!(html.contains(&format!(r#"name="version" value="{revision}""#)));
            }
        }

        // Advance the authoritative decision after the browser rendered its form.
        if id == typed {
            sqlx::query("UPDATE support_enforcement_decisions SET revision=revision+1 WHERE id=$1")
                .bind(id)
                .execute(&pool)
                .await?;
        } else {
            sqlx::query(
                "SELECT support_sanction_export_append($1,$2,$3,2::smallint,7,'Updated reason',1700000000000,253402300799000,false)",
            ).bind(id).bind(owner).bind(character).execute(&pool).await?;
        }
        let fresh = revision + 1;
        let alias = format!("{path}/acknowledge");
        let (ack_path, ack_action) = if id == typed {
            (path.as_str(), "action=acknowledge&")
        } else {
            (alias.as_str(), "")
        };
        for (who, token, version, expected, peer) in [
            (&cookie, "wrong", fresh, StatusCode::FORBIDDEN, 1),
            (
                &foreign_cookie,
                foreign_csrf.as_str(),
                fresh,
                StatusCode::NOT_FOUND,
                2,
            ),
            (&cookie, csrf.as_str(), revision, StatusCode::CONFLICT, 3),
            (&cookie, csrf.as_str(), fresh, StatusCode::SEE_OTHER, 4),
            (&cookie, csrf.as_str(), fresh, StatusCode::SEE_OTHER, 5),
        ] {
            let response = app
                .clone()
                .oneshot(post(
                    ack_path,
                    who,
                    token,
                    &format!("{ack_action}version={version}"),
                    peer,
                )?)
                .await?;
            assert_eq!(response.status(), expected);
        }
        let appeal_path = format!("{path}/appeal");
        let submit_path = if id == typed { &path } else { &appeal_path };
        let action = if id == typed { "action=submit&" } else { "" };
        for (version, message, expected, peer) in [
            (fresh, "Old+page", StatusCode::CONFLICT, 6),
            (fresh + 1, "+", StatusCode::UNPROCESSABLE_ENTITY, 7),
            (fresh + 1, "Please+review", StatusCode::SEE_OTHER, 8),
            (fresh + 1, "Please+review", StatusCode::CONFLICT, 9),
        ] {
            let response = app
                .clone()
                .oneshot(post(
                    submit_path,
                    &cookie,
                    &csrf,
                    &format!("{action}version={version}&message={message}"),
                    peer,
                )?)
                .await?;
            assert_eq!(response.status(), expected);
        }
        let durable: (bool, i64, String, String) = sqlx::query_as(
            "SELECT acknowledged,version,status,message FROM support_appeal_workflows WHERE sanction_id=$1",
        ).bind(id).fetch_one(&pool).await?;
        assert_eq!(
            durable,
            (true, 3, "requested".into(), "Please review".into())
        );
    }
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

async fn browser_account(pool: &PgPool) -> Result<(Uuid, String, String), sqlx::Error> {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'fixture','active','en')")
        .bind(id).bind(format!("{id}@example.invalid")).execute(pool).await?;
    let token = Uuid::now_v7().simple().to_string().repeat(2);
    let csrf = Uuid::now_v7().simple().to_string().repeat(2);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token)
         VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3)",
    ).bind(oteryn_identity::mfa::digest(&token)).bind(id).bind(&csrf).execute(pool).await?;
    Ok((
        id,
        format!("{}={token}", oteryn_web::session::COOKIE_NAME),
        csrf,
    ))
}
