use super::authority::Authority;
use super::*;

fn test_session(account: Uuid) -> Vec<u8> {
    account.as_bytes().repeat(2)
}

struct ProfileFixture {
    admin: PgPool,
    schema: String,
    pool: PgPool,
    account: Uuid,
    other: Uuid,
    one: Uuid,
    two: Uuid,
    settings: Settings,
}

async fn profile_fixture() -> Result<Option<ProfileFixture>, Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL profile test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(None);
    };
    let admin = sqlx::postgres::PgPoolOptions::new().connect(&url).await?;
    let schema = format!("profile_test_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    for sql in [
        include_str!("../../../../migrations/20261105155256_t03_accounts.sql"),
        include_str!(
            "../../../../migrations/20261105220209_accounts_native_security_generation.sql"
        ),
        include_str!("../../../../migrations/20261105144852_t02_web_sessions.sql"),
        include_str!("../../../../migrations/20261105160001_t22_character_commands.sql"),
        include_str!("../../../../migrations/20261105160020_t23_restore_reconciliation.sql"),
        include_str!("../../../../migrations/20261105145653_t18_account_characters.sql"),
        include_str!("../../../../migrations/20261105231104_t45_profile_preferences.sql"),
        include_str!("../../../../migrations/20261105220226_t09c_privacy.sql"),
        include_str!("../../../../migrations/20261107130001_t45_privacy.up.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&pool).await?;
    }
    sqlx::query("ALTER TABLE web_sessions ADD COLUMN authorization_generation bigint")
        .execute(&pool)
        .await?;
    let account = Uuid::now_v7();
    let other = Uuid::now_v7();
    let one = Uuid::now_v7();
    let two = Uuid::now_v7();
    for id in [account, other] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'test-hash','active','en')").bind(id).bind(format!("profile-{id}@example.invalid")).execute(&pool).await?;
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','fixture',repeat('a',64),1)")
            .bind(test_session(id)).bind(id).execute(&pool).await?;
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'oteryn:character-authority:primary','1','1',1000,$2)").bind(id).bind(vec![0u8;32]).execute(&pool).await?;
    }
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='oteryn:character-authority:primary',complete_through=1000,observed_at=1000 WHERE id=1").execute(&pool).await?;
    for (id, name) in [(one, "Aldric"), (two, "Belric")] {
        sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,$4,'AVAILABLE')").bind(account).bind(id).bind(Uuid::now_v7()).bind(name).execute(&pool).await?;
    }
    sqlx::query("UPDATE accounts SET email_verified_at=now()")
        .execute(&pool)
        .await?;
    let settings = Settings {
        enabled: true,
        environment: oteryn_core::Environment::Testing,
        source_authority: "oteryn:character-authority:primary".into(),
        ..Settings::default()
    };
    Ok(Some(ProfileFixture {
        admin,
        schema,
        pool,
        account,
        other,
        one,
        two,
        settings,
    }))
}

