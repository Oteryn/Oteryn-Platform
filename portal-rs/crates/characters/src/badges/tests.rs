use super::*;
use axum::{body::to_bytes, http::StatusCode};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
#[derive(Clone)]
struct Source(Arc<Mutex<Facts>>, Arc<Mutex<FeedView>>);

impl AchievementFeed for Source {
    fn read<'a>(
        &'a self,
        _: Uuid,
        character: Uuid,
        _: &'a str,
        _: &'a mut PgConnection,
    ) -> Pin<Box<dyn Future<Output = Result<FeedView, Error>> + Send + 'a>> {
        Box::pin(async move {
            // The replacement subject has an independent, complete feed.
            if self
                .0
                .lock()
                .map_err(|_| Error::Unavailable)?
                .characters
                .get(1)
                .is_some_and(|row| row.id == character)
            {
                return Ok(test_local_feed());
            }
            self.1
                .lock()
                .map(|view| view.clone())
                .map_err(|_| Error::Unavailable)
        })
    }
}
impl Evidence for Source {
    fn achievement_feed(&self) -> Option<&dyn AchievementFeed> {
        Some(self)
    }
    fn load<'a>(
        &'a self,
        _: Uuid,
        _: &'a mut PgConnection,
    ) -> Pin<Box<dyn Future<Output = Result<Facts, Error>> + Send + 'a>> {
        Box::pin(async move {
            self.0
                .lock()
                .map(|v| v.clone())
                .map_err(|_| Error::Unavailable)
        })
    }
}
fn facts(owner: Uuid, id: Uuid) -> Facts {
    Facts {
        roster_complete: true,
        badges: vec![
            ("account-age".into(), 3),
            ("loyalty".into(), 100),
            ("total-levels".into(), 500),
            ("all-professions".into(), 50),
        ],
        characters: vec![Character {
            id,
            owner,
            name: "<Hero>".into(),
            ownership: "generation-1".into(),
            public: true,
            earned: None,
        }],
    }
}
// Test-local vectors exercising the consumer boundary.
fn test_local_feed() -> FeedView {
    FeedView::Complete {
        catalogue_revision: "fixture-revision".into(),
        updated_at: 1790000000,
        earned: (0..6)
            .map(|i| feed::EarnedAchievement {
                achievement_id: format!("oteryn:achievement/earned_{i}"),
                name: format!("Earned {i}"),
                featureable: true,
            })
            .chain([feed::EarnedAchievement {
                achievement_id: "oteryn:achievement/retired".into(),
                name: "Retired".into(),
                featureable: false,
            }])
            .collect(),
    }
}

#[test]
fn validation_success_refusal_and_bad_input() {
    let id = Uuid::now_v7();
    let f = facts(Uuid::now_v7(), id);
    let mut s = Selection {
        profile: Some(id),
        loyalty: Some(id),
        badges: vec!["loyalty".into()],
        achievements: (0..5)
            .map(|i| format!("oteryn:achievement/earned_{i}"))
            .collect(),
    };
    assert!(validate(&s, &f).is_ok());
    s.achievements.push("oteryn:achievement/earned_5".into());
    assert_eq!(validate(&s, &f), Err(Error::Invalid));
    s.achievements = vec!["oteryn:achievement/bad__slug".into()];
    assert_eq!(validate(&s, &f), Err(Error::Invalid));
    s.achievements = vec!["bad".into()];
    assert_eq!(validate(&s, &f), Err(Error::Invalid));
    s.achievements = vec!["oteryn:achievement/earned_0".into(); 2];
    assert_eq!(validate(&s, &f), Err(Error::Invalid));
    s.achievements.clear();
    s.loyalty = Some(Uuid::now_v7());
    assert_eq!(validate(&s, &f), Err(Error::Denied));
    s.loyalty = None;
    s.profile = None;
    s.badges = vec!["loyalty".into(); 2];
    assert_eq!(validate(&s, &f), Err(Error::Invalid));
    s.badges = vec!["loyalty".into()];
    assert_eq!(validate(&s, &Facts::default()), Err(Error::Unavailable));
}
fn test_session_hash(account: Uuid) -> Vec<u8> {
    Sha256::digest(account.as_bytes()).to_vec()
}

