use super::*;
use crate::items::{self as item_reads, Flags, Projection};
use axum::{Extension, extract::ConnectInfo, middleware, routing::get};
use oteryn_characters::restore::operator::{Decision, Operator, Recorded};
use oteryn_web::session::{self, BrowserSession, PrivilegeChange, SessionLayer};
use std::{future::Future, net::SocketAddr, time::Duration};

async fn during_disposition<T: Send + 'static>(
    db: &Db,
    name: &str,
    read: impl Future<Output = T> + Send + 'static,
) -> T {
    let actor = id(BUYER);
    let operator = Operator::new(db.pool.clone(), true);
    let queue_id: i64 = sqlx::query_scalar(
        "INSERT INTO character_restore_queue (reason,restore_event_id)
         VALUES ('character_authority.restore_notice_exchange_unavailable',uuidv7())
         RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let review = operator
        .inspect(actor, queue_id - 1, 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let version = review.version.clone();

    // Block the real disposition between its restore and issuance locks.
    let mut pause = db.pool.begin().await.unwrap();
    let blocker: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(actor)
            .fetch_one(&mut *pause)
            .await
            .unwrap();
    let worker = tokio::spawn(async move {
        operator
            .record(actor, review.id, &version, Decision::Retain)
            .await
    });
    let restore_holder = restore_test_waiter(&db.pool, blocker).await;
    let reader = tokio::spawn(read);
    restore_test_waiter(&db.pool, restore_holder).await;

    let mut probe = db.pool.begin().await.unwrap();
    let account_free = sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE NOWAIT")
        .bind(id(SELLER))
        .fetch_one(&mut *probe)
        .await;
    probe.rollback().await.unwrap();
    pause.rollback().await.unwrap();
    let (recorded, result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(worker, reader)
    })
    .await
    .unwrap();
    let recorded = recorded.unwrap();
    assert!(
        matches!(recorded, Ok(Recorded::Applied)),
        "{name}: restore disposition failed: {recorded:?}"
    );
    account_free.unwrap_or_else(|error| {
        panic!("{name}: reader locked the account before restore: {error}")
    });

    let reopened = PgPool::connect_with(
        db.pool
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", &db.schema)]),
    )
    .await
    .unwrap();
    assert!(matches!(
        Operator::new(reopened.clone(), true)
            .record(actor, review.id, &review.version, Decision::Retain)
            .await,
        Ok(Recorded::Replay)
    ));
    reopened.close().await;
    result.unwrap()
}

async fn session_cookie(pool: &PgPool, actor: Uuid) -> String {
    let app = Router::new()
        .route(
            "/login",
            get(
                move |Extension(session): Extension<BrowserSession>| async move {
                    session::rotate(&session, PrivilegeChange::Login(actor))
                        .await
                        .unwrap();
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            session::middleware,
        ));
    let response = app
        .oneshot(Request::get("/login").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

fn page(
    app: &Router,
    cookie: &str,
    path: &str,
) -> impl Future<Output = (StatusCode, String)> + use<> {
    let app = app.clone();
    let request = Request::get(path)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    async move {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }
}

fn progress_routes(pool: &PgPool, enabled: bool) -> Router {
    crate::progress::web::router_with_lookup(pool.clone(), |key| {
        match key {
            PROGRESS_SOURCE => Some(PROGRESS_AUTHORITY),
            FAMILIES => Some("stamina"),
            "OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED" if enabled => Some("true"),
            _ => None,
        }
        .map(str::to_owned)
    })
}

fn item_routes(pool: &PgPool, enabled: bool) -> Router {
    item_reads::web::router(Projection {
        pool: pool.clone(),
        flags: Flags {
            items: enabled,
            history: enabled,
            ..Flags::default()
        },
        evidence: Arc::new(JournalEvidence {
            source: ITEMS_AUTHORITY.into(),
        }),
    })
    .layer(Extension(ConnectInfo(SocketAddr::from((
        [192, 0, 2, 10],
        40000,
    )))))
}

#[tokio::test]
async fn postgres_owner_reads_wait_for_disposition_before_evaluating_evidence() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    db.exec("UPDATE accounts SET email_verified_at=now()", &[])
        .await;
    db.exec(
        "INSERT INTO world_status(id,name) VALUES($1::uuid,'Journal world')",
        &[WORLD],
    )
    .await;
    db.exec(
        "INSERT INTO roles (key) VALUES ('restore_test_operator')",
        &[],
    )
    .await;
    db.exec(
        "INSERT INTO role_permissions (role_id, permission)
         SELECT id, permission FROM roles CROSS JOIN unnest(ARRAY['admin.access','game.player.manage']) permission
         WHERE key='restore_test_operator'",
        &[],
    ).await;
    db.exec(
        "INSERT INTO account_roles (account_id, role_id)
         SELECT $1::uuid, id FROM roles WHERE key='restore_test_operator'",
        &[BUYER],
    )
    .await;

    // The fixture owner predates create receipts and uses the accepted baseline.
    let now = db_now(&db).await;
    let ingest = app(&db, Arc::new(DbClock::new(db.pool.clone())), true);
    let at = (now - 500).to_string();
    let stamina = progress("record-stamina.valid.json").replace(&PROGRESS_NOW.to_string(), &at);
    let watermark =
        progress("watermark-baseline.valid.json").replace(&PROGRESS_NOW.to_string(), &at);
    assert_eq!(record(&ingest, &stamina).await.0, StatusCode::OK);
    assert_eq!(
        post(
            &ingest,
            PROGRESS_SAN,
            http::PROGRESS_WATERMARK_PATH,
            &watermark
        )
        .await
        .0,
        StatusCode::OK
    );
    let owner = session_cookie(&db.pool, id(SELLER)).await;
    let other = session_cookie(&db.pool, id(BUYER)).await;

    let mut dispositions = 0;
    let progress_off = progress_routes(&db.pool, false);
    let progress_on = progress_routes(&db.pool, true);
    let items_off = item_routes(&db.pool, false);
    let items_on = item_routes(&db.pool, true);
    for lang in ["en", "pl"] {
        let journal = format!("/{lang}/account/journal");
        let selected = format!("{journal}?character={CHARACTER}");
        let (status, html) = page(&progress_off, &owner, &journal).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("name=\"_csrf\""));
        assert!(!html.contains(CHARACTER));
        for (app, cookie, path, expected) in [
            (
                &progress_off,
                &owner,
                selected.clone(),
                StatusCode::NOT_FOUND,
            ),
            (
                &progress_on,
                &other,
                selected.clone(),
                StatusCode::NOT_FOUND,
            ),
            (
                &progress_on,
                &owner,
                format!("{journal}?character=invalid"),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            assert_eq!(page(app, cookie, &path).await.0, expected, "{path}");
        }

        let (status, html) = during_disposition(
            &db,
            "progress selection",
            page(&progress_on, &owner, &selected),
        )
        .await;
        dispositions += 1;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&format!("value=\"{CHARACTER}\" selected")));
        assert!(html.contains("<dd>2400</dd>"));

        let index = format!("/{lang}/account/journal/items");
        let panels = [
            format!("/{lang}/panel/items/{WORLD}/{CHARACTER}"),
            format!("/{lang}/panel/history/{WORLD}/market/{CHARACTER}"),
            format!("/{lang}/panel/history/{WORLD}/trades/{CHARACTER}"),
            format!("/{lang}/panel/history/{WORLD}/bank"),
        ];
        let (status, html) = page(&items_off, &owner, &index).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains("/panel/"));

        let (status, html) =
            during_disposition(&db, "item links", page(&items_on, &owner, &index)).await;
        dispositions += 1;
        assert_eq!(status, StatusCode::OK);
        for path in panels {
            assert!(html.contains(&path));
            assert_eq!(
                page(&items_off, &owner, &path).await.0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                during_disposition(&db, &path, page(&items_on, &owner, &path))
                    .await
                    .0,
                StatusCode::SERVICE_UNAVAILABLE
            );
            dispositions += 1;
            if path.ends_with(CHARACTER) {
                assert_eq!(
                    page(&items_on, &other, &path).await.0,
                    StatusCode::NOT_FOUND
                );
            }
        }
        let bad_panel = format!("/{lang}/panel/items/{WORLD}/invalid");
        assert_eq!(
            page(&items_on, &owner, &bad_panel).await.0,
            StatusCode::BAD_REQUEST
        );
    }

    let pool = db.pool.clone();
    let export = during_disposition(&db, "journal export", async move {
        crate::journal_export::assemble_from_lookup(&pool, id(SELLER), |key| {
            match key {
                crate::journal_export::ENABLED | "OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED" => {
                    Some("true")
                }
                PROGRESS_SOURCE => Some(PROGRESS_AUTHORITY),
                FAMILIES => Some("stamina"),
                _ => None,
            }
            .map(str::to_owned)
        })
        .await
    })
    .await
    .unwrap();
    dispositions += 1;
    let export = serde_json::to_value(export).unwrap();
    assert_eq!(export["g11"]["stamina"]["availability"], "available");
    assert_eq!(
        export["g11"]["stamina"]["records"][0]["character_id"],
        CHARACTER
    );
    assert_eq!(
        export["g11"]["stamina"]["records"][0]["facts"]["stamina_minutes"],
        2400
    );

    let pool = db.pool.clone();
    let evidence = during_disposition(&db, "collection detail", async move {
        CollectionEvidence::read(
            pool.begin().await.unwrap(),
            id(SELLER),
            id(CHARACTER),
            ITEMS_AUTHORITY,
            PROGRESS_AUTHORITY,
        )
        .await
    })
    .await
    .unwrap();
    dispositions += 1;
    assert_eq!(evidence.inventory_updated_ms, None);
    assert_eq!(evidence.bestiary_feed_updated_ms, None);

    let pool = db.pool.clone();
    let bestiary = during_disposition(&db, "collection bestiary", async move {
        let mut tx = pool.begin().await.unwrap();
        CollectionEvidence::bestiary(&mut tx, id(SELLER), id(CHARACTER), PROGRESS_AUTHORITY).await
    })
    .await;
    dispositions += 1;
    assert!(matches!(bestiary, Err(Error::Unavailable)));
    for (actor, character, expected) in [
        (id(BUYER), id(CHARACTER), Error::Denied),
        (id(SELLER), Uuid::nil(), Error::Invalid),
    ] {
        let mut tx = db.pool.begin().await.unwrap();
        assert_eq!(
            CollectionEvidence::bestiary(&mut tx, actor, character, PROGRESS_AUTHORITY)
                .await
                .unwrap_err(),
            expected
        );
    }
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_dispositions")
            .await,
        dispositions
    );
    assert_eq!(
        db.count(
            "SELECT count(*) FROM audit_log WHERE action='character.restore_queue.disposition'"
        )
        .await,
        dispositions
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 1);
    assert_eq!(db.count("SELECT count(*) FROM pd_streams WHERE family='stamina' AND baseline_complete AND published_through=1").await, 1);
    db.close().await;
}