#[tokio::test]
async fn postgres_preferences_ownership_privacy_and_audit() -> Result<(), Box<dyn std::error::Error>>
{
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(ProfileFixture {
        admin,
        schema,
        pool,
        account,
        other,
        one,
        two,
        settings,
    }) = profile_fixture().await?
    else {
        return Ok(());
    };
    let service = Service::new(pool.clone(), settings.clone(), true);
    let off = Service::new(pool.clone(), settings.clone(), false);
    assert_eq!(
        off.edit(account, "Aldric", 1000).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        service.authorize_update(account, "aldric", 1000).await,
        Ok(())
    );
    assert_eq!(
        service.authorize_update(other, "Aldric", 1000).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        service.authorize_update(account, "", 1000).await,
        Err(Error::BadInput)
    );
    assert!(!off.guild_visible(one, true, 1000).await);
    assert_eq!(
        service.edit(other, "Aldric", 1000).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        service
            .update(other, "Aldric", Preferences::default(), 1000)
            .await,
        Err(Error::NotFound)
    );
    assert_eq!(service.edit(account, "", 1000).await, Err(Error::BadInput));
    assert_eq!(
        service
            .update(account, "x", Preferences::default(), 1000)
            .await,
        Err(Error::NotFound)
    );
    assert_eq!(
        service.edit(account, "aldric", 1000).await.map(|v| v.1),
        Ok(Preferences::default())
    );
    assert!(!service.guild_visible(one, true, 1000).await);
    assert!(!service.guild_visible(one, false, 1000).await);
    sqlx::query("INSERT INTO character_profiles(account_id,show_guild,is_main_character) VALUES($1,false,true)").bind(account).execute(&pool).await?;
    assert!(!service.guild_visible(one, true, 1000).await);
    assert!(
        !service
            .edit(account, "Aldric", 1000)
            .await
            .map(|v| v.1.show_guild)
            .unwrap_or(true)
    );
    let selected = Preferences {
        show_guild: true,
        is_main_character: true,
        hidden: false,
        ..Preferences::default()
    };
    assert_eq!(
        service
            .update(account, "Aldric", selected.clone(), 1000)
            .await,
        Ok(())
    );
    assert!(service.guild_visible(one, true, 1000).await);
    assert!(!service.guild_visible(two, true, 1000).await);
    assert_eq!(
        service
            .update(account, "Aldric", selected.clone(), 1000)
            .await,
        Ok(())
    );
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM character_profile_events WHERE event_type='character.main_character_selected'").fetch_one(&pool).await?;
    assert_eq!(count, 1);
    let (a, b) = tokio::join!(
        service.update(account, "Aldric", selected.clone(), 1000),
        service.update(account, "Belric", selected.clone(), 1000)
    );
    assert_eq!(a, Ok(()));
    assert_eq!(b, Ok(()));
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM character_profiles WHERE account_id=$1 AND is_main_character",
    )
    .bind(account)
    .fetch_one(&pool)
    .await?;
    assert_eq!(count, 1);
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM character_profile_events WHERE event_type='character.profile_preferences_updated'").fetch_one(&pool).await?;
    assert_eq!(count, 4);
    // An audit failure rolls the preferences back, rather than publishing an unaudited allow.
    let before = service.edit(account, "Aldric", 1000).await;
    sqlx::query("ALTER TABLE character_profile_events ADD CONSTRAINT profile_test_refuse CHECK (false) NOT VALID").execute(&pool).await?;
    assert_eq!(
        service
            .update(
                account,
                "Aldric",
                Preferences {
                    show_guild: false,
                    is_main_character: false,
                    ..Preferences::default()
                },
                1000
            )
            .await,
        Err(Error::Unavailable)
    );
    assert_eq!(service.edit(account, "Aldric", 1000).await, before);
    sqlx::query("ALTER TABLE character_profile_events DROP CONSTRAINT profile_test_refuse")
        .execute(&pool)
        .await?;
    // A queued publisher cannot replace ownership while this transaction reads it.
    let mut held = service.begin().await.map_err(|_| "profile lock failed")?;
    crate::ownership::shared_restore_fence(&mut held).await?;
    crate::ownership::shared_issuance_fence(&mut held).await?;
    Service::share_feed(&mut held).await?;
    let mut publisher = pool.acquire().await?;
    sqlx::query("SET lock_timeout='100ms'")
        .execute(&mut *publisher)
        .await?;
    let publish = sqlx::query("UPDATE account_character_feed SET updated_at=now() WHERE id=1")
        .execute(&mut *publisher);
    let read = service.owned(&mut held, account, "Aldric", 1000);
    let (publish, read) = tokio::join!(publish, read);
    assert!(publish.is_err());
    assert!(read.is_ok());
    held.commit().await?;
    drop(publisher);
    assert!(!service.guild_visible(one, true, 1100).await);
    assert_eq!(
        service
            .update(account, "Aldric", selected.clone(), 1100)
            .await,
        Err(Error::Unavailable)
    );
    sqlx::query("UPDATE account_character_snapshots SET invalid=true WHERE account_id=$1")
        .bind(account)
        .execute(&pool)
        .await?;
    assert!(!service.guild_visible(one, true, 1000).await);
    assert_eq!(
        service
            .update(account, "Aldric", selected.clone(), 1000)
            .await,
        Err(Error::Unavailable)
    );
    sqlx::query("UPDATE account_character_snapshots SET invalid=false WHERE account_id=$1")
        .bind(account)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Aldric','AVAILABLE')").bind(other).bind(one).bind(Uuid::now_v7()).execute(&pool).await?;
    // Many historical associations must still fail closed with bounded owner results.
    for _ in 0..64 {
        let historical = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'test-hash','active','en')").bind(historical).bind(format!("history-{historical}@example.invalid")).execute(&pool).await?;
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'oteryn:character-authority:primary','1','1',1000,$2)").bind(historical).bind(vec![0u8;32]).execute(&pool).await?;
        sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Aldric','AVAILABLE')").bind(historical).bind(one).bind(Uuid::now_v7()).execute(&pool).await?;
    }
    assert!(service.public_preferences(one, 1000).await.is_none());
    sqlx::query("DELETE FROM accounts WHERE email LIKE 'history-%@example.invalid'")
        .execute(&pool)
        .await?;
    assert!(!service.guild_visible(one, true, 1000).await);
    assert_eq!(
        service.edit(account, "Aldric", 1000).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        service
            .update(account, "Aldric", selected.clone(), 1000)
            .await,
        Err(Error::NotFound)
    );
    sqlx::query("DELETE FROM account_characters WHERE account_id=$1")
        .bind(other)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(account)
        .execute(&pool)
        .await?;
    assert_eq!(
        service.authorize_update(account, "Aldric", 1000).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        service
            .update(account, "Aldric", selected.clone(), 1000)
            .await,
        Err(Error::NotFound)
    );
    assert!(!service.guild_visible(one, true, 1000).await);
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(account)
        .execute(&pool)
        .await?;
    // Current hidden and individual switches override every previous allow.
    assert!(
        service
            .public_preferences(Uuid::now_v7(), 1000)
            .await
            .is_none()
    );
    let mut switches = selected.clone();
    switches.show_status = true;
    switches.show_account = true;
    switches.show_deaths = true;
    switches.show_skills = true;
    switches.show_house = true;
    switches.show_kills = true;
    switches.show_online_time = true;
    switches.comment = "<script>escaped on render</script>".into();
    assert_eq!(
        service
            .update(account, "Aldric", switches.clone(), 1000)
            .await,
        Ok(())
    );
    let p = service
        .public_preferences(one, 1000)
        .await
        .ok_or("missing saved policy")?;
    assert!(p.show_deaths && p.show_skills && p.show_house && p.show_kills);
    assert!(!p.show_status && !p.show_account && !p.show_online_time);
    assert_eq!(p.comment, switches.comment);
    switches.hidden = true;
    assert_eq!(
        service
            .update(account, "Aldric", switches.clone(), 1000)
            .await,
        Ok(())
    );
    assert!(!service.guild_visible(one, true, 1000).await);
    switches.hidden = false;
    switches.show_guild = false;
    switches.show_deaths = false;
    assert_eq!(
        service
            .update(account, "Aldric", switches.clone(), 1000)
            .await,
        Ok(())
    );
    assert!(!service.guild_visible(one, true, 1000).await);
    assert!(
        !service
            .public_preferences(one, 1000)
            .await
            .ok_or("missing policy")?
            .show_deaths
    );
    let (_, stale_form) = service
        .edit(account, "Belric", 1000)
        .await
        .map_err(|error| format!("edit Belric: {error:?}"))?;
    assert!(!stale_form.hide_all_characters);
    switches.hide_all_characters = true;
    assert_eq!(
        service
            .update(account, "Aldric", switches.clone(), 1000)
            .await,
        Ok(())
    );
    assert!(
        service
            .public_preferences(two, 1000)
            .await
            .ok_or("missing second policy")?
            .hidden
    );
    let body = format!(
        "baseline={}&rendered_hide_all_characters={}&comment=Saved+from+an+older+form",
        stale_form.baseline(),
        u8::from(stale_form.hide_all_characters)
    );
    http::save_form(
        &service,
        account,
        "Belric",
        body.as_bytes(),
        1000,
        &test_session(account),
    )
    .await
    .map_err(|error| format!("save Belric form: {error:?}"))?;
    let (_, saved) = service
        .edit(account, "Belric", 1000)
        .await
        .map_err(|error| format!("edit Belric: {error:?}"))?;
    assert_eq!(saved.comment, "Saved from an older form");
    assert!(
        saved.hide_all_characters,
        "stale character save cleared the account-wide hide"
    );
    assert_eq!(
        http::save_form(
            &service,
            account,
            "Belric",
            b"comment=Legacy+form",
            1000,
            &test_session(account)
        )
        .await,
        Err(Error::Conflict)
    );
    assert_eq!(
        http::save_form(
            &service,
            account,
            "Belric",
            body.as_bytes(),
            1000,
            &test_session(account)
        )
        .await,
        Err(Error::Conflict),
        "a stale form cannot overwrite the character settings"
    );
    for (body, expected) in [
        ("rendered_hide_all_characters=1", false),
        ("rendered_hide_all_characters=0&hide_all_characters=1", true),
    ] {
        let (_, latest) = service
            .edit(account, "Belric", 1000)
            .await
            .map_err(|error| format!("edit Belric: {error:?}"))?;
        let body = format!("baseline={}&{body}", latest.baseline());
        http::save_form(
            &service,
            account,
            "Belric",
            body.as_bytes(),
            1000,
            &test_session(account),
        )
        .await
        .map_err(|error| format!("save Belric form: {error:?}"))?;
        let (_, saved) = service
            .edit(account, "Belric", 1000)
            .await
            .map_err(|error| format!("edit Belric: {error:?}"))?;
        assert_eq!(saved.hide_all_characters, expected);
    }
    switches.comment = "a".repeat(501);
    assert_eq!(
        service
            .update(account, "Aldric", switches.clone(), 1000)
            .await,
        Err(Error::BadInput)
    );
    // A shared account budget is serialized by the account lock, across characters.
    let used:i64=sqlx::query_scalar("SELECT count(*) FROM character_profile_events WHERE account_id=$1 AND event_type='character.profile_preferences_updated'").bind(account).fetch_one(&pool).await?;
    for _ in used..30 {
        sqlx::query("INSERT INTO character_profile_events(account_id,event_type) VALUES($1,'character.profile_preferences_updated')").bind(account).execute(&pool).await?;
    }
    assert_eq!(
        service
            .update(account, "Aldric", selected.clone(), 1000)
            .await,
        Err(Error::RateLimited)
    );
    sqlx::query("DELETE FROM account_characters WHERE account_id=$1 AND character_id=$2")
        .bind(account)
        .bind(one)
        .execute(&pool)
        .await?;
    assert_eq!(
        service
            .update(account, "Aldric", selected.clone(), 1000)
            .await,
        Err(Error::NotFound)
    );
    assert!(service.public_preferences(one, 1000).await.is_none());
    sqlx::query("DELETE FROM accounts WHERE id=$1")
        .bind(account)
        .execute(&pool)
        .await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM character_profiles")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    eprintln!(
        "postgres_preferences_ownership_privacy_and_audit duration={:?}",
        started.elapsed()
    );
    Ok(())
}