fn check_session(
    account: Uuid,
) -> impl for<'a> FnOnce(&'a mut PgConnection) -> SessionCheck<'a> + Send {
    move |tx| {
        Box::pin(async move {
            oteryn_db::live_browser_session(tx, account, &test_session_hash(account)).await
        })
    }
}

async fn insert_session(
    pool: &PgPool,
    account: Uuid,
    hash: &[u8],
    csrf: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,id,$3,'test',now()+interval '30 minutes',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2")
        .bind(hash).bind(account).bind(csrf).execute(pool).await?;
    Ok(())
}

#[tokio::test]
async fn disabled_anonymous_bad_locale() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let service = Service {
        pool: sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://portal@127.0.0.1:1/unreachable")?,
        enabled: false,
        evidence: LocalEvidence::default(),
    };
    assert_eq!(
        http::show(&service, None, "en", Ok(String::new()))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let account = Uuid::now_v7();
    assert_eq!(
        service
            .save(account, &Selection::default(), check_session(account))
            .await,
        Err(Error::Disabled)
    );
    let service = Service {
        enabled: true,
        ..service
    };
    assert_eq!(
        http::show(&service, None, "en", Ok(String::new()))
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        http::show(&service, None, "de", Ok(String::new()))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(matches!(
        service.owner(Uuid::nil()).await,
        Err(Error::Denied)
    ));
    Ok(())
}
#[tokio::test]
async fn postgres_selections_privacy_and_http() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL badges test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let (pool, admin, schema) = database(&url).await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105155256_t03_accounts.sql"
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105231203_t54_badge_selections.sql"
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105160000_t27_premium_ledger.sql"
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261208130100_g4_badge_selection_version.sql"
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(concat!(
        include_str!(
            "../../../../migrations/20261105220209_accounts_native_security_generation.sql"
        ),
        include_str!("../../../../migrations/20261105144852_t02_web_sessions.sql"),
        "ALTER TABLE web_sessions ADD COLUMN authorization_generation bigint;",
    ))
    .execute(&pool)
    .await?;
    let account = Uuid::now_v7();
    let other = Uuid::now_v7();
    let id = Uuid::now_v7();
    for a in [account, other] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,created_at) VALUES($1,$2,'test-hash','active','en',now()-interval '3 years')").bind(a).bind(format!("{a}@example.invalid")).execute(&pool).await?;
    }
    insert_session(&pool, account, &test_session_hash(account), &"b".repeat(64)).await?;
    let source = Source(
        Arc::new(Mutex::new(facts(account, id))),
        Arc::new(Mutex::new(test_local_feed())),
    );
    let service = Service {
        pool: pool.clone(),
        enabled: true,
        evidence: source.clone(),
    };
    assert_eq!(service.public(account, id).await?, PublicView::default());
    let selection = Selection {
        badges: vec!["account-age".into()],
        profile: Some(id),
        loyalty: Some(id),
        achievements: (0..5)
            .map(|i| format!("oteryn:achievement/earned_{i}"))
            .collect(),
    };
    let mut fields = vec![
        ("version".into(), "0".into()),
        ("badge".into(), "account-age".into()),
        ("profile".into(), id.to_string()),
        ("ranking".into(), id.to_string()),
    ];
    fields.extend(
        selection
            .achievements
            .iter()
            .map(|key| ("achievement".into(), key.clone())),
    );
    assert_eq!(
        http::save(
            &service,
            Some(account),
            "en",
            fields.clone(),
            check_session(account)
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        http::save(
            &service,
            Some(account),
            "en",
            fields,
            check_session(account)
        )
        .await
        .status(),
        StatusCode::SEE_OTHER,
        "a stale replay of the stored selection is a no-op"
    );
    assert_eq!(service.owner(account).await?.version, 1);
    assert_eq!(service.owner(account).await?.selection, selection);
    let PublicView { badges, .. } = service.public(account, id).await?;
    assert_eq!(badges, vec![("account-age".into(), 3)]);
    assert_eq!(service.loyalty_character(account).await?, Some(id));
    assert!(matches!(service.owner(other).await, Err(Error::Denied)));
    let mut bad = selection.clone();
    bad.achievements.push("oteryn:achievement/earned_5".into());
    assert_eq!(
        service
            .save_versioned(account, &bad, 1, check_session(account))
            .await,
        Err(Error::Invalid)
    );
    bad.achievements = vec!["oteryn:achievement/unearned_secret".into()];
    assert_eq!(
        service
            .save_versioned(account, &bad, 1, check_session(account))
            .await,
        Err(Error::Denied)
    );
    for id in ["oteryn:achievement/retired", "oteryn:achievement/unknown"] {
        bad.achievements = vec![id.into()];
        assert_eq!(
            service
                .save_versioned(account, &bad, 1, check_session(account))
                .await,
            Err(Error::Denied)
        );
    }
    assert_eq!(
        service
            .save_versioned(other, &selection, 0, check_session(other))
            .await,
        Err(Error::Denied)
    );
    assert_eq!(service.owner(account).await?.selection, selection);
    let response = http::show(&service, Some(account), "en", Ok("csrf-safe".into())).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("&lt;Hero&gt;") || html.contains("&#60;Hero&#62;"));
    assert!(!html.contains("<Hero>"));
    assert!(!html.contains("unearned_secret"));
    if let Ok(path) = std::env::var("PORTAL_BADGES_RENDER_OUTPUT") {
        std::fs::write(path, &html)?;
    }
    assert!(html.contains("maximum 5"));
    assert!(html.contains("name=\"_csrf\""));
    source.0.lock().map_err(|_| "lock")?.characters[0].public = false;
    assert_eq!(service.public(account, id).await?, PublicView::default());
    assert_eq!(service.loyalty_character(account).await?, None);
    assert_eq!(
        service
            .save_versioned(
                account,
                &selection,
                service.owner(account).await?.version,
                check_session(account),
            )
            .await,
        Err(Error::Denied)
    );
    let version = service.owner(account).await?.version;
    let badge_only = Selection {
        badges: vec!["account-age".into()],
        ..Selection::default()
    };
    assert_eq!(
        service
            .save_versioned(account, &badge_only, version - 1, check_session(account))
            .await,
        Err(Error::Conflict)
    );
    assert_eq!(
        service
            .save_versioned(account, &badge_only, version, check_session(account))
            .await,
        Ok(()),
        "an owner can clear an invalidated subject and save unrelated badges"
    );
    let saved = service.owner(account).await?;
    assert_eq!(saved.version, version + 1);
    assert_eq!(saved.selection, badge_only);
    assert_eq!(
        service
            .save_versioned(account, &badge_only, version, check_session(account))
            .await,
        Ok(()),
        "a replay of the stored selection with the old version is a no-op"
    );
    assert_eq!(service.owner(account).await?.version, saved.version);
    assert_eq!(
        service
            .save_versioned(account, &selection, saved.version, check_session(account))
            .await,
        Err(Error::Denied)
    );
    {
        let mut f = source.0.lock().map_err(|_| "lock")?;
        f.characters[0].public = true;
        f.characters[0].ownership = "generation-2".into();
    }
    assert_eq!(service.public(account, id).await?, PublicView::default());
    service
        .save_versioned(
            account,
            &selection,
            service.owner(account).await?.version,
            check_session(account),
        )
        .await?;
    *source.1.lock().map_err(|_| "lock")? = FeedView::Partial {
        updated_at: 1790000002,
        last_updated_at: Some(1790000000),
    };
    let public = service.public(account, id).await?;
    assert_eq!(
        public.achievements,
        Some(FeaturedAchievements::Unavailable {
            last_updated_at: Some(1790000000)
        })
    );
    source.0.lock().map_err(|_| "lock")?.characters[0].public = false;
    assert_eq!(service.public(account, id).await?, PublicView::default());
    source.0.lock().map_err(|_| "lock")?.characters[0].public = true;
    let public_html = http::render_featured("pl", public.achievements.as_ref())?;
    assert!(public_html.contains("Niedostępne"));
    assert!(public_html.contains("1790000000"));
    assert!(!public_html.contains("1790000002"));
    assert!(!public_html.contains("Earned 0"));
    let response = http::show(&service, Some(account), "en", Ok("csrf-safe".into())).await;
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Unavailable"));
    assert!(html.contains("1790000000"));
    assert!(!html.contains("1790000002"));
    assert!(
        !html.contains("<form"),
        "saved achievements require a complete feed for edits"
    );
    assert_eq!(
        service
            .save_versioned(
                account,
                &selection,
                service.owner(account).await?.version,
                check_session(account),
            )
            .await,
        Err(Error::Unavailable)
    );
    let version = service.owner(account).await?.version;
    let replacement = Uuid::now_v7();
    let replacement_character = facts(account, replacement).characters.remove(0);
    source
        .0
        .lock()
        .map_err(|_| "lock")?
        .characters
        .push(replacement_character);
    let moved = Selection {
        profile: Some(replacement),
        ..selection.clone()
    };
    assert_eq!(
        service
            .save_versioned(account, &moved, version, check_session(account))
            .await,
        Err(Error::Unavailable),
        "a complete replacement subject cannot overwrite achievements from an unavailable feed"
    );
    let saved_roster = std::mem::replace(
        &mut *source.0.lock().map_err(|_| "lock")?,
        Facts {
            characters: Vec::new(),
            roster_complete: false,
            ..facts(account, id)
        },
    );
    assert!(matches!(
        service.owner(account).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        service
            .save_versioned(
                account,
                &Selection::default(),
                version,
                check_session(account)
            )
            .await,
        Err(Error::Unavailable)
    );
    *source.0.lock().map_err(|_| "lock")? = saved_roster;
    assert_eq!(service.owner(account).await?.selection, selection);
    assert_eq!(service.owner(account).await?.version, version);
    let mut refreshed = test_local_feed();
    if let FeedView::Complete {
        catalogue_revision,
        earned,
        ..
    } = &mut refreshed
    {
        *catalogue_revision = "refreshed-revision".into();
        earned[0].name = "<Renamed>".into();
        earned[1].featureable = false;
    }
    *source.1.lock().map_err(|_| "lock")? = refreshed;
    let public = service.public(account, id).await?;
    let html = http::render_featured("en", public.achievements.as_ref())?;
    assert!(html.contains("Featured achievements"));
    assert!(html.contains("Renamed"));
    assert!(!html.contains("<Renamed>"));
    for private in [
        "Earned 1",
        "Earned 5",
        "oteryn:achievement/",
        "1790000000",
        &account.to_string(),
    ] {
        assert!(!html.contains(private));
    }
    let mut reordered = selection.clone();
    reordered.achievements = vec![
        "oteryn:achievement/earned_4".into(),
        "oteryn:achievement/earned_0".into(),
    ];
    let mut cleared = selection.clone();
    cleared.achievements.clear();
    let version = service.owner(account).await?.version;
    let (first, second) = tokio::join!(
        service.save_versioned(account, &reordered, version, check_session(account)),
        service.save_versioned(account, &cleared, version, check_session(account)),
    );
    assert!(matches!(
        (first, second),
        (Ok(()), Err(Error::Conflict)) | (Err(Error::Conflict), Ok(()))
    ));
    service
        .save_versioned(account, &reordered, version + 1, check_session(account))
        .await?;
    assert_eq!(
        service.public(account, id).await?.achievements,
        Some(FeaturedAchievements::Names(vec![
            "Earned 4".into(),
            "<Renamed>".into()
        ]))
    );
    service
        .save_versioned(account, &cleared, version + 2, check_session(account))
        .await?;
    assert_eq!(
        http::render_featured(
            "en",
            service.public(account, id).await?.achievements.as_ref()
        )?,
        ""
    );
    *source.1.lock().map_err(|_| "lock")? = FeedView::Unavailable {
        last_updated_at: None,
    };
    let public = service.public(account, id).await?;
    assert_eq!(public.achievements, None);
    assert_eq!(public.badges, vec![("account-age".into(), 3)]);
    let response = http::show(&service, Some(account), "en", Ok("csrf-safe".into())).await;
    let unavailable = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(unavailable.contains("No successful update yet."));
    source.0.lock().map_err(|_| "lock")?.characters[0].earned =
        Some(selection.achievements.iter().cloned().collect());
    assert_eq!(
        service
            .save_versioned(account, &selection, version + 3, check_session(account))
            .await,
        Err(Error::Unavailable)
    );
    service
        .save_versioned(account, &badge_only, version + 3, check_session(account))
        .await?;
    let local = Service {
        pool: pool.clone(),
        enabled: true,
        evidence: LocalEvidence::default(),
    };
    assert_eq!(
        local.owner(account).await?.facts.badges,
        vec![
            ("account-age".into(), 3),
            ("loyalty".into(), 0),
            ("premium".into(), 0)
        ]
    );
    assert_eq!(
        http::save(
            &local,
            Some(account),
            "pl",
            vec![("badge".into(), "account-age".into())],
            check_session(account)
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(account)
        .execute(&pool)
        .await?;
    assert!(matches!(service.owner(account).await, Err(Error::Denied)));
    let missing = Uuid::now_v7();
    assert_eq!(
        service
            .save_versioned(missing, &selection, 0, check_session(missing))
            .await,
        Err(Error::Denied)
    );
    let constraint=sqlx::query("UPDATE account_badge_selections SET achievement_keys=ARRAY['a','b','c','d','e','f'] WHERE account_id=$1").bind(account).execute(&pool).await;
    assert!(constraint.is_err());
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}

async fn database(url: &str) -> Result<(PgPool, PgPool, String), sqlx::Error> {
    let admin = sqlx::postgres::PgPoolOptions::new().connect(url).await?;
    let schema = format!("badges_test_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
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
        .connect(url)
        .await?;
    Ok((pool, admin, schema))
}

#[tokio::test]
async fn postgres_badge_save_rolls_back_session_revoked_during_write_wait()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        Extension, Form, Router, body::Body, extract::State, http::Request, middleware,
        routing::post,
    };
    use oteryn_web::session::{BrowserSession, SessionLayer};
    use tower::ServiceExt;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, admin, schema) = database(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
    oteryn_db::migrate(&pool).await?;
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'test','active','en',now())")
        .bind(account).bind(format!("{account}@example.invalid")).execute(&pool).await?;
    let service = Service {
        pool: pool.clone(),
        enabled: true,
        evidence: Source(
            Arc::new(Mutex::new(facts(account, Uuid::now_v7()))),
            Arc::new(Mutex::new(test_local_feed())),
        ),
    };
    let app = Router::new()
        .route(
            "/en/account/badges",
            post(
                |State(service): State<Arc<Service<Source>>>,
                 Extension(session): Extension<BrowserSession>,
                 Form(fields): Form<Vec<(String, String)>>| async move {
                    http::save(
                        &service,
                        session.account_id().await,
                        "en",
                        fields,
                        move |tx| Box::pin(async move { session.live_in(tx).await }),
                    )
                    .await
                },
            ),
        )
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            oteryn_web::session::middleware,
        ))
        .with_state(Arc::new(service));
    let token = "a".repeat(64);
    let csrf = "b".repeat(64);
    let hash = Sha256::digest(token.as_bytes()).to_vec();
    let request = || {
        Request::post("/en/account/badges")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", format!("__Host-oteryn_session={token}"))
            .body(Body::from(format!(
                "_csrf={csrf}&badge=account-age&version=0"
            )))
    };
    insert_session(&pool, account, &hash, &csrf).await?;
    // A trigger pauses the first insert without creating a preexisting selection.
    sqlx::raw_sql(
        "CREATE FUNCTION wait_for_badge_test() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_advisory_xact_lock(1888);
             RETURN NEW;
         END $$;
         CREATE TRIGGER wait_for_badge_test BEFORE INSERT ON account_badge_selections
         FOR EACH ROW EXECUTE FUNCTION wait_for_badge_test();",
    )
    .execute(&pool)
    .await?;
    let mut blocker = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(1888)")
        .execute(&mut *blocker)
        .await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let pending = tokio::spawn(app.clone().oneshot(request()?));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&pool)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
        .bind(&hash)
        .execute(&pool)
        .await?;
    blocker.rollback().await?;
    assert_eq!(pending.await??.status(), StatusCode::FORBIDDEN);
    let stored = || {
        sqlx::query_scalar::<_, Vec<String>>(
            "SELECT badge_keys FROM account_badge_selections WHERE account_id=$1",
        )
        .bind(account)
        .fetch_optional(&pool)
    };
    assert_eq!(stored().await?, None);

    insert_session(&pool, account, &hash, &csrf).await?;
    assert_eq!(
        app.oneshot(request()?).await?.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(stored().await?, Some(vec!["account-age".to_owned()]));

    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    admin.close().await;
    Ok(())
}

