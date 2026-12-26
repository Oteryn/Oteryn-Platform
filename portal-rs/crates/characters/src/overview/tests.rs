use super::*;

fn pool() -> Result<PgPool, sqlx::Error> {
    sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://portal@127.0.0.1:1/unreachable")
}
#[tokio::test]
async fn disabled_anonymous_and_bad_locale() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    assert_eq!(
        show(&pool()?, None, "en", false, Settings::default())
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        show(&pool()?, None, "en", true, Settings::default())
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        show(&pool()?, None, "de", true, Settings::default())
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        show(&pool()?, Some(Uuid::nil()), "en", true, Settings::default())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    Ok(())
}
#[test]
fn translations_and_profile_segments() {
    for lang in ["en", "pl"] {
        assert!(!text(lang, "overview").is_empty());
    }
    for lang in ["en", "pl"] {
        for key in [
            "pending-email",
            "new-sanction",
            "support-reply",
            "notices-unavailable",
            "verified-through",
            "profile-observed",
            "roster-empty",
            "game-history",
            "display-settings",
            "display-name",
            "display-locale",
            "display-unset",
            "display-en",
            "display-pl",
            "display-policy",
            "display-invalid",
            "display-denied",
            "display-save",
            "display-saved",
            "display-back",
        ] {
            assert!(!text(lang, key).is_empty(), "{lang} {key}");
        }
        for code in 0..=5 {
            assert!(
                game::vocation_key(&code.to_string())
                    .is_some_and(|key| !text(lang, key).is_empty())
            );
        }
    }
    assert!(game::vocation_key("255").is_none());
    assert_eq!(parse_limits("8", "16"), Some((8, 16)));
    assert_eq!(parse_limits("0", "16"), None);
    assert_eq!(parse_limits("8", "7"), None);
    assert_eq!(parse_limits("x", "16"), None);
    assert_eq!(segment("A /?<&"), "A%20%2F%3F%3C%26");
}

#[test]
fn postgres_overview_respects_shop_and_profile_flags() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
        return Ok(());
    }
    for (shop, public, preferences, lcfa) in [
        ("false", "false", "true", "true"),
        ("true", "true", "true", "true"),
        ("true", "true", "false", "true"),
        ("true", "true", "true", "false"),
    ] {
        let run = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "overview::tests::postgres_overview_success_and_denial",
            ])
            .env("OTERYN_SHOP_ENABLED", shop)
            .env("PORTAL_PUBLIC_PROFILES_ENABLED", public)
            .env("OTERYN_CHARACTER_PROFILES_ENABLED", preferences)
            .env("OTERYN_LCFA_ENABLED", lcfa)
            .env("OTERYN_ENV", "testing")
            .env(
                "OTERYN_LCFA_SOURCE_AUTHORITY",
                "oteryn:character-authority:primary",
            )
            .output()?;
        assert!(
            run.status.success() && String::from_utf8_lossy(&run.stdout).contains("1 passed;"),
            "overview test failed with shop={shop}, public profiles={public}, \
             preferences={preferences}, LCFA={lcfa}\n{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr),
        );
    }
    Ok(())
}