/// r4 profdeadlock: termination finalization locks the account row and then the
/// feed (`game_closure` proof). A profile edit must take the same order, or it
/// holds the feed share lock while waiting for the account and the two deadlock.
#[tokio::test]
async fn postgres_profile_takes_account_before_feed_like_termination()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL profile test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let admin = sqlx::postgres::PgPoolOptions::new().connect(&url).await?;
    let schema = format!("profile_test_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    for sql in [
        include_str!("../../../../migrations/20261105155256_t03_accounts.sql"),
        include_str!("../../../../migrations/20261105160001_t22_character_commands.sql"),
        include_str!("../../../../migrations/20261105160020_t23_restore_reconciliation.sql"),
        include_str!("../../../../migrations/20261105145653_t18_account_characters.sql"),
        include_str!("../../../../migrations/20261105231104_t45_profile_preferences.sql"),
        include_str!("../../../../migrations/20261105220226_t09c_privacy.sql"),
        include_str!("../../../../migrations/20261107130001_t45_privacy.up.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&pool).await?;
    }
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'test-hash','active','en',now())").bind(account).bind(format!("profile-{account}@example.invalid")).execute(&pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'oteryn:character-authority:primary','1','1',1000,$2)").bind(account).bind(vec![0u8;32]).execute(&pool).await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='oteryn:character-authority:primary',complete_through=1000,observed_at=1000 WHERE id=1").execute(&pool).await?;
    let character = Uuid::now_v7();
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Aldric','AVAILABLE')").bind(account).bind(character).bind(Uuid::now_v7()).execute(&pool).await?;
    let settings = Settings {
        enabled: true,
        environment: oteryn_core::Environment::Testing,
        source_authority: "oteryn:character-authority:primary".into(),
        ..Settings::default()
    };
    let service = Service::new(pool.clone(), settings, true);

    sqlx::query("INSERT INTO character_profiles(account_id,character_id,is_main_character) VALUES($1,$2,true)").bind(account).bind(character).execute(&pool).await?;
    for op in ["edit", "update", "main", "public"] {
        let run = |service: Service| async move {
            match op {
                "edit" => service.edit(account, "Aldric", 1000).await.is_ok(),
                "update" => {
                    let value = Preferences {
                        is_main_character: true,
                        ..Preferences::default()
                    };
                    let account_hide = Some(value.hide_all_characters);
                    service
                        .save(
                            account,
                            "Aldric",
                            value,
                            1000,
                            SaveConditions {
                                account_hide,
                                ..SaveConditions::default()
                            },
                        )
                        .await
                        .is_ok()
                }
                "main" => service.main_character(account, 1000).await == Some(character),
                _ => service.public_preferences(character, 1000).await.is_some(),
            }
        };
        assert!(run(service.clone()).await, "{op} fails without contention");
        // Termination order: account row first.
        let mut closing = pool.begin().await?;
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *closing)
            .await?;
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(account)
            .execute(&mut *closing)
            .await?;
        let task = tokio::spawn(run(service.clone()));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                )
                .bind(holder)
                .fetch_one(&admin)
                .await?;
                if waiting {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| format!("{op} never waited on the account row"))??;
        // Then the feed, as game_closure's proof does before finalizing.
        let feed = sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR UPDATE")
            .execute(&mut *closing)
            .await;
        closing.commit().await?;
        let done = task.await?;
        assert!(
            feed.is_ok(),
            "termination lost its feed lock to {op}: {feed:?}"
        );
        assert!(done, "{op} deadlocked against termination");
    }
    // A held account row lock sheds the preference save within the mutation budget
    // instead of waiting for the holder.
    let mut holding = pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *holding)
        .await?;
    let started = std::time::Instant::now();
    let shed = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        service.update(account, "Aldric", Preferences::default(), 1000),
    )
    .await
    .map_err(|_| "profile update waited past the mutation budget")?;
    assert!(matches!(shed, Err(Error::Unavailable)), "{shed:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    holding.rollback().await?;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
async fn authorization_times_out_behind_a_locked_feed() -> Result<(), Box<dyn std::error::Error>> {
    let Some(ProfileFixture {
        admin,
        schema,
        pool,
        account,
        settings,
        ..
    }) = profile_fixture().await?
    else {
        return Ok(());
    };
    let service = Service::new(pool.clone(), settings, true);
    assert_eq!(
        service.authorize_update(account, "Aldric", 1000).await,
        Ok(())
    );
    let mut publisher = pool.begin().await?;
    sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR UPDATE")
        .execute(&mut *publisher)
        .await?;
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_secs(8),
            service.authorize_update(account, "Aldric", 1000),
        )
        .await?,
        Err(Error::Unavailable)
    );
    publisher.commit().await?;
    assert_eq!(
        service.authorize_update(account, "Aldric", 1000).await,
        Ok(())
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

async fn wait_for_profile_lock(
    pool: &PgPool,
    holder: i32,
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

async fn profile_form(
    service: &Service,
    account: Uuid,
    name: &str,
    fields: &str,
) -> Result<String, String> {
    let (_, preferences) = service
        .edit(account, name, 1000)
        .await
        .map_err(|error| format!("load profile form: {error:?}"))?;
    Ok(format!("baseline={}&{fields}", preferences.baseline()))
}

#[tokio::test]
async fn postgres_owner_form_round_trips_profile_fields_and_refuses_foreign_edit()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(ProfileFixture {
        admin,
        schema,
        pool,
        account,
        other,
        settings,
        ..
    }) = profile_fixture().await?
    else {
        return Ok(());
    };
    let service = Service::new(pool.clone(), settings, true);
    let fields = "comment=Owner+comment&show_guild=1&is_main_character=1&show_account=1&show_status=1&show_house=1&show_skills=1&show_deaths=1&show_kills=1&show_online_time=1";
    let form = profile_form(&service, account, "Aldric", fields).await?;
    assert_eq!(
        http::save_form(
            &service,
            account,
            "Aldric",
            form.as_bytes(),
            1000,
            &test_session(account)
        )
        .await,
        Ok(())
    );
    let expected = Preferences {
        comment: "Owner comment".into(),
        hidden: false,
        show_guild: true,
        is_main_character: true,
        show_account: true,
        show_status: true,
        show_house: true,
        show_skills: true,
        show_deaths: true,
        show_kills: true,
        show_online_time: true,
        hide_all_characters: false,
    };
    assert_eq!(
        service.edit(account, "Aldric", 1000).await,
        Ok(("Aldric".into(), expected.clone()))
    );
    let forged = profile_form(
        &service,
        account,
        "Aldric",
        "hidden=1&comment=Foreign+comment",
    )
    .await?;
    assert_eq!(
        http::save_form(
            &service,
            other,
            "Aldric",
            forged.as_bytes(),
            1000,
            &test_session(other)
        )
        .await,
        Err(Error::NotFound)
    );
    assert_eq!(
        service.edit(account, "Aldric", 1000).await,
        Ok(("Aldric".into(), expected))
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_profile_waits_for_restore_before_account_and_issuance()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(ProfileFixture {
        admin,
        schema,
        pool,
        account,
        other,
        settings,
        ..
    }) = profile_fixture().await?
    else {
        return Ok(());
    };
    let service = Service::new(pool.clone(), settings, true);
    let preferences = Preferences {
        comment: "Owned character".into(),
        ..Preferences::default()
    };

    let mut disposition_locks = Vec::new();
    for save in [false, true] {
        let mut disposition = pool.begin().await?;
        sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
            .execute(&mut *disposition)
            .await?;
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *disposition)
            .await?;
        let request = tokio::spawn({
            let service = service.clone();
            let preferences = preferences.clone();
            async move {
                if save {
                    service.update(account, "Aldric", preferences, 1000).await
                } else {
                    service.edit(account, "Aldric", 1000).await.map(|_| ())
                }
            }
        });
        wait_for_profile_lock(&admin, holder).await?;

        // Probe the same account and issuance locks the disposition takes.
        sqlx::query("SET LOCAL lock_timeout='100ms'")
            .execute(&mut *disposition)
            .await?;
        let staff = sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
            .bind(account)
            .fetch_one(&mut *disposition)
            .await;
        let issuance = if staff.is_ok() {
            sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock(22005160000)")
                .fetch_one(&mut *disposition)
                .await?
        } else {
            false
        };
        disposition.rollback().await?;
        let operation = if save { "save" } else { "edit" };
        assert_eq!(request.await?, Ok(()), "{operation}");
        disposition_locks.push((operation, staff.is_ok(), issuance));
    }
    assert_eq!(
        disposition_locks,
        [("edit", true, true), ("save", true, true)],
        "disposition must lock the staff account and exclusive issuance"
    );

    let refused = Preferences {
        hide_all_characters: true,
        comment: "Refused change".into(),
        ..Preferences::default()
    };
    assert_eq!(
        service.update(other, "Aldric", refused, 1000).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        service.edit(other, "Aldric", 1000).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        service.edit(account, "Aldric", 1000).await,
        Ok(("Aldric".into(), preferences))
    );
    let profiles: Vec<Uuid> = sqlx::query_scalar("SELECT account_id FROM character_profiles")
        .fetch_all(&pool)
        .await?;
    assert_eq!(profiles, [account]);
    let privacy: (bool, i64) = sqlx::query_as(
        "SELECT character_profiles_hidden,privacy_revision FROM accounts WHERE id=$1",
    )
    .bind(other)
    .fetch_one(&pool)
    .await?;
    assert_eq!(privacy, (false, 0));
    let events: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT account_id,event_type FROM character_profile_events")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        events,
        [(account, "character.profile_preferences_updated".into())]
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
async fn public_profile_waits_for_committed_transfer_projection()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(ProfileFixture {
        admin,
        schema,
        pool,
        account: seller,
        other: buyer,
        one: character,
        settings,
        ..
    }) = profile_fixture().await?
    else {
        return Ok(());
    };
    let service = Service::new(pool.clone(), settings, true);
    let authority = Authority {
        service: service.clone(),
    };
    let world: Uuid =
        sqlx::query_scalar("SELECT world_id FROM account_characters WHERE character_id=$1")
            .bind(character)
            .fetch_one(&pool)
            .await?;
    let form = profile_form(&service, seller, "Aldric", "comment=Seller&show_guild=true").await?;
    http::save_form(
        &service,
        seller,
        "Aldric",
        form.as_bytes(),
        1000,
        &test_session(seller),
    )
    .await
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        authority
            .current(character, 1000)
            .await
            .map_err(|e| format!("{e:?}"))?
            .map(|p| p.comment),
        Some("Seller".into())
    );
    assert!(service.guild_visible(character, true, 1000).await);
    assert!(
        authority
            .reference(character, &world.to_string(), "Wrong name", 1000)
            .await
            .map_err(|e| format!("{e:?}"))?
            .is_none()
    );
    let operation = Uuid::now_v7();
    let receipt = format!(
        r#"{{"contract_version":1,"operation":"PublishCharacterCommandReceiptV1","source_authority":"oteryn:character-authority:primary","command":"TransferCharacterOwnership","operation_id":"{operation}","outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":"{character}","from_account_id":"{seller}","to_account_id":"{buyer}","character_revision":"2","projection_epoch":"1","from_projection_revision":"2","to_projection_revision":"3","recovery_generation":"1","decided_at":"1000"}}"#
    );
    sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json,receipt_json,state) VALUES($1,$1,'sale','TransferCharacterOwnership',$2,$3,jsonb_build_object('character_id',$4::uuid)::text,'{}',$5,'TERMINAL')")
        .bind(operation).bind(seller).bind(buyer).bind(character).bind(receipt).execute(&pool).await?;

    assert!(
        authority
            .current(character, 1000)
            .await
            .map_err(|e| format!("{e:?}"))?
            .is_none()
    );
    assert!(
        authority
            .reference(character, &world.to_string(), "Aldric", 1000)
            .await
            .map_err(|e| format!("{e:?}"))?
            .is_none()
    );
    assert!(!service.guild_visible(character, true, 1000).await);

    // A buyer claim left from prior ownership is equally insufficient.
    sqlx::query("UPDATE account_characters SET account_id=$1 WHERE character_id=$2")
        .bind(buyer)
        .bind(character)
        .execute(&pool)
        .await?;
    let form = profile_form(&service, buyer, "Aldric", "comment=Buyer").await?;
    http::save_form(
        &service,
        buyer,
        "Aldric",
        form.as_bytes(),
        1000,
        &test_session(buyer),
    )
    .await
    .map_err(|e| format!("{e:?}"))?;
    assert!(
        authority
            .current(character, 1000)
            .await
            .map_err(|e| format!("{e:?}"))?
            .is_none()
    );
    sqlx::query(
        "UPDATE account_character_snapshots SET projection_revision='3' WHERE account_id=$1",
    )
    .bind(buyer)
    .execute(&pool)
    .await?;
    assert_eq!(
        authority
            .reference(character, &world.to_string(), "Aldric", 1000)
            .await
            .map_err(|e| format!("{e:?}"))?
            .map(|p| p.comment),
        Some("Buyer".into())
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
async fn committed_transfer_blocks_profile_save() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(ProfileFixture {
        admin,
        schema,
        pool,
        account,
        other,
        two: character,
        settings,
        ..
    }) = profile_fixture().await?
    else {
        return Ok(());
    };
    let service = Service::new(pool.clone(), settings, true);
    // Stop the save at its audit write, after the ownership recheck.
    let mut audit_lock = pool.begin().await?;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *audit_lock)
        .await?;
    sqlx::query("LOCK TABLE character_profile_events IN SHARE MODE")
        .execute(&mut *audit_lock)
        .await?;
    let form = profile_form(&service, account, "Belric", "comment=Original").await?;
    let initial = tokio::spawn({
        let service = service.clone();
        async move {
            http::save_form(
                &service,
                account,
                "Belric",
                form.as_bytes(),
                1000,
                &test_session(account),
            )
            .await
        }
    });
    wait_for_profile_lock(&admin, holder).await?;
    let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(22005160000)")
        .fetch_one(&mut *audit_lock)
        .await?;
    assert!(!available, "receipt publication must wait through the save");
    audit_lock.commit().await?;
    initial.await?.map_err(|e| format!("initial save: {e:?}"))?;
    let receipt = serde_json::json!({
        "character_id": character,
        "outcome": "COMMITTED",
        "projection_epoch": "1",
        "from_projection_revision": "2"
    });
    let form = profile_form(&service, account, "Belric", "comment=Changed&hidden=1").await?;
    let mut publication = pool.begin().await?;
    let publisher: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *publication)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
        .execute(&mut *publication)
        .await?;
    sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json,receipt_json,state) VALUES($1,$2,'sale','TransferCharacterOwnership',$3,$4,'{}','{}',$5,'TERMINAL')")
        .bind(Uuid::now_v7()).bind(Uuid::now_v7()).bind(account).bind(other).bind(receipt.to_string()).execute(&mut *publication).await?;
    let update = tokio::spawn(async move {
        http::save_form(
            &service,
            account,
            "Belric",
            form.as_bytes(),
            1000,
            &test_session(account),
        )
        .await
    });
    wait_for_profile_lock(&admin, publisher).await?;
    publication.commit().await?;
    assert_eq!(update.await?, Err(Error::NotFound));
    let stored = sqlx::query_as::<_, (String, bool)>(
        "SELECT comment,hidden FROM character_profiles WHERE account_id=$1 AND character_id=$2",
    )
    .bind(account)
    .bind(character)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, ("Original".to_owned(), false));
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
async fn rejected_transfer_history_allows_profile_edit_and_save()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(ProfileFixture {
        admin,
        schema,
        pool,
        account,
        other,
        one,
        two: character,
        settings,
    }) = profile_fixture().await?
    else {
        return Ok(());
    };
    let service = Service::new(pool.clone(), settings, true);
    let hash = test_session(account);
    let mut tx = pool.begin().await?;
    for n in 0..257 {
        let operation = Uuid::now_v7();
        let receipt = format!(
            r#"{{"contract_version":1,"operation":"PublishCharacterCommandReceiptV1","source_authority":"oteryn:character-authority:primary","command":"TransferCharacterOwnership","operation_id":"{operation}","outcome":"REJECTED","result_code":"CHAR_CMD_CHARACTER_IN_SESSION","recovery_generation":"1","decided_at":"1000"}}"#
        );
        sqlx::query(
            "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json,receipt_json,state)
             VALUES($1,$1,$2,'TransferCharacterOwnership',$3,$4,jsonb_build_object('character_id',$5::uuid)::text,'{}',$6,'TERMINAL')",
        )
        .bind(operation)
        .bind(format!("refused-{n}"))
        .bind(account)
        .bind(other)
        .bind(character)
        .bind(receipt)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    let (name, before) = service
        .edit(account, "Belric", 1000)
        .await
        .map_err(|e| format!("read after 257 refusals: {e:?}"))?;
    assert_eq!(name, "Belric");
    assert!(before.comment.is_empty());
    service
        .authorize_update(account, "Belric", 1000)
        .await
        .map_err(|e| format!("authorize save: {e:?}"))?;
    let form = profile_form(&service, account, "Belric", "comment=Saved").await?;
    http::save_form(&service, account, "Belric", form.as_bytes(), 1000, &hash)
        .await
        .map_err(|e| format!("save after 257 refusals: {e:?}"))?;
    let (_, saved) = service
        .edit(account, "Belric", 1000)
        .await
        .map_err(|e| format!("readback: {e:?}"))?;
    assert_eq!(saved.comment, "Saved");

    let pending = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json)
         VALUES($1,$1,'pending','TransferCharacterOwnership',$2,$3,jsonb_build_object('character_id',$4::uuid)::text,'{}')",
    )
    .bind(pending)
    .bind(account)
    .bind(other)
    .bind(character)
    .execute(&pool)
    .await?;

    assert_eq!(
        service.edit(account, "Belric", 1000).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        service.authorize_update(account, "Belric", 1000).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        http::save_form(&service, account, "Belric", b"comment=Denied", 1000, &hash).await,
        Err(Error::NotFound)
    );

    // A receipt naming a different owner still blocks the stale projection.
    let committed = format!(
        r#"{{"contract_version":1,"operation":"PublishCharacterCommandReceiptV1","source_authority":"oteryn:character-authority:primary","command":"TransferCharacterOwnership","operation_id":"{pending}","outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":"{character}","from_account_id":"{account}","to_account_id":"{other}","character_revision":"2","projection_epoch":"1","from_projection_revision":"1","to_projection_revision":"2","recovery_generation":"1","decided_at":"1000"}}"#
    );
    sqlx::query("UPDATE character_commands SET state='TERMINAL',receipt_json=$2 WHERE id=$1")
        .bind(pending)
        .bind(committed)
        .execute(&pool)
        .await?;

    // Exercise an incomplete refusal on a character with no other transfer.
    sqlx::query(
        "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json,receipt_json,state)
         VALUES($1,$1,'malformed','TransferCharacterOwnership',$2,$3,jsonb_build_object('character_id',$4::uuid)::text,'{}',$5,'TERMINAL')",
    )
    .bind(Uuid::now_v7())
    .bind(account)
    .bind(other)
    .bind(one)
    .bind(r#"{"outcome":"REJECTED","result_code":"CHAR_CMD_CHARACTER_IN_SESSION"}"#)
    .execute(&pool)
    .await?;
    for name in ["Belric", "Aldric"] {
        assert_eq!(
            service.edit(account, name, 1000).await,
            Err(Error::NotFound)
        );
        assert_eq!(
            http::save_form(&service, account, name, b"comment=Denied", 1000, &hash).await,
            Err(Error::NotFound)
        );
    }
    let stored: String = sqlx::query_scalar(
        "SELECT comment FROM character_profiles WHERE account_id=$1 AND character_id=$2",
    )
    .bind(account)
    .bind(character)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, "Saved");
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
async fn revoked_session_cannot_save_character_profile() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let ProfileFixture {
        admin,
        schema,
        pool,
        account,
        settings,
        ..
    } = profile_fixture().await?.ok_or("PostgreSQL required")?;
    let service = Service::new(pool.clone(), settings, true);
    let hash = test_session(account);
    let form = profile_form(&service, account, "Belric", "comment=Before").await?;
    assert_eq!(
        http::save_form(&service, account, "Belric", form.as_bytes(), 1000, &hash).await,
        Ok(())
    );
    assert_eq!(
        http::save_form(&service, account, "Belric", b"hidden=bad", 1000, &hash).await,
        Err(Error::BadInput)
    );
    let form = profile_form(&service, account, "Belric", "comment=After").await?;
    let mut lock = pool.begin().await?;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *lock)
        .await?;
    let save = tokio::spawn({
        let service = service.clone();
        let hash = hash.clone();
        async move { http::save_form(&service, account, "Belric", form.as_bytes(), 1000, &hash).await }
    });
    wait_for_profile_lock(&admin, holder).await?;
    sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
        .bind(hash)
        .execute(&pool)
        .await?;
    lock.commit().await?;
    assert_eq!(save.await?, Err(Error::NotFound));
    let (_, saved) = service
        .edit(account, "Belric", 1000)
        .await
        .map_err(|error| format!("read saved profile: {error:?}"))?;
    assert_eq!(saved.comment, "Before");

    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}