struct PremiumEvidence {
    owner: Uuid,
    profile: Uuid,
}

impl Evidence for PremiumEvidence {
    fn load<'a>(
        &'a self,
        account: Uuid,
        connection: &'a mut PgConnection,
    ) -> Pin<Box<dyn Future<Output = Result<Facts, Error>> + Send + 'a>> {
        Box::pin(async move {
            let mut local = LocalEvidence::default().load(account, connection).await?;
            if account == self.owner {
                local.characters = facts(account, self.profile).characters;
            }
            Ok(local)
        })
    }
}

async fn premium_fixture()
-> Result<(Service<PremiumEvidence>, PgPool, String, Uuid), Box<dyn std::error::Error>> {
    let (pool, admin, schema) = database(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../../migrations/20261105155256_t03_accounts.sql"),
        include_str!("../../../../migrations/20261105160000_t27_premium_ledger.sql"),
        include_str!("../../../../migrations/20261105231203_t54_badge_selections.sql"),
        include_str!("../../../../migrations/20261208130100_g4_badge_selection_version.sql"),
        include_str!(
            "../../../../migrations/20261105220209_accounts_native_security_generation.sql"
        ),
        include_str!("../../../../migrations/20261105144852_t02_web_sessions.sql"),
        "ALTER TABLE web_sessions ADD COLUMN authorization_generation bigint;",
    ))
    .execute(&pool)
    .await?;
    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    let profile = Uuid::now_v7();
    for account in [owner, other] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'test-hash','active','en')")
            .bind(account).bind(format!("{account}@example.invalid")).execute(&pool).await?;
        insert_session(&pool, account, &test_session_hash(account), &"b".repeat(64)).await?;
    }
    let entitlement = Uuid::now_v7();
    sqlx::query("INSERT INTO premium_authority(account_id) VALUES($1)")
        .bind(owner)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO premium_ledger(request_id,account_id,actor_id,event_type,duration_days,reason_sha256,entitlement_id,lifecycle_revision,delta_seconds,effective_from,effective_until)
         SELECT $1,$2,$2,'GRANT',1,$3,$4,1,86400,
                date_trunc('second',now())-interval '1 hour',date_trunc('second',now())+interval '23 hours'",
    )
    .bind(Uuid::now_v7()).bind(owner).bind(vec![0_u8; 32]).bind(entitlement)
    .execute(&pool).await?;

    let service = Service {
        pool,
        enabled: true,
        evidence: PremiumEvidence { owner, profile },
    };
    Ok((service, admin, schema, other))
}

