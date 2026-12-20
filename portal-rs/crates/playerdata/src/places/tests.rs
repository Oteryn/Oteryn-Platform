#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    middleware,
    routing::get,
};
use oteryn_web::{
    chrome::{self, Shell},
    session::{BrowserSession, PrivilegeChange, SessionLayer},
};
use sqlx::{PgConnection, PgPool};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tower::ServiceExt;
use uuid::Uuid;

#[derive(Debug, Default)]
struct Source {
    revoked: AtomicBool,
}
impl JournalSource for Source {
    fn ready(&self) -> bool {
        true
    }
    fn verify<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: &'a Session,
    ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send + 'a>> {
        Box::pin(async { Ok(!self.revoked.load(Ordering::SeqCst)) })
    }
}
fn session(account: Uuid, now: i64) -> Session {
    let end = (now / 86400 - 3) * 86400 + 3600;
    Session {
        source_authority: "fixture.test".into(),
        session_id: Uuid::now_v7(),
        account_id: account,
        character_id: Uuid::now_v7(),
        world_id: Uuid::parse_str("019a5000-0000-7000-8000-000000000006").unwrap(),
        character_revision: 1,
        projection_revision: 1,
        projection_epoch: 1,
        recovery_generation: 1,
        stream_generation: Uuid::now_v7(),
        catalog_revision: "fixture.v1".into(),
        price_revision: "npc.v1".into(),
        place_key: "place:cave".into(),
        vocation_key: "vocation:knight".into(),
        level: 20,
        started_at: end - 3600,
        ended_at: end,
        duration_seconds: 3600,
        experience: 1000,
        profit: -100,
    }
}
async fn database() -> Option<PgPool> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIP PostgreSQL places test: PORTAL_TEST_DATABASE_URL is unset");
        return None;
    };
    let root = PgPool::connect(&url).await.unwrap();
    let schema = format!("places_test_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await
        .unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |conn, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    root.close().await;
    Some(pool)
}
async fn account(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'test-only','active','en',now())").bind(id).bind(format!("{id}@example.invalid")).execute(pool).await.unwrap();
    id
}
async fn opt_in(store: &PlacesStore, id: Uuid) {
    let (_, revision) = store.preference_editor(id, id).await.unwrap().unwrap();
    store.set_preference(id, id, revision, true).await.unwrap();
    // Fictional prior consent, before capture; do not weaken the production cutoff.
    sqlx::query(
        "UPDATE pd_places_preferences SET updated_at=now()-interval '30 days' WHERE account_id=$1",
    )
    .bind(id)
    .execute(store.pool())
    .await
    .unwrap();
}
async fn now(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT extract(epoch FROM now())::bigint")
        .fetch_one(pool)
        .await
        .unwrap()
}
fn store(pool: &PgPool, source: Arc<dyn JournalSource>) -> PlacesStore {
    PlacesStore::new(
        pool.clone(),
        Flags {
            aggregate: true,
            ingest: true,
        },
        source,
    )
}

#[tokio::test]
async fn postgres_thresholds_delay_rates_and_immutable_retry() {
    let Some(pool) = database().await else { return };
    let store = store(&pool, Arc::new(Source::default()));
    let now = now(&pool).await;
    let mut accounts = Vec::new();
    for _ in 0..5 {
        let id = account(&pool).await;
        opt_in(&store, id).await;
        accounts.push(id)
    }
    let mut sessions = Vec::new();
    for i in 0..9 {
        let s = session(accounts[i % 5], now);
        store.ingest(&s).await.unwrap();
        sessions.push(s)
    }
    assert!(store.daily(accounts[0]).await.unwrap().is_empty());
    // Ten sessions but only four accounts is still suppressed in another place.
    for i in 0..10 {
        let mut s = session(accounts[i % 4], now);
        s.place_key = "place:forest".into();
        store.ingest(&s).await.unwrap();
    }
    assert!(store.daily(accounts[0]).await.unwrap().is_empty());
    let last = session(accounts[4], now);
    store.ingest(&last).await.unwrap();
    store.ingest(&last).await.unwrap();
    let rows = store.daily(accounts[0]).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].sessions, 10);
    assert_eq!(rows[0].experience_per_hour, "1000");
    assert_eq!(rows[0].profit_per_hour, "-100");
    let mut changed = last.clone();
    changed.experience += 1;
    assert!(matches!(store.ingest(&changed).await, Err(Error::Conflict)));
    let json = serde_json::to_string(&rows).unwrap();
    for id in accounts {
        assert!(!json.contains(&id.to_string()))
    }
    // Yesterday is unavailable even after an early session's 24h birthday.
    for s in &mut sessions {
        s.session_id = Uuid::now_v7();
        s.started_at = (now / 86400 - 1) * 86400 + 1;
        s.ended_at = s.started_at + 3600;
        s.place_key = "place:recent".into();
        store.ingest(s).await.unwrap();
    }
    assert_eq!(store.daily(last.account_id).await.unwrap().len(), 1);
    eprintln!("PostgreSQL T81: thresholds/delay/idempotency passed");
    pool.close().await;
}

