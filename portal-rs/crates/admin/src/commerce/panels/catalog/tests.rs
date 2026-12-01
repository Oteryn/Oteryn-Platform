use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;
use tower::ServiceExt;

const ROUTE: &str = "/admin/store-activation";
const GAME_CATALOG: &str =
    include_str!("../../../../../store/tests/fixtures/game-runtime-catalogue.json");

struct Staff {
    id: Uuid,
    cookie: String,
    csrf: String,
}

impl Staff {
    async fn new(pool: &PgPool, email: &str) -> Result<Self, sqlx::Error> {
        let id = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
             VALUES ($1,'test-only','active',now(),'en') RETURNING id",
        )
        .bind(email)
        .fetch_one(pool)
        .await?;
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id)
             SELECT $1,id FROM roles WHERE key='platform_admin'",
        )
        .bind(id)
        .execute(pool)
        .await?;
        let (proof, cookie) = crate::test_staff::proof_with_cookie(pool, id).await?;
        let csrf = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
            .bind(proof.session_hash.as_slice())
            .fetch_one(pool)
            .await?;
        Ok(Self { id, cookie, csrf })
    }

    fn page(&self, path: &str) -> Result<Request<Body>, axum::http::Error> {
        Request::get(path)
            .header(header::HOST, "staff.test")
            .header(header::COOKIE, &self.cookie)
            .body(Body::empty())
    }

    fn approval(
        &self,
        current: &str,
        revision: &str,
        generation: i64,
        request: &str,
    ) -> Result<Request<Body>, axum::http::Error> {
        Request::post(format!("{ROUTE}?lang=pl"))
            .header(header::HOST, "staff.test")
            .header(header::ORIGIN, "https://staff.test")
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("x-csrf-token", &self.csrf)
            .body(Body::from(format!(
                "current={current}&revision={revision}&generation={generation}&request={request}&reason=game_catalog_verified"
            )))
    }
}

