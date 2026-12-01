use axum::http::StatusCode;
use oteryn_world::catalog::{self, CatalogStore, Fence, Source};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[path = "../../../crates/world/tests/support/catalog.rs"]
mod catalog_fixture;

#[tokio::test]
async fn postgres_search_uses_native_catalogue_and_readiness()
-> Result<(), Box<dyn std::error::Error>> {
    let started = std::time::Instant::now();
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!(
        "search_native_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    );
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(4)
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
    oteryn_db::migrate(&pool).await?;
    let fixture = catalog_fixture::supported();
    let fence = Fence {
        snapshot_id: fixture.text("snapshot_id"),
        source_revision: fixture.text("source_revision"),
        authority_epoch: fixture.text("authority_epoch"),
        ruleset_id: fixture.text("ruleset_id"),
        content_profile_id: fixture.text("content_profile_id"),
    };
    let candidate = catalog::verify(&fixture.bytes, &fixture.sidecar, &fence)?;
    candidate.persist_inactive(&pool).await?;
    candidate.publish(&pool).await?;
    sqlx::raw_sql("INSERT INTO world_versions(id,source_commit,status) VALUES ('00000000-0000-0000-0000-000000000051',repeat('b',40),'ready'); UPDATE world_active_version SET version_id='00000000-0000-0000-0000-000000000051'; INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES ('00000000-0000-0000-0000-000000000051','Item','legacy-sword','{\"name\":\"Legacy Sword\"}',true); INSERT INTO world_visibility(kind,key,allowed) VALUES ('Item','legacy-sword',true),('Item','oteryn:item.training_sword',true)").execute(&pool).await?;
    let ready = Arc::new(AtomicBool::new(true));
    let store = CatalogStore::new(
        pool.clone(),
        Some(Source::local(
            std::path::PathBuf::new(),
            fence,
            fixture.sha256(),
        )),
    )
    .with_readiness(ready.clone());
    let selection: oteryn_web::search::SelectionReader = Arc::new({
        let store = store.clone();
        move || {
            let store = store.clone();
            Box::pin(async move {
                store
                    .active_version_id()
                    .await
                    .map(|v| v.map(|v| v.to_string()))
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
            })
        }
    });
    let reader: oteryn_web::search::WorldReader = Arc::new(move |kind, key| {
        let store = store.clone();
        Box::pin(async move {
            if !store
                .available(&kind)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            {
                return Ok(None);
            }
            store
                .get_entity(&kind, &key)
                .await
                .map(|v| v.map(|e| oteryn_web::search::world_title(&e.data, &e.key, "en")))
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        })
    });
    // A projected row alone cannot grant an unsupported catalogue capability.
    sqlx::raw_sql("INSERT INTO world_entities(version_id,kind,key,data,publishable) SELECT version_id,'NPC','sword-trader','{\"name\":\"Sword Trader\"}',true FROM world_catalog_versions; INSERT INTO world_visibility(kind,key,allowed) VALUES('NPC','sword-trader',true)").execute(&pool).await?;
    let hits = oteryn_web::search::world_search_selected(
        &pool,
        "en",
        "sword",
        1,
        reader.clone(),
        selection.clone(),
    )
    .await
    .map_err(|_| "search refused")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Training Sword");
    assert!(!hits[0].href.contains("legacy"));
    ready.store(false, Ordering::Release);
    for query in ["sword", "absent"] {
        assert!(matches!(
            oteryn_web::search::world_search_selected(
                &pool,
                "en",
                query,
                1,
                reader.clone(),
                selection.clone()
            )
            .await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        ));
    }
    ready.store(true, Ordering::Release);
    let flipping_reader: oteryn_web::search::WorldReader = Arc::new({
        let reader = reader.clone();
        let ready = ready.clone();
        move |kind, key| {
            let reader = reader.clone();
            let ready = ready.clone();
            Box::pin(async move {
                let result = reader(kind, key).await;
                ready.store(false, Ordering::Release);
                result
            })
        }
    });
    assert!(matches!(
        oteryn_web::search::world_search_selected(
            &pool,
            "en",
            "training",
            1,
            flipping_reader,
            selection.clone()
        )
        .await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    ));
    ready.store(true, Ordering::Release);
    sqlx::query("UPDATE world_catalog_candidates SET source_revision=repeat('c',40)")
        .execute(&pool)
        .await?;
    assert!(matches!(
        oteryn_web::search::world_search_selected(&pool, "en", "sword", 1, reader, selection).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    ));
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    root.close().await;
    eprintln!(
        "postgres_search_uses_native_catalogue_and_readiness: {:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[path = "../src/operator_routes.rs"]
mod operator_routes;

struct PuzzleServer {
    child: std::process::Child,
    address: std::net::SocketAddr,
}

impl PuzzleServer {
    fn start(
        database_url: &str,
        flags: &[(&str, &str)],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        use std::{net::TcpListener, process::Command, time::Duration};

        let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
        let mut log = tempfile::tempfile()?;
        for (key, _) in std::env::vars_os() {
            if key
                .to_str()
                .is_some_and(|key| key.starts_with("OTERYN_") || key.starts_with("PORTAL_"))
            {
                command.env_remove(key);
            }
        }
        let mut server = Self {
            child: command
                .arg("serve")
                .env("OTERYN_DATABASE_URL", database_url)
                .env("OTERYN_BIND", address.to_string())
                .env("OTERYN_ENV", "testing")
                .env("APP_ENV", "testing")
                .env("OTERYN_PUBLIC_ORIGIN", "https://localhost")
                .env("OTERYN_ADMIN_PANEL", "true")
                .env("OTERYN_ADMIN_HOST", "staff.example.invalid")
                .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "u".repeat(32))
                .env(
                    "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                    "https://localhost/unsubscribe",
                )
                .envs(flags.iter().copied())
                .stdout(log.try_clone()?)
                .stderr(log.try_clone()?)
                .spawn()?,
            address,
        };
        for _ in 0..100 {
            if server
                .get("/healthz", "")
                .is_ok_and(|response| response.starts_with("HTTP/1.1 200"))
            {
                return Ok(server);
            }
            if let Some(status) = server.child.try_wait()? {
                use std::io::{Read, Seek};
                let mut diagnostic = String::new();
                log.rewind()?;
                log.read_to_string(&mut diagnostic)?;
                return Err(
                    format!("portal exited before readiness: {status}: {diagnostic}").into(),
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err("portal did not become ready".into())
    }

    fn get(&self, path: &str, cookie: &str) -> std::io::Result<String> {
        self.request("GET", "localhost", path, cookie)
    }

    fn request(
        &self,
        method: &str,
        host: &str,
        path: &str,
        cookie: &str,
    ) -> std::io::Result<String> {
        use std::{
            io::{Read, Write},
            net::TcpStream,
            time::Duration,
        };

        let mut socket = TcpStream::connect_timeout(&self.address, Duration::from_secs(2))?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        write!(
            socket,
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        let mut response = String::new();
        socket.read_to_string(&mut response)?;
        Ok(response)
    }
}

impl Drop for PuzzleServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn postgres_operator_contributions_require_staff_guards()
-> Result<(), Box<dyn std::error::Error>> {
    check_staff_and_player_puzzles("OTERYN_WORLD_ENABLED", "true").await
}

#[tokio::test]
async fn postgres_legacy_world_flag_serves_staff_published_puzzles_in_both_locales()
-> Result<(), Box<dyn std::error::Error>> {
    check_staff_and_player_puzzles("PORTAL_WORLD_ENABLED", "1").await
}

async fn check_staff_and_player_puzzles(
    world_flag: &str,
    world_value: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        Router,
        body::Body,
        http::{Request, header},
        routing::post,
    };
    use oteryn_admin::rbac::{MutationAuthorization, Permission};
    use oteryn_identity::mfa::{digest, random_token};
    use tower::ServiceExt;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").map_err(|_| "missing test database")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("operator_mount_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let pool = PgPool::connect_with(
        root.connect_options()
            .as_ref()
            .clone()
            .options([("search_path", schema.as_str())]),
    )
    .await?;
    let result = async {
        oteryn_db::migrate(&pool).await?;
        let actor: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts (email,password_hash,status,locale,email_verified_at)
             VALUES ('operator@example.invalid','fixture-hash','active','en',now()) RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let role: uuid::Uuid =
            sqlx::query_scalar("INSERT INTO roles (key) VALUES ('composition_test') RETURNING id")
                .fetch_one(&pool)
                .await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
            .bind(actor)
            .bind(role)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO role_permissions (role_id,permission) SELECT $1,unnest($2::text[])")
            .bind(role)
            .bind([Permission::Access.as_str(), Permission::PublishEvents.as_str()])
            .execute(&pool)
            .await?;
        let bearer = random_token()?;
        let csrf = random_token()?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                      user_agent_summary,csrf_token,authorization_generation)
             SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour',
                    'test',$2,native_security_generation FROM accounts WHERE id=$3",
        )
        .bind(digest(&bearer))
        .bind(&csrf)
        .bind(actor)
        .execute(&pool)
        .await?;
        let cookie = format!("{}={bearer}", oteryn_web::session::COOKIE_NAME);
        let grant = random_token()?;
        let puzzle_path = "/admin/test-puzzles";
        let sets_path = "/admin/test-fixed-sets";
        let public_path = "/public-test";
        let public = Router::new().route(public_path, post(|| async { StatusCode::NO_CONTENT }));
        let contribution = |path, permission| {
            let route = post(|axum::Extension(_): axum::Extension<MutationAuthorization>| async {
                StatusCode::NO_CONTENT
            });
            Some((Router::new().route(path, route), permission))
        };
        let lookup = |key: &str| match key {
            "OTERYN_ADMIN_PANEL" | "OTERYN_DAILY_PUZZLES_ENABLED" | "OTERYN_COLLECTION_SETS_ENABLED" => {
                Some("true".into())
            }
            "OTERYN_ADMIN_HOST" => Some("staff.example.invalid".into()),
            "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
            _ => None,
        };
        let compose = |lookup: &dyn Fn(&str) -> Option<String>| {
            operator_routes::mount(
                public.clone(),
                pool.clone(),
                contribution(puzzle_path, Permission::PublishEvents),
                contribution(sets_path, Permission::ActivateStoreCatalog),
                lookup,
            )
        };
        let request = |path, host, session, token| {
            Request::post(path)
                .header(header::HOST, host)
                .header(header::ORIGIN, "https://staff.example.invalid")
                .header(header::COOKIE, session)
                .header("x-csrf-token", token)
                .body(Body::empty())
        };
        let app = compose(&lookup)?;
        let send = |path, host, session, token| {
            let app = app.clone();
            let request = request(path, host, session, token);
            async move { Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request?).await?.status()) }
        };
        assert_eq!(
            send(public_path, "public.example.invalid", "", "").await?,
            StatusCode::NO_CONTENT
        );
        for path in [puzzle_path, sets_path] {
            assert_eq!(
                send(path, "public.example.invalid", "", "").await?,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                send(path, "staff.example.invalid", "", "").await?,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                send(path, "staff.example.invalid", &cookie, &csrf).await?,
                StatusCode::FORBIDDEN
            );
        }
        sqlx::query(
            "WITH totp AS (
                INSERT INTO account_mfa_totp(account_id,secret,confirmed)
                VALUES ($1,decode('01','hex'),true) RETURNING generation
             )
             INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
             SELECT $2,$1,generation,$3,'grant',now()+interval '1 hour' FROM totp",
        )
        .bind(actor)
        .bind(digest(&grant))
        .bind(digest("fixture-hash"))
        .execute(&pool)
        .await?;
        sqlx::query(
            "UPDATE web_sessions s SET data=jsonb_build_object('mfa_grant',$1::text),
                authorization_generation=a.native_security_generation
             FROM accounts a WHERE s.id_hash=$2 AND a.id=s.account_id",
        )
        .bind(grant)
        .bind(digest(&bearer))
        .execute(&pool)
        .await?;
        assert_eq!(
            send(puzzle_path, "staff.example.invalid", &cookie, "").await?,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(puzzle_path, "staff.example.invalid", &cookie, &csrf).await?,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            send(sets_path, "staff.example.invalid", &cookie, &csrf).await?,
            StatusCode::FORBIDDEN
        );
        sqlx::query("INSERT INTO role_permissions (role_id,permission) VALUES ($1,$2)")
            .bind(role)
            .bind(Permission::ActivateStoreCatalog.as_str())
            .execute(&pool)
            .await?;
        assert_eq!(
            send(sets_path, "staff.example.invalid", &cookie, &csrf).await?,
            StatusCode::NO_CONTENT
        );
        for (path, flag) in [
            (puzzle_path, "OTERYN_DAILY_PUZZLES_ENABLED"),
            (sets_path, "OTERYN_COLLECTION_SETS_ENABLED"),
        ] {
            let feature_off = |key: &str| if key == flag { None } else { lookup(key) };
            let disabled = compose(&feature_off)?
                .oneshot(request(path, "staff.example.invalid", &cookie, &csrf)?)
                .await?;
            assert_eq!(disabled.status(), StatusCode::NOT_FOUND);
        }
        // Use the same configured composition as serve, with the real publisher.
        let publication_config = |key: &str| match key {
            key if key == world_flag => Some(world_value.into()),
            "OTERYN_COLLECTION_SETS_ENABLED" => None,
            _ => lookup(key),
        };
        let publication_app =
            operator_routes::mount_configured(Router::new(), pool.clone(), true, &publication_config)?;
        let publish = async |app: Router, host: &str, token: &str, payload: String| {
            let request = Request::post("/admin/puzzles/publish")
                .header(header::HOST, host)
                .header(header::ORIGIN, "https://staff.example.invalid")
                .header(header::COOKIE, &cookie)
                .header("x-csrf-token", token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload))?;
            Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request).await?)
        };
        let world = uuid::Uuid::now_v7();
        sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES($1,$2,'ready')")
            .bind(world)
            .bind("a".repeat(40))
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE world_active_version SET version_id=$1")
            .bind(world)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable)
                     VALUES ($1,'Item','ore','{}',true),($1,'Item','ruby','{}',true)")
            .bind(world)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO world_visibility(kind,key,allowed)
                     VALUES ('Item','ore',true),('Item','ruby',true)")
            .execute(&pool)
            .await?;
        let day: time::Date = sqlx::query_scalar("SELECT (now() AT TIME ZONE 'UTC')::date")
            .fetch_one(&pool)
            .await?;
        let document = serde_json::json!({
            "day": day.to_string(),
            "definition": {
                "kind": "quiz", "world_version": world,
                "question": {"en":"Which mineral is red?", "pl":"Który minerał jest czerwony?"},
                "clue": {"en":"A gemstone", "pl":"Kamień szlachetny"},
                "choices": [
                    {"label":{"en":"Ore","pl":"Ruda"},"source":{"kind":"Item","key":"ore"}},
                    {"label":{"en":"Ruby","pl":"Rubin"},"source":{"kind":"Item","key":"ruby"}}
                ],
                "correct_choice": 1
            }
        });
        let payload = document.to_string();
        let staff_host = "staff.example.invalid";
        let submit = |token, body| publish(publication_app.clone(), staff_host, token, body);
        for flag in ["OTERYN_DAILY_PUZZLES_ENABLED", world_flag] {
            let off = |key: &str| if key == flag { None } else { publication_config(key) };
            let disabled = operator_routes::mount_configured(Router::new(), pool.clone(), false, &off)?;
            assert_eq!(
                publish(disabled, staff_host, &csrf, payload.clone()).await?.status(),
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(
            publish(publication_app.clone(), "public.example.invalid", &csrf, payload.clone())
                .await?.status(),
            StatusCode::NOT_FOUND
        );
        // The fixture continues to have only event/catalog grants here.
        assert_eq!(submit(&csrf, payload.clone()).await?.status(), StatusCode::FORBIDDEN);
        sqlx::query("INSERT INTO role_permissions (role_id,permission) VALUES ($1,$2)")
            .bind(role)
            .bind(Permission::PublishWiki.as_str())
            .execute(&pool)
            .await?;
        assert_eq!(submit("", payload.clone()).await?.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            submit(&csrf, payload.replace(&day.to_string(), "not-a-date")).await?.status(),
            StatusCode::BAD_REQUEST
        );
        let mut duplicate_choice = document;
        duplicate_choice["definition"]["choices"][1]["source"] =
            serde_json::json!({"kind":"items","key":"ore"});
        assert_eq!(
            submit(&csrf, duplicate_choice.to_string()).await?.status(),
            StatusCode::BAD_REQUEST
        );
        let mut held = pool.begin().await?;
        oteryn_minigames::puzzles::Puzzles::lock_publication_day(&mut held, day).await?;
        assert_eq!(
            submit(&csrf, payload.clone()).await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        held.rollback().await?;
        let response = submit(&csrf, payload.clone()).await?;
        assert_eq!(response.status(), StatusCode::CREATED);
        let json: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
        let id: uuid::Uuid = serde_json::from_value(json["id"].clone())?;
        assert_eq!(submit(&csrf, payload).await?.status(), StatusCode::CONFLICT);
        let ids: Vec<uuid::Uuid> = sqlx::query_scalar("SELECT id FROM puzzles_daily")
            .fetch_all(&pool)
            .await?;
        assert_eq!(ids, [id]);
        let (audit_actor, fields): (uuid::Uuid, serde_json::Value) = sqlx::query_as(
            "SELECT actor,after FROM audit_log WHERE action='puzzles.daily.published' AND target=$1",
        )
        .bind(id.to_string())
        .fetch_one(&pool)
        .await?;
        assert_eq!(audit_actor, actor);
        assert_eq!(fields, serde_json::json!({
            "day": day.to_string(), "kind": "quiz", "world_version": world,
        }));
        sqlx::query(
            "WITH season AS (
                INSERT INTO pass_seasons (id,starts_at,ends_at,price)
                VALUES ($1,now()-interval '1 day',now()+interval '44 days',10) RETURNING id
             )
             INSERT INTO pass_challenges (id,season_id,source,metric,target,xp)
             SELECT $2,id,'portal','daily_puzzles.solved',2,5 FROM season",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(uuid::Uuid::now_v7())
        .execute(&pool)
        .await?;
        let separator = if url.contains('?') { "&" } else { "?" };
        let database_url = format!("{url}{separator}options=-c%20search_path%3D{schema}");
        let daily = ("OTERYN_DAILY_PUZZLES_ENABLED", "true");
        let world = (world_flag, world_value);
        let veto = if world_flag == "OTERYN_WORLD_ENABLED" {
            ("PORTAL_WORLD_ENABLED", "0")
        } else {
            ("OTERYN_WORLD_ENABLED", "false")
        };
        // Each configuration starts a new process against the same committed puzzle.
        for (enabled, flags) in [
            (true, vec![daily, world]),
            (false, vec![world]),
            (false, vec![daily]),
            (false, vec![daily, world, veto]),
            (true, vec![daily, world]),
        ] {
            let mut flags = flags;
            flags.push(("OTERYN_SEASON_PASS_ENABLED", "true"));
            let server = PuzzleServer::start(&database_url, &flags)?;
            for (lang, question) in [
                ("pl", "Który minerał jest czerwony?"),
                ("en", "Which mineral is red?"),
            ] {
                let path = format!("/{lang}/puzzles");
                let response = server.get(&path, &cookie)?;
                let expected = if enabled { "HTTP/1.1 200" } else { "HTTP/1.1 404" };
                assert!(
                    response.starts_with(expected),
                    "{path}: expected {expected}, got {}", response.lines().next().unwrap_or_default()
                );
                if enabled {
                    assert!(response.contains(question), "{path} missing published question");
                    assert!(response.contains(&format!("{path}/{id}/answer")));
                    assert!(server.get(&path, "")?.starts_with("HTTP/1.1 303"));
                } else {
                    assert!(server.get(&format!("{path}/{id}/image"), &cookie)?.starts_with("HTTP/1.1 404"));
                    assert!(server.request("POST", "localhost", &format!("{path}/{id}/answer"), &cookie)?.starts_with("HTTP/1.1 404"));
                }
                for page in [format!("/{lang}/"), format!("/{lang}/pass")] {
                    let response = server.get(&page, &cookie)?;
                    assert!(
                        response.starts_with("HTTP/1.1 200"),
                        "{page}: {}", response.lines().next().unwrap_or_default()
                    );
                    assert_eq!(response.contains(&format!("href=\"{path}\"")), enabled, "{page}");
                }
            }
            let staff = server.request("POST", staff_host, "/admin/puzzles/publish", "")?;
            let expected = if enabled { "HTTP/1.1 403" } else { "HTTP/1.1 404" };
            assert!(
                staff.starts_with(expected),
                "staff publication: expected {expected}, got {}", staff.lines().next().unwrap_or_default()
            );
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}