#[tokio::test]
async fn postgres_owner_optout_recompute_and_replay_fence() {
    let Some(pool) = database().await else { return };
    let store = store(&pool, Arc::new(Source::default()));
    let now = now(&pool).await;
    let mut accounts = Vec::new();
    for _ in 0..5 {
        let id = account(&pool).await;
        assert!(!store.preference(id, id).await.unwrap());
        opt_in(&store, id).await;
        accounts.push(id)
    }
    let mut first = None;
    for i in 0..10 {
        let s = session(accounts[i % 5], now);
        store.ingest(&s).await.unwrap();
        if i == 0 {
            first = Some(s)
        }
    }
    assert_eq!(store.daily(accounts[0]).await.unwrap().len(), 1);
    assert!(matches!(
        store.preference(accounts[0], accounts[1]).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        store
            .set_preference(accounts[0], accounts[1], 1, false)
            .await,
        Err(Error::Denied)
    ));
    store
        .set_preference(accounts[0], accounts[0], 1, false)
        .await
        .unwrap();
    assert!(store.daily(accounts[1]).await.unwrap().is_empty());
    let retained: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pd_places_sessions WHERE account_id=$1")
            .bind(accounts[0])
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(retained, 0);
    opt_in(&store, accounts[0]).await;
    assert!(matches!(
        store.ingest(&first.unwrap()).await,
        Err(Error::Denied)
    ));
    assert!(store.daily(accounts[1]).await.unwrap().is_empty());
    eprintln!("PostgreSQL T81: owner denial/exclusion/replay passed");
    pool.close().await;
}