#[tokio::test]
async fn postgres_catalog_activation_requires_independent_approval_at_current_generation()
-> Result<(), Box<dyn std::error::Error>> {
    const CASE: &str = "OTERYN_TEST_CATALOG_ACTIVATION_FLAG";
    const FLAG: &str = "OTERYN_PANEL_STORE_CATALOG_ENABLED";
    let Ok(flag) = std::env::var(CASE) else {
        for flag in ["false", "true"] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    concat!(
                        module_path!(),
                        "::postgres_catalog_activation_requires_independent_approval_at_current_generation"
                    ).trim_start_matches("oteryn_admin::"),
                    "--nocapture",
                ])
                .env(CASE, flag)
                .env(FLAG, flag)
                .env("OTERYN_ADMIN_PANEL", "true")
                .env("OTERYN_ADMIN_HOST", "staff.test")
                .env("OTERYN_MFA_KEY", "01".repeat(32))
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed;"),
                "{FLAG}={flag}: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return Ok(());
    };

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("staff_catalog_{}", Uuid::now_v7().simple());
    oteryn_db::test_support::create_fixture_schema(&root, &schema).await?;
    let path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let importer = Staff::new(&pool, "catalog-importer@example.test").await?;
    let approver = Staff::new(&pool, "catalog-approver@example.test").await?;
    let requester = Staff::new(&pool, "catalog-requester@example.test").await?;
    let first = Catalog::parse(GAME_CATALOG.as_bytes())?;
    let next = Catalog::parse(
        GAME_CATALOG
            .replace("\"price\": 450", "\"price\": 451")
            .as_bytes(),
    )?;
    let mut tx = pool.begin().await?;
    for (catalog, staff) in [(&first, &importer), (&next, &approver)] {
        assert!(oteryn_store::catalog::insert_revision(&mut tx, catalog, staff.id).await?);
    }
    let mismatched = "a".repeat(64);
    sqlx::query(
        "INSERT INTO store_price_list_imports(catalog_revision,canonical_bytes,imported_by)
         VALUES($1,$2,$3)",
    )
    .bind(&mismatched)
    .bind(first.canonical_bytes())
    .bind(importer.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let (first, next) = (first.revision(), next.revision());
    let router = || -> Result<Router, Box<dyn std::error::Error>> {
        Ok(crate::web::configured_router(pool.clone())?
            .merge(super::super::configured(pool.clone())?)
            .layer(Extension(Chrome::default())))
    };
    let app = router()?;

    let admin = app.clone().oneshot(importer.page("/admin")?).await?;
    assert_eq!(admin.status(), StatusCode::OK);
    let admin = to_bytes(admin.into_body(), 200_000).await?;
    let admin = std::str::from_utf8(&admin)?;
    assert_eq!(admin.contains(ROUTE), flag == "true");
    if flag == "false" {
        for request in [
            importer.page(ROUTE)?,
            importer.approval("", first, 0, "new")?,
        ] {
            assert_eq!(
                app.clone().oneshot(request).await?.status(),
                StatusCode::NOT_FOUND
            );
        }
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM store_catalog_activation_requests")
                .fetch_one(&pool)
                .await?;
        assert_eq!(count, 0);
        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
        return Ok(());
    }
    assert_eq!(flag, "true");

    for (request, status) in [
        (
            approver.approval("", "bad", 0, "new")?,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            approver.approval("", &"0".repeat(64), 0, "new")?,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            approver.approval("", &mismatched, 0, "new")?,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let response = app.clone().oneshot(request).await?;
        assert_eq!(
            response.status(),
            status,
            "location: {:?}",
            response.headers().get(header::LOCATION)
        );
    }
    for (staff, revision) in [(&importer, first), (&approver, next)] {
        let response = app
            .clone()
            .oneshot(staff.page(&format!("{ROUTE}?lang=pl"))?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 100_000).await?;
        let body = std::str::from_utf8(&body)?;
        assert!(body.contains("<html lang=\"pl\">"));
        assert!(body.contains("Poproś o aktywację"));
        assert!(body.contains(&format!(
            "name=\"revision\" value=\"{revision}\">\n<input type=\"hidden\" name=\"request\" value=\"new\""
        )));
        assert!(!body.contains(&mismatched));
    }
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(CURRENT)
            .fetch_one(&pool)
            .await?,
        None
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(GENERATION)
            .fetch_one(&pool)
            .await?,
        0
    );
    for (staff, revision) in [(&importer, first), (&requester, next)] {
        let response = app
            .clone()
            .oneshot(staff.approval("", revision, 0, "new")?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("{ROUTE}?lang=pl")
        );
    }
    let request_id: Uuid = sqlx::query_scalar(
        "SELECT request_id FROM store_catalog_activation_requests WHERE catalog_revision=$1",
    )
    .bind(first)
    .fetch_one(&pool)
    .await?;
    let other_request: Uuid = sqlx::query_scalar(
        "SELECT request_id FROM store_catalog_activation_requests WHERE catalog_revision=$1",
    )
    .bind(next)
    .fetch_one(&pool)
    .await?;
    // Rebuild the router before reading or approving the durable requests.
    drop(app);
    let app = router()?;
    let page = app
        .clone()
        .oneshot(approver.page(&format!("{ROUTE}?lang=pl"))?)
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let body = to_bytes(page.into_body(), 100_000).await?;
    let body = std::str::from_utf8(&body)?;
    assert!(body.contains(next));
    assert!(body.contains("Oczekuje na zatwierdzenie przez drugą osobę"));
    assert!(!body.contains(&other_request.to_string()));
    assert!(body.contains(&request_id.to_string()));
    assert_eq!(
        app.clone()
            .oneshot(approver.approval("", next, 0, &other_request.to_string())?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(GENERATION)
            .fetch_one(&pool)
            .await?,
        0
    );
    assert_eq!(
        app.clone()
            .oneshot(approver.approval("", first, 0, &request_id.to_string())?)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let generation: i64 = sqlx::query_scalar(GENERATION).fetch_one(&pool).await?;
    assert!(generation > 0);
    for staff in [&importer, &approver] {
        assert_eq!(
            app.clone()
                .oneshot(staff.approval(first, first, generation, "new")?)
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM store_catalog_activation_requests WHERE generation=$1",
        )
        .bind(generation)
        .fetch_one(&pool)
        .await?,
        0
    );

    // Simulate two CLI activations while the browser POST waits on the pointer.
    // The pointer comes back to the same revision, so only generation detects staleness.
    let mut writer = pool.begin().await?;
    lock_current(&mut writer, first)
        .await
        .map_err(|error| format!("fixture could not lock the active revision: {error:?}"))?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    let pending = tokio::spawn(
        app.clone()
            .oneshot(importer.approval(first, next, generation, "new")?),
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            ).bind(pid).fetch_one(&pool).await?;
            if waiting {
                break Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await??;
    for (before, after) in [(first, next), (next, first)] {
        sqlx::query(
            "INSERT INTO store_catalog_activations(previous_revision,catalog_revision,actor_id,activation_id)
             VALUES($1,$2,$3,uuidv7())",
        ).bind(before).bind(after).bind(importer.id).execute(&mut *writer).await?;
        sqlx::query(
            "UPDATE store_active_catalog SET catalog_revision=$1,activated_by=$2 WHERE id=1",
        )
        .bind(after)
        .bind(importer.id)
        .execute(&mut *writer)
        .await?;
    }
    writer.commit().await?;
    assert_eq!(pending.await??.status(), StatusCode::CONFLICT);
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(CURRENT)
            .fetch_one(&pool)
            .await?
            .as_deref(),
        Some(first)
    );
    let audit: Vec<(Uuid, Option<String>, String, String, bool)> = sqlx::query_as(
        "SELECT a.actor, a.before->>'revision', a.after->>'revision', a.staff_reason,
                c.activation_id IS NOT NULL
         FROM audit_log a LEFT JOIN store_catalog_activations c ON c.activation_id::text=a.target
          AND c.actor_id=a.actor AND c.catalog_revision=a.after->>'revision'
         WHERE a.action='store.catalog.activated' AND a.staff_reason IS NOT NULL",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        audit,
        [(
            approver.id,
            None,
            first.to_owned(),
            "game_catalog_verified".into(),
            true
        )]
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM store_catalog_activations")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 3);
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

use oteryn_store::catalog::Unit;

#[test]
fn catalog_activation_form_requires_explicit_request_or_approval() -> Result<(), Error> {
    let id = Uuid::now_v7();
    assert_eq!(
        ActivationDecision::parse("new")?,
        ActivationDecision::Request
    );
    assert_eq!(
        ActivationDecision::parse(&id.to_string())?,
        ActivationDecision::Approve(id)
    );
    for value in ["", "approve", "bad"] {
        assert!(matches!(
            ActivationDecision::parse(value),
            Err(Error::Invalid)
        ));
    }
    Ok(())
}

#[test]
fn catalog_browser_checkout_requires_enabled_checkout_and_eligible_offer()
-> Result<(), askama::Error> {
    let mut page = Page {
        chrome: Chrome {
            lang: "en".into(),
            ..Chrome::default()
        },
        title: "commerce-catalog",
        csrf: String::new(),
        current: String::new(),
        generation: 0,
        offers: vec![Offer {
            offer_key: "premium-time".into(),
            currency: "COINS".into(),
            unit_price: "25".into(),
            max_quantity: 1,
            purchasable: true,
            units: vec![Unit {
                product_id: "oteryn.premium_time".into(),
                product_version: "1".into(),
                unit_kind: "PREMIUM_TIME".into(),
                grant_key: "premium_time".into(),
                grant_revision: "1".into(),
                quantity: 5,
            }],
        }],
        proposals: vec![],
        revisions: vec![],
        next_revision: None,
        activation: false,
        browser_checkout_enabled: false,
    };
    assert!(
        page.render()?
            .contains("<p>Browser Store checkout · Unavailable for purchase</p>")
    );

    page.browser_checkout_enabled = true;
    assert!(
        page.render()?
            .contains("<p>Browser Store checkout · Available for purchase</p>")
    );

    page.offers[0].purchasable = false;
    assert!(
        page.render()?
            .contains("<p>Browser Store checkout · Unavailable for purchase</p>")
    );
    Ok(())
}