#[tokio::test]
async fn postgres_overview_success_and_denial() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL overview test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let admin = sqlx::postgres::PgPoolOptions::new().connect(&url).await?;
    let schema = format!("overview_test_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    for sql in [
        include_str!("../../../../migrations/20261105155256_t03_accounts.sql"),
        include_str!("../../../../migrations/20261105220202_t04_login_guard.sql"),
        include_str!("../../../../migrations/20261105160001_t22_character_commands.sql"),
        include_str!("../../../../migrations/20261105220225_t09b_account_terminations.sql"),
        include_str!("../../../../migrations/20261105144852_t02_web_sessions.sql"),
        include_str!("../../../../migrations/20261105220221_t08_sessions.sql"),
        include_str!(
            "../../../../migrations/20261105220209_accounts_native_security_generation.sql"
        ),
        "ALTER TABLE web_sessions ADD COLUMN authorization_generation bigint;",
        include_str!("../../../../migrations/20261105145653_t18_account_characters.sql"),
        include_str!("../../../../migrations/20261124100800_gap-11_player_account_edits.sql"),
        include_str!("../../../../migrations/20261105180000_t24_public_snapshots.sql"),
        include_str!("../../../../migrations/20261105190000_t25_world_registry.sql"),
        include_str!("../../../../migrations/20261115120019_fix_a2-l8_projection_conflicts.sql"),
        include_str!("../../../../migrations/20261105231104_t45_profile_preferences.sql"),
        include_str!("../../../../migrations/20261105220226_t09c_privacy.sql"),
        include_str!("../../../../migrations/20261107130001_t45_privacy.up.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&pool).await?;
    }
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'test-hash','active','en')").bind(id).bind(format!("overview-{id}@example.invalid")).execute(&pool).await?;
    let other = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'test-hash','active','en')")
        .bind(other).bind(format!("overview-{other}@example.invalid")).execute(&pool).await?;
    sqlx::query(
        "INSERT INTO security_events(account_id,kind,created_at) VALUES
                 ($1,'login_succeeded','2026-10-01 12:34:56+00'),
                 ($1,'session_revoked','2026-10-02 12:34:56+00'),
                 ($2,'login_succeeded','2026-10-03 12:34:56+00')",
    )
    .bind(id)
    .bind(other)
    .execute(&pool)
    .await?;
    let response = show(&pool, Some(id), "en", true, Settings::default()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    let body = axum::body::to_bytes(response.into_body(), 65536).await?;
    let html = String::from_utf8(body.to_vec())?;
    assert!(html.contains("Account overview"));
    assert!(html.contains(&text("en", "notices-unavailable")));
    assert!(html.contains("href=\"/en/account/display\""));
    assert!(html.contains("href=\"#native-login\""));
    assert!(html.contains("data-state=\"unavailable\""));
    assert_eq!(
        html.contains("href=\"/en/shop/history\""),
        std::env::var("OTERYN_SHOP_ENABLED").as_deref() == Ok("true")
    );
    assert!(!html.contains("/panel/balance"));
    assert!(html.contains("Unavailable"));
    assert!(!html.contains("test-hash"));
    assert!(html.contains("No closure scheduled"));
    assert!(html.contains("2026-10-01 12:34:56 UTC"));
    assert!(!html.contains("2026-10-02 12:34:56 UTC"));
    assert!(!html.contains("2026-10-03 12:34:56 UTC"));
    display_round_trip(&pool, id, other).await?;
    sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '14 days')")
        .bind(id)
        .execute(&pool)
        .await?;
    let pending = show(&pool, Some(id), "en", true, Settings::default()).await;
    assert_eq!(pending.status(), StatusCode::OK);
    let pending = String::from_utf8(
        axum::body::to_bytes(pending.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(pending.contains("Pending account closure"));
    assert!(pending.contains("href=\"/en/account/privacy/delete\""));
    sqlx::query("DELETE FROM account_terminations WHERE account_id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    let authority = "oteryn:character-authority:primary";
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority=$1,complete_through=EXTRACT(EPOCH FROM now())::bigint,observed_at=EXTRACT(EPOCH FROM now())::bigint WHERE id=1").bind(authority).execute(&pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'1','1',0,$3)").bind(id).bind(authority).bind(vec![0u8;32]).execute(&pool).await?;
    let character = Uuid::now_v7();
    let world = Uuid::now_v7();
    let foreign_world = Uuid::now_v7();
    sqlx::query("INSERT INTO world_status(id,name) VALUES($1,'Amber Reach'),($2,'Foreign World')")
        .bind(world)
        .bind(foreign_world)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Aldric','AVAILABLE')").bind(id).bind(character).bind(world).execute(&pool).await?;
    sqlx::query("UPDATE public_projection_state SET highest_epoch=7 WHERE id=1")
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload)
         VALUES ('character_profile','',true,7,1,floor(extract(epoch FROM now())), jsonb_build_object('source_authority',$1::text)),
                ('character_profile',$2,false,7,2,floor(extract(epoch FROM now())),
                 jsonb_build_object('source_authority',$1::text,'character_id',$2::text,'profile',
                   jsonb_build_array(jsonb_build_object('world_id',$3::text,'name','Aldric','level','412','vocation',4))))",
    ).bind(authority).bind(character.to_string()).bind(world.to_string()).execute(&pool).await?;
    let settings = Settings {
        enabled: true,
        environment: oteryn_core::Environment::Testing,
        source_authority: authority.into(),
        ..Settings::default()
    };
    let visible_profile = Readers {
        public_profile: Some(Arc::new(move |id, name| {
            Box::pin(async move { id == character && name == "Aldric" })
        })),
        ..Default::default()
    };
    let response = load(
        &pool,
        Some(id),
        "en",
        true,
        settings.clone(),
        Some(authority),
        Some(&visible_profile),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains("Aldric"));
    let expected_profile_link = std::env::var("PORTAL_PUBLIC_PROFILES_ENABLED").as_deref()
        == Ok("true")
        && std::env::var("OTERYN_CHARACTER_PROFILES_ENABLED").as_deref() == Ok("true")
        && std::env::var("OTERYN_LCFA_ENABLED").as_deref() == Ok("true")
        && matches!(
            std::env::var("OTERYN_ENV").as_deref(),
            Ok("testing" | "preprod")
        )
        && std::env::var("OTERYN_LCFA_SOURCE_AUTHORITY").is_ok_and(|source| {
            (1..=128).contains(&source.len())
                && source
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        });
    assert_eq!(
        html.contains("href=\"/en/characters/Aldric\""),
        expected_profile_link
    );
    let polish = load(
        &pool,
        Some(id),
        "pl",
        true,
        settings.clone(),
        Some(authority),
        Some(&visible_profile),
    )
    .await;
    assert_eq!(polish.status(), StatusCode::OK);
    let polish = String::from_utf8(
        axum::body::to_bytes(polish.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(polish.contains("Aldric"));
    assert_eq!(
        polish.contains("href=\"/pl/characters/Aldric\""),
        expected_profile_link
    );
    let hidden_profile = Readers {
        public_profile: Some(Arc::new(|_, _| Box::pin(async { false }))),
        ..Default::default()
    };
    let hidden = load(
        &pool,
        Some(id),
        "en",
        true,
        settings.clone(),
        Some(authority),
        Some(&hidden_profile),
    )
    .await;
    let hidden = String::from_utf8(
        axum::body::to_bytes(hidden.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(hidden.contains("Aldric"));
    assert!(!hidden.contains("/en/characters/Aldric"));
    assert!(html.contains("Current game connection"));
    assert!(html.contains("data-roster-verified"));
    assert!(html.contains("<dt>World</dt><dd>Amber Reach</dd>"));
    assert!(!html.contains("Foreign World"));
    assert!(html.contains("<dd>412</dd>"));
    assert!(html.contains("<dd>Paladin</dd>"));
    assert!(html.contains("Profile observed"));
    assert!(
        game::profiles(&pool, other, &settings, authority)
            .await?
            .is_empty()
    );
    assert!(
        game::profiles(&pool, id, &settings, "other-source")
            .await?
            .is_empty()
    );
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Aldric','AVAILABLE')")
        .bind(other).bind(character).bind(world).execute(&pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'1','1',0,$3)")
        .bind(other).bind(authority).bind(vec![0u8;32]).execute(&pool).await?;
    let ambiguous = load(
        &pool,
        Some(id),
        "en",
        true,
        settings.clone(),
        Some(authority),
        None,
    )
    .await;
    let ambiguous = String::from_utf8(
        axum::body::to_bytes(ambiguous.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(ambiguous.contains("Game connection could not be verified"));
    assert!(!ambiguous.contains("Aldric"));
    // Old owner rows survive an epoch advance, but their snapshot is outside the verified cut.
    sqlx::query("UPDATE account_character_feed SET highest_epoch='2',watermark_epoch='2'")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE account_character_snapshots SET projection_epoch='2' WHERE account_id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    let readers = Readers {
        outfit: Some(Arc::new(move |owner, name| {
            Box::pin(async move { owner == id && name == "Aldric" })
        })),
        ..Default::default()
    };
    for (lang, readers) in [("en", Some(&readers)), ("pl", Some(&readers)), ("en", None)] {
        let response = load(
            &pool,
            Some(id),
            lang,
            true,
            settings.clone(),
            Some(authority),
            readers,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains("Aldric"));
        assert!(html.contains("<dd>412</dd>"));
        assert_eq!(
            html.contains(&format!(
                "href=\"/{lang}/account/characters/Aldric/outfit\""
            )),
            readers.is_some()
        );
    }
    assert!(
        game::profiles(&pool, other, &settings, authority)
            .await?
            .is_empty()
    );
    sqlx::query("DELETE FROM account_characters WHERE account_id=$1")
        .bind(other)
        .execute(&pool)
        .await?;
    // A terminal rejection leaves the owner visible, while a committed receipt
    // fences both the seller and a buyer snapshot behind the transfer.
    let operation = Uuid::now_v7();
    let evidence = serde_json::json!({
        "character_id": character, "outcome": "COMMITTED",
        "projection_epoch": "2", "to_projection_revision": "6", "character_revision": "8"
    });
    sqlx::query(
        r#"INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,
            target_account_id,binding_json,intent_json,receipt_json,state)
         VALUES($1,$1,'overview-transfer','TransferCharacterOwnership',$2,$3,
                jsonb_build_object('character_id',$4::uuid)::text,'{}','{"outcome":"REJECTED"}','TERMINAL')"#,
    ).bind(operation).bind(id).bind(other).bind(character).execute(&pool).await?;
    let projection = Projection::new(
        pool.clone(),
        settings.clone(),
        Arc::new(Accounts(pool.clone())),
    );
    let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
    let seller = AccountId::parse(&id.to_string())?;
    let buyer = AccountId::parse(&other.to_string())?;
    assert_eq!(
        projection
            .list_unique_characters(seller, now)
            .await?
            .characters
            .len(),
        1
    );
    sqlx::query("UPDATE character_commands SET receipt_json=$2 WHERE id=$1")
        .bind(operation)
        .bind(evidence.to_string())
        .execute(&pool)
        .await?;
    let sold = load(
        &pool,
        Some(id),
        "en",
        true,
        settings.clone(),
        Some(authority),
        None,
    )
    .await;
    let sold = String::from_utf8(
        axum::body::to_bytes(sold.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(!sold.contains("Aldric"));
    sqlx::query("DELETE FROM account_characters WHERE account_id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE account_character_snapshots SET projection_epoch='2',projection_revision='5' WHERE account_id=$1")
        .bind(other).execute(&pool).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Aldric','AVAILABLE')")
        .bind(other).bind(character).bind(world).execute(&pool).await?;
    assert!(
        projection
            .list_unique_characters(buyer, now)
            .await?
            .characters
            .is_empty()
    );
    sqlx::query(
        "UPDATE account_character_snapshots SET projection_revision='6' WHERE account_id=$1",
    )
    .bind(other)
    .execute(&pool)
    .await?;
    assert_eq!(
        projection
            .list_unique_characters(buyer, now)
            .await?
            .characters
            .len(),
        1
    );

    // Continue the existing projection tests with their original owner fixture.
    sqlx::query("DELETE FROM character_commands WHERE id=$1")
        .bind(operation)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM account_characters WHERE account_id=$1")
        .bind(other)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Aldric','AVAILABLE')")
        .bind(id).bind(character).bind(world).execute(&pool).await?;
    sqlx::query("UPDATE public_snapshots SET payload=jsonb_set(payload,'{profile,0,world_id}',to_jsonb($1::text)) WHERE NOT is_watermark")
        .bind(foreign_world.to_string())
        .execute(&pool)
        .await?;
    let mismatched = load(
        &pool,
        Some(id),
        "pl",
        true,
        settings.clone(),
        Some(authority),
        None,
    )
    .await;
    let mismatched = String::from_utf8(
        axum::body::to_bytes(mismatched.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(mismatched.contains("<dt>Świat</dt><dd>Amber Reach</dd>"));
    assert!(!mismatched.contains("Foreign World"));
    assert!(!mismatched.contains("<dd>412</dd>"));
    sqlx::query("UPDATE public_snapshots SET payload=jsonb_set(payload,'{profile,0,world_id}',to_jsonb($1::text)) WHERE NOT is_watermark")
        .bind(world.to_string())
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE public_snapshots SET watermark=0 WHERE NOT is_watermark")
        .execute(&pool)
        .await?;
    assert!(
        game::profiles(&pool, id, &settings, authority)
            .await?
            .is_empty()
    );
    let stale_profile = load(
        &pool,
        Some(id),
        "en",
        true,
        settings.clone(),
        Some(authority),
        None,
    )
    .await;
    let stale_profile = String::from_utf8(
        axum::body::to_bytes(stale_profile.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(stale_profile.contains("data-roster-verified"));
    assert!(stale_profile.contains("<dt>Level</dt><dd>Unavailable</dd>"));
    assert!(!stale_profile.contains("Profile observed"));
    sqlx::query("UPDATE public_snapshots SET watermark=watermark_source.stamp FROM (SELECT floor(extract(epoch FROM now())) - 40 AS stamp) AS watermark_source WHERE NOT is_watermark")
        .execute(&pool)
        .await?;
    let stale_profile = load(
        &pool,
        Some(id),
        "en",
        true,
        settings.clone(),
        Some(authority),
        None,
    )
    .await;
    let html = axum::body::to_bytes(stale_profile.into_body(), 65536).await?;
    let html = std::str::from_utf8(&html)?;
    assert!(html.contains("<dt>Last profile update</dt><dd>"));
    assert!(html.contains("<dt>Level</dt><dd>Unavailable</dd>"));
    assert!(!html.contains("<dd>412</dd>"));
    sqlx::query("UPDATE account_character_feed SET complete_through=1793404800 WHERE id=1")
        .execute(&pool)
        .await?;
    let expired = load(
        &pool,
        Some(id),
        "pl",
        true,
        settings.clone(),
        Some(authority),
        None,
    )
    .await;
    let expired = String::from_utf8(
        axum::body::to_bytes(expired.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(expired.contains("nieaktualne"));
    assert!(expired.contains("data-roster-verified"));
    assert!(expired.contains("2026-10-31 00:00:00 UTC"));
    assert!(!expired.contains("Aldric"));
    assert!(!expired.contains("Amber Reach"));
    sqlx::query("UPDATE account_character_feed SET complete_through=0 WHERE id=1")
        .execute(&pool)
        .await?;
    let response = show(&pool, Some(id), "pl", true, settings).await;
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(!html.contains("Aldric"));
    assert!(html.contains("nieaktualne"));
    assert!(!html.contains("data-roster-verified"));
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    assert_eq!(
        show(&pool, Some(id), "en", true, Settings::default())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("DELETE FROM security_events WHERE account_id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM account_privacy_events WHERE account_id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM accounts WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    assert_eq!(
        show(&pool, Some(id), "en", true, Settings::default())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
async fn audit_a210_postgres_overview_main_selection_and_removed_ownership()
-> Result<(), Box<dyn std::error::Error>> {
    // Isolate the feature flag from other tests without mutating process globals.
    if std::env::var("OTERYN_CHARACTER_PROFILES_ENABLED").as_deref() != Ok("true") {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "overview::tests::audit_a210_postgres_overview_main_selection_and_removed_ownership",
                "--nocapture",
            ])
            .env("OTERYN_CHARACTER_PROFILES_ENABLED", "true")
            .env("OTERYN_ACCOUNT_OVERVIEW_ENABLED", "true")
            .env("OTERYN_LCFA_ENABLED", "true")
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_LCFA_SOURCE_AUTHORITY", "oteryn:character-authority:primary")
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    // The re-exec launcher must not retain the child fixture's guard.
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL profile test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let admin = sqlx::postgres::PgPoolOptions::new().connect(&url).await?;
    let schema = format!("overview_main_{}", Uuid::now_v7().simple());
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
        include_str!("../../../../migrations/20261105220202_t04_login_guard.sql"),
        include_str!("../../../../migrations/20261105220225_t09b_account_terminations.sql"),
        include_str!("../../../../migrations/20261105160001_t22_character_commands.sql"),
        include_str!("../../../../migrations/20261105160020_t23_restore_reconciliation.sql"),
        include_str!("../../../../migrations/20261105145653_t18_account_characters.sql"),
        include_str!("../../../../migrations/20261105231104_t45_profile_preferences.sql"),
        include_str!("../../../../migrations/20261105220226_t09c_privacy.sql"),
        include_str!("../../../../migrations/20261107130001_t45_privacy.up.sql"),
        include_str!("../../../../migrations/20261124100800_gap-11_player_account_edits.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&pool).await?;
    }
    let account = Uuid::now_v7();
    let other = Uuid::now_v7();
    let one = Uuid::now_v7();
    let two = Uuid::now_v7();
    for id in [account, other] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'test-hash','active','en')").bind(id).bind(format!("profile-{id}@example.invalid")).execute(&pool).await?;
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'oteryn:character-authority:primary','1','1',1000,$2)").bind(id).bind(vec![0u8;32]).execute(&pool).await?;
    }
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='oteryn:character-authority:primary',complete_through=1000,observed_at=1000 WHERE id=1").execute(&pool).await?;
    for (id, name) in [(one, "Aldric"), (two, "Belric")] {
        let world = Uuid::now_v7();
        seed_creation(&pool, account, id, world).await?;
        sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,$4,'AVAILABLE')").bind(account).bind(id).bind(world).bind(name).execute(&pool).await?;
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

    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    sqlx::query("UPDATE account_character_feed SET complete_through=$1,observed_at=$1 WHERE id=1")
        .bind(now)
        .execute(&pool)
        .await?;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105144852_t02_web_sessions.sql"
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105220221_t08_sessions.sql"
    ))
    .execute(&pool)
    .await?;
    let token = "d".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES ($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day')")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind("e".repeat(64)).execute(&pool).await?;
    let app = oteryn_web::router(oteryn_web::AppState { db: pool.clone() }, "static");
    let request = |path: &str| {
        axum::http::Request::get(path)
            .header("accept-language", "en")
            .header("cookie", format!("__Host-oteryn_session={token}"))
            .body(axum::body::Body::empty())
    };
    let belric_profile = "/en/account/characters/Belric/profile";
    let service = crate::profile::Service::new(pool.clone(), settings.clone(), true);
    service
        .update(
            account,
            "Aldric",
            crate::profile::Preferences {
                is_main_character: true,
                ..Default::default()
            },
            now,
        )
        .await
        .map_err(|_| "selection failed")?;
    for removed in [false, true] {
        if removed {
            sqlx::query("DELETE FROM account_characters WHERE account_id=$1 AND character_id=$2")
                .bind(account)
                .bind(one)
                .execute(&pool)
                .await?;
        }
        let response = app.clone().oneshot(request("/account")?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await?
                .to_vec(),
        )?;
        assert_eq!(
            html.matches("data-main-character").count(),
            usize::from(!removed)
        );
        assert!(html.contains(belric_profile));
        assert_eq!(
            html.contains("/en/account/characters/Aldric/profile"),
            !removed
        );
    }
    assert_eq!(
        app.clone()
            .oneshot(request(belric_profile)?)
            .await?
            .status(),
        StatusCode::OK
    );

    // Issuance records a pending transfer before reconciliation updates the roster.
    sqlx::query(
        "INSERT INTO character_commands
         (id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json)
         VALUES ($1,$1,'overview-transfer','TransferCharacterOwnership',$2,$3,
                 jsonb_build_object('character_id',$4::uuid)::text,'{}')",
    )
    .bind(Uuid::now_v7())
    .bind(account)
    .bind(other)
    .bind(two)
    .execute(&pool)
    .await?;
    assert_eq!(
        app.clone()
            .oneshot(request(belric_profile)?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let response = app.oneshot(request("/account")?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains("data-roster-verified"));
    assert!(html.contains("Belric"));
    assert!(
        !html.contains(belric_profile),
        "a pending transfer must hide the profile edit link"
    );

    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    eprintln!(
        "audit_a210_postgres_overview_main_selection_and_removed_ownership duration={:?}",
        started.elapsed()
    );
    Ok(())
}

async fn display_round_trip(
    pool: &PgPool,
    owner: Uuid,
    other: Uuid,
) -> Result<(), Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    let token = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("UPDATE accounts SET email_verified_at=now() WHERE id=$1")
        .bind(owner)
        .execute(pool)
        .await?;
    let hash = Sha256::digest(token.as_bytes()).to_vec();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,id,$3,'test',now()+interval '30 minutes',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2")
        .bind(&hash).bind(owner).bind(&csrf).execute(pool).await?;
    let app = oteryn_web::router(oteryn_web::AppState { db: pool.clone() }, "static");
    let href = "/en/account/display";
    let cookie = format!("__Host-oteryn_session={token}");
    let request = |body| {
        Request::post(href)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
    };
    let anonymous = app
        .clone()
        .oneshot(Request::get(href).body(Body::empty())?)
        .await?;
    assert_eq!(anonymous.status(), StatusCode::SEE_OTHER);
    let initial = app
        .clone()
        .oneshot(
            Request::get(href)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(initial.status(), StatusCode::OK);
    let baseline = |html: &str| -> Result<String, Box<dyn std::error::Error>> {
        Ok(html
            .split_once("name=\"baseline\" value=\"")
            .ok_or("missing baseline")?
            .1
            .split_once('"')
            .ok_or("invalid baseline")?
            .0
            .to_owned())
    };
    let initial = axum::body::to_bytes(initial.into_body(), 65536).await?;
    let original = baseline(std::str::from_utf8(&initial)?)?;
    // Pause the locale edit at its final write, after the transaction holds
    // the session row. Expiry can pass while that row is locked.
    sqlx::raw_sql(
        "CREATE FUNCTION wait_for_display_test() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_advisory_xact_lock(1888);
             RETURN NEW;
         END $$;
         CREATE TRIGGER wait_for_display_test BEFORE INSERT ON account_privacy_events
         FOR EACH ROW EXECUTE FUNCTION wait_for_display_test();",
    )
    .execute(pool)
    .await?;
    let mut blocker = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(1888)")
        .execute(&mut *blocker)
        .await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("UPDATE web_sessions SET absolute_expires_at=clock_timestamp()+interval '1 second' WHERE id_hash=$1")
        .bind(&hash)
        .execute(pool)
        .await?;
    let pending = tokio::spawn(app.clone().oneshot(request(format!(
        "_csrf={csrf}&baseline={original}&display_name=Expired&locale=pl"
    ))?));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let expired_while_waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))
                 AND EXISTS (SELECT 1 FROM web_sessions WHERE id_hash=$2 AND absolute_expires_at<=clock_timestamp())",
            )
            .bind(pid)
            .bind(&hash)
            .fetch_one(pool)
            .await?;
            if expired_while_waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    blocker.rollback().await?;
    assert_eq!(pending.await??.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        sqlx::query_as::<_, (String, String, i64)>(
            "SELECT display_name,locale,privacy_revision FROM accounts WHERE id=$1",
        )
        .bind(owner)
        .fetch_one(pool)
        .await?,
        (String::new(), "en".into(), 0)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM account_privacy_events WHERE account_id=$1"
        )
        .bind(owner)
        .fetch_one(pool)
        .await?,
        0
    );
    sqlx::query(
        "UPDATE web_sessions SET absolute_expires_at=now()+interval '1 day', idle_expires_at=now()+interval '30 minutes' WHERE id_hash=$1",
    )
    .bind(&hash)
    .execute(pool)
    .await?;

    let saved = app
        .clone()
        .oneshot(request(format!(
            "_csrf={csrf}&baseline={original}&display_name=%20%3Cb%3EAlias%3C%2Fb%3E%20&locale=pl"
        ))?)
        .await?;
    assert_eq!(saved.status(), StatusCode::OK);
    let confirmed = String::from_utf8(
        axum::body::to_bytes(saved.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(confirmed.contains("Display settings saved."));
    assert!(confirmed.contains("value=\"pl\" selected"));
    let stale = app
        .clone()
        .oneshot(request(format!(
            "_csrf={csrf}&baseline={original}&display_name=Stale&locale=en"
        ))?)
        .await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let stale = axum::body::to_bytes(stale.into_body(), 65536).await?;
    assert!(std::str::from_utf8(&stale)?.contains("value=\"pl\" selected"));
    let latest = baseline(&confirmed)?;
    let current = app
        .clone()
        .oneshot(
            Request::get(format!("{href}?saved=1"))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    let html = String::from_utf8(
        axum::body::to_bytes(current.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(!html.contains("Display settings saved."));
    assert!(!html.contains("<b>Alias</b>"));
    assert!(html.contains("Alias"));
    assert!(html.contains("value=\"pl\" selected"));
    let read = |id| {
        sqlx::query_as::<_, (String, String, i64)>(
            "SELECT display_name,locale,privacy_revision FROM accounts WHERE id=$1",
        )
        .bind(id)
        .fetch_one(pool)
    };
    assert_eq!(read(owner).await?, ("<b>Alias</b>".into(), "pl".into(), 1));
    assert_eq!(read(other).await?, (String::new(), "en".into(), 0));
    assert_eq!(
        app.clone()
            .oneshot(request("display_name=No&locale=en".into())?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    for form in [
        format!("_csrf={csrf}&display_name={}&locale=en", "x".repeat(81)),
        format!("_csrf={csrf}&display_name=Invalid&locale=de"),
        format!("_csrf={csrf}&display_name=Invalid%00&locale=en"),
        format!("_csrf={csrf}&display_name=One&display_name=Two&locale=en"),
        format!("_csrf={csrf}&display_name=Invalid&locale=en&account_id={other}"),
    ] {
        let response = app.clone().oneshot(request(form)?).await?;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let html = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains(r#"<p role="alert">Enter a display name"#));
        assert!(html.contains(r#"<form method="post" action="/en/account/display""#));
    }
    sqlx::query("ALTER TABLE account_privacy_events ADD CHECK (revision < 2)")
        .execute(pool)
        .await?;
    let failed = app
        .clone()
        .oneshot(request(format!(
            "_csrf={csrf}&baseline={latest}&display_name=Changed&locale=en"
        ))?)
        .await?;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(read(owner).await?, ("<b>Alias</b>".into(), "pl".into(), 1));
    sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '14 days')")
        .bind(owner).execute(pool).await?;
    let refused = app
        .oneshot(request(format!(
            "_csrf={csrf}&baseline={latest}&display_name=Refused&locale=en"
        ))?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(read(owner).await?, ("<b>Alias</b>".into(), "pl".into(), 1));
    sqlx::query("DELETE FROM account_terminations WHERE account_id=$1")
        .bind(owner)
        .execute(pool)
        .await?;
    Ok(())
}

async fn seed_creation(
    pool: &PgPool,
    id: Uuid,
    character: Uuid,
    world: Uuid,
) -> Result<(), Box<dyn std::error::Error>> {
    let create = Uuid::now_v7();
    let mut created: serde_json::Value =
        serde_json::from_str(include_str!("../commands/fixtures/create-receipt.json"))?;
    created["operation_id"] = serde_json::json!(create);
    created["account_id"] = serde_json::json!(id);
    created["character_id"] = serde_json::json!(character);
    created["world_id"] = serde_json::json!(world);
    created["projection_revision"] = serde_json::json!("1");
    sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json,receipt_json,state) VALUES($1,$1,$2,'CreateCharacter',$3,'{}','',$4,'TERMINAL')")
        .bind(create).bind(create.to_string()).bind(id).bind(created.to_string()).execute(pool).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_owner_notices_follow_visibility_and_clearing()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let admin = PgPool::connect(&url).await?;
    let schema = format!("overview_notices_{}", Uuid::now_v7().simple());
    oteryn_db::test_support::create_fixture_schema(&admin, &schema).await?;
    let search = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search = search.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    for account in [owner, other] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$2,'test','active',now(),'en')")
            .bind(account).bind(format!("{account}@example.test")).execute(&pool).await?;
    }
    sqlx::query("INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until)
        SELECT id,'primary',email,'next@example.test',sha256(convert_to(email,'UTF8')),sha256(convert_to('revert-'||email,'UTF8')),false,now(),now()+interval '2 days',now()+interval '3 days' FROM accounts WHERE id=$1")
        .bind(owner).execute(&pool).await?;
    let ticket: Uuid = sqlx::query_scalar("INSERT INTO tickets(account_id,request_key,category,subject,unread_reply) VALUES($1,$2,'account','Private subject',true) RETURNING id")
        .bind(owner).bind(Uuid::now_v7()).fetch_one(&pool).await?;
    let sanction: Uuid = sqlx::query_scalar("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by)
        VALUES($1,'warning','active','Private reason',now(),now()+interval '1 day',$2) RETURNING id")
        .bind(owner).bind(other).fetch_one(&pool).await?;
    for lang in ["en", "pl"] {
        let notices = notices::load(&pool, owner, lang, true, true).await;
        assert!(!notices.unavailable);
        assert_eq!(notices.links.len(), 3);
        for path in [
            "account/security/email".to_owned(),
            format!("support/tickets/{ticket}"),
            format!("account/sanctions/{sanction}"),
        ] {
            assert!(
                notices
                    .links
                    .iter()
                    .any(|link| link.url == format!("/{lang}/{path}") && !link.label.is_empty())
            );
        }
        let body = show(&pool, Some(owner), lang, true, Settings::default()).await;
        assert_eq!(body.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(body.into_body(), 65536)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains(&format!("/{lang}/account/sanctions/{sanction}")));
        assert!(!html.contains("Private reason") && !html.contains("Private subject"));
    }
    assert!(
        notices::load(&pool, other, "en", true, true)
            .await
            .links
            .is_empty()
    );
    assert_eq!(
        notices::load(&pool, owner, "en", false, false)
            .await
            .links
            .len(),
        1
    );
    sqlx::query("UPDATE tickets SET unread_reply=false WHERE id=$1")
        .bind(ticket)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE account_email_changes SET cancelled_at=now() WHERE account_id=$1")
        .bind(owner)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,acknowledged_at) VALUES($1,$2,now())").bind(sanction).bind(owner).execute(&pool).await?;
    let cleared = notices::load(&pool, owner, "en", true, true).await;
    assert!(cleared.links.is_empty() && !cleared.unavailable);
    pool.close().await;
    crate::test_support::drop_migrated_schema(&admin, &schema).await?;
    admin.close().await;
    Ok(())
}