#[tokio::test]
async fn postgres_published_day_is_withdrawn_after_participation_changes() {
    let Some(pool) = database().await else { return };
    let store = store(&pool, Arc::new(Source::default()));
    let now = now(&pool).await;
    let mut accounts = Vec::new();
    for _ in 0..6 {
        let id = account(&pool).await;
        opt_in(&store, id).await;
        for _ in 0..2 {
            store.ingest(&session(id, now)).await.unwrap();
        }
        accounts.push(id);
    }
    let reader = accounts[0];
    assert_eq!(store.daily(reader).await.unwrap()[0].sessions, 12);
    sqlx::query("SET DateStyle TO 'SQL, DMY'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(store.daily(reader).await.unwrap()[0].sessions, 12);
    let departing = accounts[5];
    store
        .set_preference(departing, departing, 1, false)
        .await
        .unwrap();
    assert!(store.daily(reader).await.unwrap().is_empty());

    let replacement = account(&pool).await;
    opt_in(&store, replacement).await;
    for _ in 0..2 {
        store.ingest(&session(replacement, now)).await.unwrap();
    }
    assert!(store.daily(reader).await.unwrap().is_empty());
    pool.close().await;
}

#[tokio::test]
async fn postgres_unknown_evidence_bad_input_and_flags_deny() {
    let Some(pool) = database().await else { return };
    let source = Arc::new(Source::default());
    let store = store(&pool, source.clone());
    let id = account(&pool).await;
    let now = now(&pool).await;
    let mut s = session(id, now);
    assert!(matches!(store.ingest(&s).await, Err(Error::Denied)));
    opt_in(&store, id).await;
    s.duration_seconds = 0;
    assert!(matches!(store.ingest(&s).await, Err(Error::Invalid)));
    s.duration_seconds = 3600;
    s.character_revision = 0;
    assert!(matches!(store.ingest(&s).await, Err(Error::Invalid)));
    s.character_revision = 1;
    s.place_key = "place:<script>".into();
    assert!(matches!(store.ingest(&s).await, Err(Error::Invalid)));
    s.place_key = "place:cave".into();
    store.ingest(&s).await.unwrap();
    source.revoked.store(true, Ordering::SeqCst);
    assert!(matches!(store.daily(id).await, Err(Error::Unavailable)));
    assert!(matches!(store.ingest(&s).await, Err(Error::Denied)));
    let unresolved = PlacesStore::new(
        pool.clone(),
        Flags {
            aggregate: true,
            ingest: true,
        },
        Arc::new(UnresolvedSource),
    );
    assert!(matches!(unresolved.ingest(&s).await, Err(Error::Denied)));
    assert!(matches!(unresolved.daily(id).await, Err(Error::Disabled)));
    let disabled = PlacesStore::new(pool.clone(), Flags::default(), source);
    assert!(matches!(disabled.ingest(&s).await, Err(Error::Disabled)));
    assert!(matches!(disabled.daily(id).await, Err(Error::Disabled)));
    sqlx::query(
        "UPDATE pd_places_sessions SET ended_at=now()-interval '91 days' WHERE account_id=$1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    PlacesRetention { pool: pool.clone() }
        .purge()
        .await
        .unwrap();
    let retained: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pd_places_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(retained, 0);
    eprintln!("PostgreSQL T81: bad input/unknown evidence/flags/retention passed");
    pool.close().await;
}

#[tokio::test]
async fn postgres_http_owner_form_csrf_and_localization() {
    let Some(pool) = database().await else { return };
    let id = account(&pool).await;
    let source = Arc::new(Source::default());
    let store = store(&pool, source.clone());
    let clock = now(&pool).await;
    for _ in 0..5 {
        let participant = account(&pool).await;
        opt_in(&store, participant).await;
        for _ in 0..2 {
            store.ingest(&session(participant, clock)).await.unwrap();
        }
    }
    let login = Router::new()
        .route(
            "/test-login",
            get(
                move |Extension(session): Extension<BrowserSession>| async move {
                    oteryn_web::session::rotate(&session, PrivilegeChange::AuthorizedLogin(id, 1))
                        .await
                        .unwrap();
                    StatusCode::OK
                },
            ),
        )
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            oteryn_web::session::middleware,
        ));
    let app = router(store.clone())
        .merge(login)
        .layer(Extension(oteryn_web::csrf::CsrfConfig {
            trusted_origins: vec!["https://portal.example.invalid".into()],
            ..Default::default()
        }));
    let denied = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/en/atlas/places")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(denied.headers()[header::CACHE_CONTROL], "private, no-store");
    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/test-login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let page = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/pl/atlas/places")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let html =
        String::from_utf8(to_bytes(page.into_body(), 65536).await.unwrap().to_vec()).unwrap();
    assert!(html.contains("place:cave"));
    assert!(html.contains(">1000</dd>"));
    assert!(html.contains("Mapa łowisk"));
    assert!(html.contains("name=\"participating\""));
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let initial_revision = html
        .split_once("name=\"revision\" value=\"")
        .and_then(|(_, suffix)| suffix.split_once('"'))
        .unwrap()
        .0;
    assert_eq!(initial_revision, "0");
    let missing = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/en/atlas/places/participation")
                .method("POST")
                .header(header::ORIGIN, "https://portal.example.invalid")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("participating=true"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::FORBIDDEN);
    for (value, status) in [
        ("true", StatusCode::SEE_OTHER),
        ("maybe", StatusCode::BAD_REQUEST),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/en/atlas/places/participation")
                    .method("POST")
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&revision={initial_revision}&participating={value}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    let cross_origin = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/en/atlas/places/participation")
                .method("POST")
                .header(header::ORIGIN, "https://other.example.invalid")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&revision=1&participating=false"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);
    assert!(store.preference(id, id).await.unwrap());
    let participation = "/en/atlas/places/participation";
    let response = app
        .clone()
        .oneshot(
            Request::get(participation)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let preference: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    let fresh = preference["revision"].as_i64().unwrap();
    assert_eq!(fresh, 1);
    for (revision, value, expected) in [
        (fresh.to_string(), "false", StatusCode::SEE_OTHER),
        (initial_revision.to_owned(), "true", StatusCode::CONFLICT),
        (
            "invalid".to_owned(),
            "true",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(participation)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&revision={revision}&participating={value}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    assert_eq!(
        store.preference_editor(id, id).await.unwrap(),
        Some((false, 2))
    );
    let filtered = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/en/atlas/places?account_id=other")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(filtered.status(), StatusCode::BAD_REQUEST);
    let unresolved = PlacesStore::new(
        pool.clone(),
        Flags {
            aggregate: true,
            ingest: false,
        },
        Arc::new(UnresolvedSource),
    );
    let unresolved = router(unresolved)
        .oneshot(
            Request::builder()
                .uri("/en/atlas/places")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unresolved.status(), StatusCode::OK);
    let bytes = to_bytes(unresolved.into_body(), 65536).await.unwrap();
    let html = std::str::from_utf8(&bytes).unwrap();
    assert!(html.contains("name=\"participating\""));
    assert!(html.contains("Hunting-place data is unavailable."));
    assert!(!html.contains("place:cave"));
    source.revoked.store(true, Ordering::SeqCst);
    let unavailable = app
        .oneshot(
            Request::builder()
                .uri("/pl/atlas/places")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        unavailable.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    let bytes = to_bytes(unavailable.into_body(), 65536).await.unwrap();
    let html = std::str::from_utf8(&bytes).unwrap();
    assert!(html.contains("Dane o łowiskach są niedostępne."));
    assert!(html.contains("name=\"participating\""));
    assert!(!html.contains("place:cave"));
    eprintln!("PostgreSQL T81: HTTP owner/CSRF/Polish page passed");
    pool.close().await;
}

#[tokio::test]
async fn postgres_disabled_places_pages_are_unavailable_and_enabled_pages_redirect_guests() {
    let Some(pool) = database().await else { return };
    let id = account(&pool).await;
    let store = store(&pool, Arc::new(Source::default()));
    opt_in(&store, id).await;
    let login = Router::new()
        .route(
            "/test-login",
            get(
                move |Extension(session): Extension<BrowserSession>| async move {
                    oteryn_web::session::rotate(&session, PrivilegeChange::AuthorizedLogin(id, 1))
                        .await
                        .unwrap();
                    StatusCode::OK
                },
            ),
        )
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            oteryn_web::session::middleware,
        ));
    let csrf = Extension(oteryn_web::csrf::CsrfConfig {
        trusted_origins: vec!["https://portal.example.invalid".into()],
        ..Default::default()
    });
    let shell = |registry| {
        middleware::from_fn_with_state(
            Shell {
                registry,
                sessions: SessionLayer::new(pool.clone()),
            },
            chrome::middleware,
        )
    };
    let mut navigation = oteryn_ui::Registry::default();
    navigation.section(
        true,
        "places",
        "shell-places",
        "atlas/places",
        oteryn_ui::Group::World,
        false,
    );
    // Without password login, guests go to passkey sign-in or get a localized refusal.
    let without_login = |passkey: bool| {
        router(store.clone())
            .layer(csrf.clone())
            .layer(shell(navigation.clone()))
            .layer(middleware::from_fn(
                move |mut request: Request<Body>, next: middleware::Next| async move {
                    if passkey {
                        request
                            .extensions_mut()
                            .insert(chrome::PasskeySignInAvailable);
                    }
                    next.run(request).await
                },
            ))
    };
    let passkey_only = without_login(true);
    let no_sign_in = without_login(false);
    navigation.login = true;
    let enabled = router(store.clone())
        .merge(login)
        .layer(csrf.clone())
        .layer(shell(navigation));
    let disabled = router(PlacesStore::new(
        pool.clone(),
        Flags::default(),
        Arc::new(UnresolvedSource),
    ))
    .layer(csrf)
    .layer(shell(oteryn_ui::Registry::default()));
    let login = enabled
        .clone()
        .oneshot(Request::get("/test-login").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    for lang in ["pl", "en"] {
        let page = enabled
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/atlas/places"))
                    .header(header::ACCEPT, "text/html")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK, "{lang}");
        let html = to_bytes(page.into_body(), 262_144).await.unwrap();
        let html = std::str::from_utf8(&html).unwrap();
        assert!(html.contains("name=\"participating\""), "{lang}");
        assert!(
            html.contains(&format!("href=\"/{lang}/atlas/places\"")),
            "{lang}"
        );
    }
    let csrf_token = {
        let page = enabled
            .clone()
            .oneshot(
                Request::get("/en/atlas/places")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let html = to_bytes(page.into_body(), 262_144).await.unwrap();
        std::str::from_utf8(&html)
            .unwrap()
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_owned()
    };
    // A disabled participation route refuses even a valid owner and form.
    let response = disabled
        .clone()
        .oneshot(
            Request::post("/en/atlas/places/participation")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "https://portal.example.invalid")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf_token}&revision=1&participating=false"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(store.preference(id, id).await.unwrap());

    // Keep the browser cookie after its database session expires, as on an old Atlas link.
    let expired =
        sqlx::query("UPDATE web_sessions SET idle_expires_at = now() WHERE account_id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    assert_eq!(expired.rows_affected(), 1);
    for lang in ["pl", "en"] {
        let other = if lang == "pl" { "en" } else { "pl" };
        let path = format!("/{lang}/atlas/places");
        for accept in ["text/html", "*/*"] {
            let request = || {
                Request::get(&path)
                    .header(header::ACCEPT, accept)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap()
            };
            let case = format!("{lang} {accept}");
            let response = disabled.clone().oneshot(request()).await.unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{case}");
            assert!(!response.headers().contains_key(header::LOCATION), "{case}");
            assert!(
                response.headers()[header::CACHE_CONTROL]
                    .to_str()
                    .unwrap()
                    .contains("no-store"),
                "{case}"
            );
            let browser = accept == "text/html";
            let body = to_bytes(response.into_body(), 262_144).await.unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            assert!(!body.contains("/atlas/places"), "{case}");
            assert_eq!(
                body.contains(&format!("href=\"/language/{other}\"")),
                browser,
                "{case}"
            );
            let response = enabled.clone().oneshot(request()).await.unwrap();
            assert_eq!(response.status(), StatusCode::SEE_OTHER, "{case}");
            assert_eq!(
                response.headers()[header::LOCATION],
                format!("/{lang}/login"),
                "{case}"
            );
            let response = passkey_only.clone().oneshot(request()).await.unwrap();
            assert_eq!(response.status(), StatusCode::SEE_OTHER, "{case}");
            assert_eq!(
                response.headers()[header::LOCATION],
                format!("/{lang}/account/passkeys"),
                "{case}"
            );
            let response = no_sign_in.clone().oneshot(request()).await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{case}");
            assert!(!response.headers().contains_key(header::LOCATION), "{case}");
            assert!(
                response.headers()[header::CACHE_CONTROL]
                    .to_str()
                    .unwrap()
                    .contains("no-store"),
                "{case}"
            );
            let body = to_bytes(response.into_body(), 262_144).await.unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            assert!(
                body.contains(&oteryn_ui::text(
                    lang,
                    "error-403-places-sign-in-unavailable"
                )),
                "{case}"
            );
            assert!(!body.contains(&format!("/{lang}/login")), "{case}");
        }
        // The Atlas viewer still omits the optional layer without a session.
        let layer = disabled
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("x-oteryn-atlas-layer", "hunting-places")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(layer.status(), StatusCode::NO_CONTENT, "{lang} layer");
    }
    pool.close().await;
}

#[test]
fn exact_daily_delay_boundary_and_distinct_sessions() {
    let now = 2_000_000_000 / 86400 * 86400;
    let accounts: Vec<_> = (0..5).map(|_| Uuid::now_v7()).collect();
    let mut sessions: Vec<_> = (0..10).map(|i| session(accounts[i % 5], now)).collect();
    let day = now / 86400 - 2;
    for s in &mut sessions {
        s.ended_at = day * 86400 + 3600;
        s.started_at = s.ended_at - 3600
    }
    assert!(super::store::aggregate(&sessions, now - 1).is_empty());
    assert_eq!(super::store::aggregate(&sessions, now).len(), 1);
    sessions[9] = sessions[0].clone();
    assert!(super::store::aggregate(&sessions, now).is_empty());
}

#[tokio::test]
async fn r9_places_retention_batch() {
    let Some(pool) = database().await else { return };
    sqlx::query("WITH closed AS (INSERT INTO accounts(id,email,password_hash,status,locale) SELECT uuidv7(),i::text||'@example.invalid','fixture','closed','en' FROM generate_series(1,513) i RETURNING id) INSERT INTO pd_places_preferences(account_id,participating) SELECT id,true FROM closed").execute(&pool).await.unwrap();
    for expected in [1_i64, 0] {
        super::retention::PlacesRetention { pool: pool.clone() }
            .purge()
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pd_places_preferences WHERE participating"
            )
            .fetch_one(&pool)
            .await
            .unwrap(),
            expected,
            "bounded participation cleanup"
        );
    }
}

#[tokio::test]
async fn postgres_replay_fences_start_at_contribution_removal() {
    let Some(pool) = database().await else { return };
    let store = store(&pool, Arc::new(Source::default()));
    for cleanup in [false, true] {
        let owner = account(&pool).await;
        opt_in(&store, owner).await;
        sqlx::query("UPDATE pd_places_preferences SET updated_at=now()-interval '89 days' WHERE account_id=$1")
            .bind(owner).execute(&pool).await.unwrap();
        let session = session(owner, now(&pool).await - 75 * 86400);
        store.ingest(&session).await.unwrap();
        let before = now(&pool).await;
        if cleanup {
            sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
                .bind(owner)
                .execute(&pool)
                .await
                .unwrap();
            PlacesRetention { pool: pool.clone() }
                .purge()
                .await
                .unwrap();
        } else {
            store.set_preference(owner, owner, 1, false).await.unwrap();
        }
        let deadline: i64 = sqlx::query_scalar(
            "SELECT extract(epoch FROM expires_at)::bigint
            FROM pd_places_replay_fences WHERE source_authority=$1 AND session_id=$2",
        )
        .bind(&session.source_authority)
        .bind(session.session_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let after = now(&pool).await;
        assert!(
            (before + 120 * 86400..=after + 120 * 86400).contains(&deadline),
            "deadline for cleanup={cleanup}: {deadline}"
        );
    }
    pool.close().await;
}

#[tokio::test]
async fn postgres_participation_opt_out_waits_for_publication_lock() {
    use std::time::Duration;

    let pool = database().await.expect("PostgreSQL is required");
    let owner = account(&pool).await;
    let store = store(&pool, Arc::new(Source::default()));
    opt_in(&store, owner).await;
    let (active, revision) = store
        .preference_editor(owner, owner)
        .await
        .unwrap()
        .unwrap();
    assert!(active);

    let mut publication = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(81005230117)")
        .execute(&mut *publication)
        .await
        .unwrap();
    let opt_out = store.set_preference(owner, owner, revision, false);
    tokio::pin!(opt_out);
    assert!(
        tokio::time::timeout(Duration::from_millis(3500), &mut opt_out)
            .await
            .is_err(),
        "opt-out must wait while the publication lock is held"
    );
    publication.commit().await.unwrap();
    opt_out.await.unwrap();
    assert_eq!(
        store.preference_editor(owner, owner).await.unwrap(),
        Some((false, revision + 1))
    );
    pool.close().await;
}

#[tokio::test]
async fn postgres_journal_opt_out_withdraws_atlas_before_places_worker()
-> Result<(), Box<dyn std::error::Error>> {
    use sha2::{Digest, Sha256};
    let Some(pool) = database().await else {
        return Ok(());
    };
    let owner = account(&pool).await;
    let token = "a".repeat(64);
    let csrf = "c".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,id,$3,'fixture',now()+interval '1 hour',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(owner).bind(&csrf).execute(&pool).await?;
    let store = store(&pool, Arc::new(Source::default()));
    let clock = now(&pool).await;
    let mut participants = vec![owner];
    for _ in 0..4 {
        participants.push(account(&pool).await);
    }
    let mut original = Vec::new();
    for participant in participants {
        opt_in(&store, participant).await;
        for _ in 0..2 {
            let session = session(participant, clock);
            store
                .ingest(&session)
                .await
                .map_err(|error| format!("{error:?}"))?;
            if participant == owner {
                original.push(session);
            }
        }
    }
    let app = router(store.clone()).merge(
        Router::new()
            .route(
                "/{lang}/account/privacy",
                get(|| async { StatusCode::OK }).post(|| async { StatusCode::OK }),
            )
            .route_layer(crate::store::opt_out::privacy(pool.clone()))
            .route_layer(middleware::from_fn_with_state(
                SessionLayer::new(pool.clone()),
                oteryn_web::session::middleware,
            )),
    );
    let origin = "https://portal.example.test";
    let app = app.layer(Extension(oteryn_web::csrf::CsrfConfig {
        trusted_origins: vec![origin.into()],
        ..Default::default()
    }));
    let request = |uri: &str, form: Option<String>| {
        let cookie = format!("__Host-oteryn_session={token}");
        match form {
            Some(form) => Request::post(uri)
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, origin)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form)),
            None => Request::get(uri)
                .header(header::COOKIE, cookie)
                .body(Body::empty()),
        }
    };
    let before = app
        .clone()
        .oneshot(request("/en/atlas/places", None)?)
        .await?;
    assert_eq!(before.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(before.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("place:cave"));
    let revision = html
        .split_once("name=\"revision\" value=\"")
        .and_then(|(_, tail)| tail.split('"').next())
        .ok_or("missing consent revision")?;

    let response = app
        .clone()
        .oneshot(request(
            "/pl/account/privacy?action=journal-opt-out",
            Some(format!("_csrf={csrf}")),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    for lang in ["pl", "en"] {
        let after = app
            .clone()
            .oneshot(request(&format!("/{lang}/atlas/places"), None)?)
            .await?;
        assert_eq!(after.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(after.into_body(), 65536).await?.to_vec())?;
        assert!(!html.contains("place:cave"));
        assert!(!html.contains("name=\"participating\""));
    }
    let consent = format!("_csrf={csrf}&participating=true&revision={revision}");
    let response = app
        .clone()
        .oneshot(request("/en/atlas/places/participation", Some(consent))?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(request("/en/atlas/places/participation", None)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let preference: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(preference["participating"], false);
    assert!(matches!(
        store.ingest(&original[0]).await,
        Err(Error::Denied)
    ));

    let remaining = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pd_places_sessions WHERE account_id=$1")
            .bind(owner)
            .fetch_one(&pool)
    };
    assert_eq!(remaining().await?, 2);
    let worker = super::retention::PlacesRetention { pool: pool.clone() };
    worker.purge().await?;
    worker.purge().await?;
    assert_eq!(remaining().await?, 0);
    let fenced: i64 = sqlx::query_scalar("SELECT count(*) FROM pd_places_replay_fences")
        .fetch_one(&pool)
        .await?;
    assert_eq!(fenced, 2);
    assert!(matches!(
        store.ingest(&original[0]).await,
        Err(Error::Denied)
    ));
    pool.close().await;
    Ok(())
}
