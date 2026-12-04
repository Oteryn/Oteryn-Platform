use super::*;
use sqlx::postgres::PgPoolOptions;

async fn change(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
    version: i64,
    action: PlayerAction<'_>,
) -> Result<(), Error> {
    super::change(pool, owner, id, version, action, None).await
}

async fn test_database(url: &str) -> Result<(PgPool, PgPool, String), Box<dyn std::error::Error>> {
    let root = PgPool::connect(url).await?;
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
        .connect(url)
        .await?;
    oteryn_db::migrate(&pool).await?;

    Ok((root, pool, schema))
}

#[tokio::test]
async fn postgres_confirmed_sanction_history_and_player_actions()
-> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = test_database(&url).await?;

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

    // Both sources are visible in the staff queue, including local-only typed
    // decisions that have never published an N009 row.
    let typed = Uuid::now_v7();
    let exported = Uuid::now_v7();
    let character = Uuid::now_v7();
    sqlx::query("INSERT INTO support_enforcement_decisions(id,account_id,character_id,profile,revision,local_only,revoked,effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason) VALUES($1,$2,$3,'MUTE',2,true,false,1794000000000,1894000000000,9,7,'Typed public reason')")
        .bind(typed).bind(owner).bind(character).execute(&pool).await?;
    sqlx::query("SELECT support_sanction_export_append($1,$2,$3,2::smallint,7,'Exported public reason',1794000000000,1894000000000,false)")
        .bind(exported).bind(owner).bind(character).execute(&pool).await?;
    for (id, is_typed) in [(typed, true), (exported, false)] {
        sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,typed_enforcement) VALUES($1,$2,$3)")
            .bind(id).bind(owner).bind(is_typed).execute(&pool).await?;
    }
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Method, Request, StatusCode},
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    let csrf = "a".repeat(64);
    let mut cookies = Vec::new();
    for account in [owner, other] {
        let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
                     SELECT $1,id,$2,'test',now()+interval '1 hour',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$3")
            .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(&csrf).bind(account)
            .execute(&pool).await?;
        cookies.push(format!("{}={token}", oteryn_web::session::COOKIE_NAME));
    }
    let origin = "https://portal.test";
    let app = crate::appeals::router_with_appeals(pool.clone(), origin, true);
    let base = "/en/account/sanctions";
    let peer = ConnectInfo("127.0.0.1:3210".parse::<std::net::SocketAddr>()?);
    let send = |method: Method, path: String, cookie: String, body: String| {
        let app = app.clone();
        async move {
            Ok::<_, Box<dyn std::error::Error>>(
                app.oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("cookie", cookie)
                        .header("origin", origin)
                        .header("content-type", "application/x-www-form-urlencoded")
                        .extension(peer)
                        .body(Body::from(body))?,
                )
                .await?,
            )
        }
    };
    let response = send(Method::GET, base.into(), cookies[0].clone(), String::new()).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    for (id, version, label, reason) in [
        (typed, 2, "Chat mute", "Typed public reason"),
        (exported, 1, "Jail", "Exported public reason"),
    ] {
        let path = format!("{base}/{id}");
        assert!(html.contains(&path));
        let get = |cookie: String| send(Method::GET, path.clone(), cookie, String::new());
        let post = |cookie: String, form: String| send(Method::POST, path.clone(), cookie, form);
        let appeal =
            |version| format!("_csrf={csrf}&version={version}&action=submit&message=Please+review");
        assert_eq!(
            get(cookies[1].clone()).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            post(cookies[1].clone(), appeal(version)).await?.status(),
            StatusCode::NOT_FOUND
        );
        let response = get(cookies[0].clone()).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let detail = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(detail.contains(reason));
        assert!(detail.contains(label));
        assert_eq!(
            post(
                cookies[0].clone(),
                format!("_csrf={csrf}&version={version}&action=acknowledge")
            )
            .await?
            .status(),
            StatusCode::SEE_OTHER
        );
        if id == typed {
            assert_eq!(
                post(cookies[0].clone(), appeal(version)).await?.status(),
                StatusCode::CONFLICT
            );
        }
        assert_eq!(
            post(cookies[0].clone(), appeal(version + 1))
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        let response = get(cookies[0].clone()).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let detail = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(detail.contains("Appeal submitted"));
        assert!(detail.contains("Acknowledged"));
    }

    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_owner_can_view_acknowledge_and_appeal_character_sanctions()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Method, Request, StatusCode},
    };
    use tower::ServiceExt;

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = test_database(&url).await?;
    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    let csrf = "a".repeat(64);
    let owner_bearer = oteryn_identity::mfa::random_token()?;
    let other_bearer = oteryn_identity::mfa::random_token()?;
    for (id, bearer) in [(owner, &owner_bearer), (other, &other_bearer)] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'fixture','active','en')")
            .bind(id).bind(format!("{id}@example.invalid")).execute(&pool).await?;
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3,(SELECT native_security_generation FROM accounts WHERE id=$2))")
            .bind(oteryn_identity::mfa::digest(bearer)).bind(id).bind(&csrf).execute(&pool).await?;
    }

    let typed = Uuid::now_v7();
    let registered = Uuid::now_v7();
    let character = Uuid::now_v7();
    let start = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
    let end = start + 600_000;
    sqlx::query(
        "INSERT INTO support_enforcement_decisions
        (id,account_id,character_id,profile,revision,local_only,revoked,
         effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
         VALUES($1,$2,$3,'MUTE',1,true,false,$4,$5,1,7,'Typed character decision')",
    )
    .bind(typed)
    .bind(owner)
    .bind(character)
    .bind(start)
    .bind(end)
    .execute(&pool)
    .await?;
    sqlx::query("SELECT support_sanction_export_append($1,$2,$3,2::smallint,7,'Registered character decision',$4,$5,false)")
        .bind(registered).bind(owner).bind(character).bind(start).bind(end).execute(&pool).await?;
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id) VALUES($1,$2)")
        .bind(registered)
        .bind(owner)
        .execute(&pool)
        .await?;

    let origin = "https://portal.test";
    let app = super::super::router_with_appeals(pool.clone(), origin, true);
    let request = |method: Method, path: &str, bearer: &str, body: String| {
        let app = app.clone();
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "portal.test")
            .header("origin", origin)
            .header("cookie", format!("__Host-oteryn_session={bearer}"))
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                3210,
            ))))
            .body(Body::from(body));
        async move { Ok::<_, Box<dyn std::error::Error>>(app.oneshot(req?).await?) }
    };

    let history = "/en/account/sanctions";
    let response = request(Method::GET, history, &owner_bearer, String::new()).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let page = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    for id in [typed, registered] {
        let path = format!("{history}/{id}");
        assert!(page.contains(&path));
        let response = request(Method::GET, &path, &other_bearer, String::new()).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = request(Method::GET, &path, &owner_bearer, String::new()).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let detail = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(detail.contains(r#"name="version" value="1""#));
        assert!(detail.contains(&character.to_string()));

        let post = |bearer: &str, version: i64, action: &str| {
            request(
                Method::POST,
                &path,
                bearer,
                format!("_csrf={csrf}&version={version}&{action}"),
            )
        };
        assert_eq!(
            post(&other_bearer, 1, "action=acknowledge").await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            post(&owner_bearer, 1, "action=acknowledge").await?.status(),
            StatusCode::SEE_OTHER
        );
        if id == typed {
            assert_eq!(
                post(&owner_bearer, 1, "action=submit&message=Stale")
                    .await?
                    .status(),
                StatusCode::CONFLICT
            );
        }
        assert_eq!(
            post(&owner_bearer, 2, "action=submit&message=Please+review")
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        let response = request(Method::GET, &path, &owner_bearer, String::new()).await?;
        let detail = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(detail.contains("Please review"));
    }

    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}
