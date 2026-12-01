use super::*;
use sqlx::postgres::PgPoolOptions;

async fn session(pool: &PgPool, owner: Uuid) -> Result<Vec<u8>, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO web_sessions
            (id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation)
         SELECT sha256(uuid_send(id)),id,now()+interval '1 hour',now()+interval '1 hour','test',
                repeat('a',64),native_security_generation FROM accounts WHERE id=$1 RETURNING id_hash",
    )
    .bind(owner)
    .fetch_one(pool)
    .await
}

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
    let owner_session = session(&pool, owner).await?;
    let other_session = session(&pool, other).await?;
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
        change(
            &pool,
            (other, &other_session),
            active,
            1,
            PlayerAction::Acknowledge
        )
        .await,
        Err(Error::NotFound)
    ));

    for message in ["  ".into(), "x".repeat(4001)] {
        assert!(matches!(
            change(
                &pool,
                (owner, &owner_session),
                active,
                1,
                PlayerAction::Appeal(&message)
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
        change(
            &pool,
            (owner, &owner_session),
            active,
            1,
            PlayerAction::Acknowledge
        ),
        change(
            &pool,
            (owner, &owner_session),
            active,
            1,
            PlayerAction::Acknowledge
        ),
    );
    first?;
    replay?;
    let acknowledged = detail(&pool, owner, active).await?;
    assert!(acknowledged.acknowledged_at.is_some());
    assert_eq!(acknowledged.version, 2);
    assert!(matches!(
        change(
            &pool,
            (owner, &owner_session),
            active,
            1,
            PlayerAction::Appeal("Outdated")
        )
        .await,
        Err(Error::Conflict)
    ));
    change(
        &pool,
        (owner, &owner_session),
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
            (owner, &owner_session),
            active,
            filed.version,
            PlayerAction::Appeal("Another reason")
        )
        .await,
        Err(Error::Conflict)
    ));

    let reason = "🌳".repeat(4000);
    change(
        &pool,
        (owner, &owner_session),
        expired,
        1,
        PlayerAction::Appeal(&reason),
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
            (owner, &owner_session),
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
    let owner_session = session(&pool, owner).await?;
    let other_session = session(&pool, other).await?;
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
        change(
            &pool,
            (other, &other_session),
            sanction,
            1,
            PlayerAction::Acknowledge
        )
        .await,
        Err(Error::NotFound)
    ));

    fn submit(message: &str) -> PlayerAction<'_> {
        PlayerAction::Appeal(message)
    }
    assert!(matches!(
        change(&pool, (owner, &owner_session), sanction, 1, submit("   ")).await,
        Err(Error::Invalid)
    ));
    assert_eq!(detail(&pool, owner, sanction).await?.version, 1);
    change(
        &pool,
        (owner, &owner_session),
        sanction,
        1,
        PlayerAction::Acknowledge,
    )
    .await?;
    assert!(matches!(
        change(
            &pool,
            (owner, &owner_session),
            sanction,
            1,
            submit("Please review")
        )
        .await,
        Err(Error::Conflict)
    ));
    change(
        &pool,
        (owner, &owner_session),
        sanction,
        2,
        submit("Please review"),
    )
    .await?;
    let item = detail(&pool, owner, sanction).await?;
    assert!(item.acknowledged_at.is_some());
    assert_eq!(item.appeal_status, "requested");
    assert_eq!(item.message.as_deref(), Some("Please review"));
    assert!(matches!(
        change(
            &pool,
            (owner, &owner_session),
            sanction,
            3,
            submit("Please review again")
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
