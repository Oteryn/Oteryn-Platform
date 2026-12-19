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

    fn approval(
        &self,
        current: &str,
        revision: &str,
        generation: i64,
        request: &str,
    ) -> Result<Request<Body>, axum::http::Error> {
        Request::post(ROUTE)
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
    let app = crate::web::configured_guard_from(
        activation(pool.clone()),
        pool.clone(),
        Permission::ActivateStoreCatalog,
        &|key| match key {
            "OTERYN_ADMIN_PANEL" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("01".repeat(32)),
            _ => None,
        },
    )?
    .layer(Extension(oteryn_ui::Registry::default().chrome(
        "en",
        ROUTE,
        oteryn_ui::Account::Anonymous,
    )));

    for (request, status) in [
        (
            importer.approval("", first, 0, "new")?,
            StatusCode::FORBIDDEN,
        ),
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
    for staff in [&importer, &approver] {
        let response = app
            .clone()
            .oneshot(
                Request::get(ROUTE)
                    .header(header::HOST, "staff.test")
                    .header(header::COOKIE, &staff.cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 100_000).await?;
        let body = std::str::from_utf8(&body)?;
        assert_eq!(body.contains(first), staff.id == approver.id);
        assert_eq!(body.contains(next), staff.id == importer.id);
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
    assert_eq!(
        app.clone()
            .oneshot(requester.approval("", first, 0, "new")?)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let request_id: Uuid = sqlx::query_scalar(
        "SELECT request_id FROM store_catalog_browser_activation_requests WHERE catalog_revision=$1",
    )
    .bind(first)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        app.clone()
            .oneshot(approver.approval("", first, 0, &request_id.to_string())?)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let generation: i64 = sqlx::query_scalar(GENERATION).fetch_one(&pool).await?;
    assert!(generation > 0);
    assert_eq!(
        app.clone()
            .oneshot(approver.approval(first, first, generation, "new")?)
            .await?
            .status(),
        StatusCode::SEE_OTHER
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
        offer_proposals: vec![],
        revisions: vec![],
        next_revision: None,
        activation: false,
        browser_checkout_enabled: false,
        checkout_unit_kinds: vec!["PREMIUM_TIME".into()],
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

    page.checkout_unit_kinds = vec!["ITEM".into()];
    assert!(
        page.render()?
            .contains("<p>Browser Store checkout · Unavailable for purchase</p>")
    );

    page.checkout_unit_kinds = vec!["PREMIUM_TIME".into()];
    page.offers[0].purchasable = false;
    assert!(
        page.render()?
            .contains("<p>Browser Store checkout · Unavailable for purchase</p>")
    );
    Ok(())
}