#[tokio::test]
async fn postgres_premium_badge_opt_in_expiry_privacy_and_localization()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (service, admin, schema, other) = premium_fixture().await?;
    let pool = &service.pool;
    let PremiumEvidence { owner, profile } = service.evidence;
    let mut selection = Selection {
        profile: Some(profile),
        badges: vec!["account-age".into()],
        ..Selection::default()
    };
    service
        .save(owner, &selection, check_session(owner))
        .await?;
    assert_eq!(
        service.public(owner, profile).await?.badges,
        vec![("account-age".into(), 0)]
    );
    selection.badges.push("premium".into());
    service
        .save(owner, &selection, check_session(owner))
        .await?;
    assert_eq!(
        service.public(owner, profile).await?.badges,
        vec![("account-age".into(), 0), ("premium".into(), 1)]
    );
    assert!(
        service
            .public(owner, Uuid::now_v7())
            .await?
            .badges
            .is_empty()
    );
    let other_selection = Selection {
        badges: vec!["premium".into()],
        ..Selection::default()
    };
    assert!(
        service
            .save(other, &other_selection, check_session(other))
            .await
            .is_err()
    );
    for (lang, active) in [("en", "Active"), ("pl", "Aktywne")] {
        let response = http::show(&service, Some(owner), lang, Ok("csrf".into())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await?;
        assert!(std::str::from_utf8(&body)?.contains(&format!("Premium: {active}")));
    }

    // Age the coherent ledger fixture in this test schema.
    sqlx::raw_sql(
        "ALTER TABLE premium_ledger DISABLE TRIGGER premium_ledger_immutable;
         UPDATE premium_ledger SET effective_from=effective_from-interval '1 day',
                                   effective_until=effective_until-interval '1 day';
         ALTER TABLE premium_ledger ENABLE TRIGGER premium_ledger_immutable;",
    )
    .execute(pool)
    .await?;
    assert_eq!(
        service.public(owner, profile).await?.badges,
        vec![("account-age".into(), 0)]
    );
    let expired = service.owner(owner).await?;
    assert_eq!(expired.selection, selection);
    assert!(
        expired.editable,
        "a coherent expired ledger remains editable"
    );
    service
        .save(owner, &selection, check_session(owner))
        .await?;

    sqlx::query("ALTER TABLE premium_ledger RENAME TO offline_ledger")
        .execute(pool)
        .await?;
    assert_eq!(
        service.public(owner, profile).await?.badges,
        vec![("account-age".into(), 0)]
    );
    for (lang, unavailable) in [("en", "Unavailable"), ("pl", "Niedostępne")] {
        let response = http::show(&service, Some(owner), lang, Ok("csrf".into())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await?;
        assert!(std::str::from_utf8(&body)?.contains(&format!("Premium: {unavailable}")));
    }
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_ledger_read_failure_preserves_saved_badges()
-> Result<(), Box<dyn std::error::Error>> {
    assert_unavailable_ledger_preserves_choices(
        "ALTER TABLE premium_ledger RENAME TO offline_ledger",
        false,
    )
    .await
}

#[tokio::test]
async fn postgres_inconsistent_premium_ledger_preserves_saved_badges()
-> Result<(), Box<dyn std::error::Error>> {
    assert_unavailable_ledger_preserves_choices(
        "ALTER TABLE premium_ledger DISABLE TRIGGER premium_ledger_immutable;
         UPDATE premium_ledger SET delta_seconds=delta_seconds+1;
         ALTER TABLE premium_ledger ENABLE TRIGGER premium_ledger_immutable;",
        true,
    )
    .await
}

async fn assert_unavailable_ledger_preserves_choices(
    outage: &'static str,
    loyalty_available: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (service, admin, schema, _) = premium_fixture().await?;
    let PremiumEvidence { owner, profile } = service.evidence;
    let selection = Selection {
        badges: vec!["loyalty".into(), "premium".into()],
        profile: Some(profile),
        loyalty: Some(profile),
        ..Selection::default()
    };
    service
        .save(owner, &selection, check_session(owner))
        .await?;
    let stored_before =
        Service::<PremiumEvidence>::stored(&mut *service.pool.acquire().await?, owner).await?;
    sqlx::raw_sql(outage).execute(&service.pool).await?;

    let view = service.owner(owner).await?;
    assert_eq!(view.facts.premium_active(), None);
    assert_eq!(
        view.facts.badges.iter().any(|(key, _)| key == "loyalty"),
        loyalty_available
    );
    let page = http::show(&service, Some(owner), "en", Ok("csrf-safe".into())).await;
    let html = to_bytes(page.into_body(), 65536).await?;
    let attempted = http::save(
        &service,
        Some(owner),
        "en",
        vec![("version".into(), stored_before.6.to_string())],
        check_session(owner),
    )
    .await;
    let stored_after =
        Service::<PremiumEvidence>::stored(&mut *service.pool.acquire().await?, owner).await?;
    service.pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    assert_eq!(
        (
            view.selection,
            std::str::from_utf8(&html)?.contains("<form"),
            attempted.status(),
            stored_after
        ),
        (
            selection,
            false,
            StatusCode::SERVICE_UNAVAILABLE,
            stored_before
        ),
    );
    Ok(())
}
