use super::*;

use crate::{
    console::access::{AccessSnapshot, Flags, PendingBackend, Policy, router},
    rbac::{AccountState, AccountStateReader, AccountStateUnavailable},
    web::{PanelConfig, StaffIdentity, StaffSession},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};

use oteryn_web::session::BrowserSession;

use serde_json::json;

use sqlx::{PgPool, postgres::PgPoolOptions};

use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone)]
struct Staff(Uuid);

impl StaffSession for Staff {
    async fn resolve(&self, _: &BrowserSession) -> Option<StaffIdentity> {
        Some(StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}

impl AccountStateReader for Staff {
    async fn authenticated_in(
        &self,
        _: &mut sqlx::PgConnection,
        context: CheckContext,
    ) -> Result<bool, AccountStateUnavailable> {
        Ok(context.account == self.0 && context.mfa_verified)
    }

    async fn state(&self, _: Uuid) -> Result<AccountState, AccountStateUnavailable> {
        Ok(AccountState::Active)
    }
}

#[derive(Clone)]
struct BackendFixture {
    platform: bool,
    game: bool,
    request: Uuid,
}

impl Backend for BackendFixture {
    async fn permitted(&self, _: CheckContext, permission: &'static str) -> bool {
        match permission {
            "audit.view" => self.platform,
            "game.audit.read" => self.game,
            _ => false,
        }
    }

    async fn advertised(&self, operation: &str) -> bool {
        operation == "admin.ledger.query"
    }

    async fn players(
        &self,
        actor: CheckContext,
        input: &crate::console::players::Input,
        operation: &'static str,
    ) -> Result<Option<crate::console::players::Snapshot>, Error> {
        PendingBackend.players(actor, input, operation).await
    }

    async fn ledger(
        &self,
        actor: CheckContext,
        _: &Filter,
    ) -> Result<Option<LedgerSnapshot>, Error> {
        assert!(self.game, "Game ledger called without game.audit.read");
        Ok(Some(LedgerSnapshot {
            query_id: self.request,
            rows: vec![LedgerRow {
                request_id: self.request,
                ledger_id: "verified-ledger-row".into(),
                admin: actor.account.to_string(),
                operation: "rbac.role.granted".into(),
                target: "fixture & target".into(),
                status: "succeeded".into(),
                observed_at: "2026-11-25T00:00:00Z".into(),
            }],
        }))
    }

    async fn access(&self) -> Result<AccessSnapshot, Error> {
        PendingBackend.access().await
    }

    async fn policy(&self, actor: CheckContext) -> Result<Option<Vec<Policy>>, Error> {
        PendingBackend.policy(actor).await
    }

    async fn approvals(
        &self,
        actor: CheckContext,
    ) -> Result<Option<Vec<crate::console::approvals::Pending>>, Error> {
        PendingBackend.approvals(actor).await
    }
}

async fn with_db() -> TestResult<Option<(PgPool, PgPool, String)>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL audit console test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(None);
    };
    let root = PgPoolOptions::new().connect(&url).await?;
    let schema = format!("audit_console_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = format!("SET search_path TO {schema}");
    let pool = PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(path)).execute(conn).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    Ok(Some((pool, root, schema)))
}

async fn cleanup(pool: PgPool, root: PgPool, schema: String) -> TestResult {
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

async fn app(pool: &PgPool, backend: BackendFixture) -> TestResult<(Router, Uuid)> {
    let actor = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'",
    )
    .bind(actor)
    .execute(pool)
    .await?;
    Ok((
        router(
            pool.clone(),
            Flags { console: true },
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Staff(actor),
            Staff(actor),
            backend,
        ),
        actor,
    ))
}

async fn get(app: &Router, path: &str) -> TestResult<(StatusCode, String)> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    let status = response.status();
    let html = String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
    Ok((status, html))
}

#[tokio::test]
async fn postgres_platform_audit_pages_ties_with_filters() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((pool, root, schema)) = with_db().await? else {
        return Ok(());
    };
    let (app, actor) = app(
        &pool,
        BackendFixture {
            platform: true,
            game: false,
            request: Uuid::now_v7(),
        },
    )
    .await?;
    let requests: Vec<_> = (1..=205).map(|n| Uuid::from_u128(1000 + n)).collect();
    let event_ids: Vec<_> = (1..=205)
        .map(|n| Uuid::from_u128(if n <= 5 { 500 + n } else { n }))
        .collect();
    sqlx::query(
        "INSERT INTO audit_log(id, actor, action, target, before, after, request_id, created_at)
         SELECT id, $1, 'rbac.role.granted', 'fixture & target', '{}', '{}', request,
                CASE WHEN position <= 5 THEN '2026-11-24T00:00:00Z'::timestamptz
                     ELSE '2026-11-25T00:00:00.123456Z'::timestamptz END
         FROM unnest($2::uuid[], $3::uuid[]) WITH ORDINALITY AS events(id, request, position)",
    )
    .bind(actor)
    .bind(&event_ids)
    .bind(&requests)
    .execute(&pool)
    .await?;
    let excluded: Vec<_> = (1..=3).map(|_| Uuid::now_v7()).collect();
    sqlx::query(
        "INSERT INTO audit_log(actor, action, target, before, after, request_id)
         VALUES (NULL, 'rbac.role.granted', 'fixture & target', '{}', '{}', $2),
                ($1, 'rbac.role.revoked', 'fixture & target', '{}', '{}', $3),
                ($1, 'rbac.role.granted', 'different target', '{}', '{}', $4)",
    )
    .bind(actor)
    .bind(excluded[0])
    .bind(excluded[1])
    .bind(excluded[2])
    .execute(&pool)
    .await?;

    let mut path = format!(
        "/admin/console/audit?lang=en&admin={actor}&operation=rbac.role.granted&target=fixture%20%26%20target"
    );
    let (status, _) = get(&app, &format!("{path}&before=bad")).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for (page, expected) in requests.rchunks(100).enumerate() {
        let (status, html) = get(&app, &path).await?;
        assert_eq!(status, StatusCode::OK);
        let mut remaining = html.as_str();
        for request in expected.iter().rev() {
            assert_eq!(
                html.matches(&request.to_string()).count(),
                1,
                "request {request}"
            );
            remaining = remaining
                .split_once(&request.to_string())
                .ok_or_else(|| format!("request {request} missing on page {}", page + 1))?
                .1;
        }
        for request in requests
            .iter()
            .filter(|request| !expected.contains(request))
            .chain(&excluded)
        {
            assert!(
                !html.contains(&request.to_string()),
                "unexpected request {request} on page {}",
                page + 1
            );
        }
        let next = html
            .split_once("rel=\"next\" href=\"")
            .and_then(|(_, link)| link.split_once('"'));
        if page < 2 {
            path = next
                .ok_or("more matching entries")?
                .0
                .replace("&amp;", "&")
                .replace("&#38;", "&");
        } else {
            assert!(next.is_none());
        }
    }
    cleanup(pool, root, schema).await
}

#[tokio::test]
async fn postgres_platform_audit_diff_and_game_ledger_permissions() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((pool, root, schema)) = with_db().await? else {
        return Ok(());
    };
    let request = Uuid::now_v7();
    for (platform, game) in [(true, false), (true, true), (false, true), (false, false)] {
        let (app, actor) = app(
            &pool,
            BackendFixture {
                platform,
                game,
                request,
            },
        )
        .await?;
        let after = json!({
            "assigned": true, "reset_token": "fixture-blocked-top-level",
            "role": {"token": "fixture-blocked-nested"},
            "reason": "fixture-blocked-free-text"
        });
        sqlx::query(
            "INSERT INTO audit_log(actor, action, target, before, after, request_id)
             VALUES ($1, 'rbac.role.granted', 'fixture & target', $2, $3, $4),
                    ($1, 'rbac.role.revoked', 'fixture & target', '{}', $5, $4),
                    ($1, 'fixture.unknown', 'fixture & target', $2, $3, $4),
                    ($1, 'rbac.role.granted', 'fixture & target', $2, $3, uuidv7())",
        )
        .bind(actor)
        .bind(json!({"assigned": false, "email": "fixture-blocked-before"}))
        .bind(after)
        .bind(request)
        .bind(json!({"assigned": "fixture-blocked-wrong-type"}))
        .execute(&pool)
        .await?;
        let path = format!("/admin/console/audit?lang=en&request_id={request}&admin={actor}");
        let (status, html) = get(&app, &path).await?;
        assert_eq!(
            status,
            if platform || game {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            }
        );
        assert_eq!(
            html.matches("assigned: false → true").count(),
            usize::from(platform)
        );
        assert_eq!(html.contains("verified-ledger-row"), game);
        assert_eq!(
            html.contains(&format!("{request} · verified-ledger-row")),
            game
        );
        assert!(!html.contains("fixture-blocked-"));
        assert!(!html.contains("reset_token"));
        assert!(!html.contains("fixture & target"));
    }
    cleanup(pool, root, schema).await
}

fn diff(lang: &str, action: &str, before: &Value, after: &Value) -> Vec<Change> {
    changes(lang, action, "terms-of-service", before, after)
}

#[tokio::test]
async fn postgres_audit_projects_only_fields_for_the_stored_action_and_target()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db =
        super::super::players::tests::Database::open(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
            .await?;
    let request_id = Uuid::now_v7();
    for (action, target, before, after) in [
        (
            "cms.news_updated",
            "news",
            json!({"body":"x".repeat(100_000),"body_pl":"y".repeat(100_000),"status":"active","title":"old"}),
            json!({"body":"x".repeat(100_000),"body_pl":"y".repeat(100_000),"title_pl":"new","totp_secret":"excluded"}),
        ),
        (
            "cms.page.saved",
            "draft-client-case-4821",
            Value::Null,
            json!({"body":"excluded", "title":"draft","legal_version":"discarded","legal_effective_date":"2020-01-01"}),
        ),
        (
            "cms.page.saved",
            "privacy-policy",
            json!({"body":"excluded"}),
            json!({"legal_version":"v1","legal_effective_date":"2020-01-01","title":"Policy"}),
        ),
        (
            "rbac.role.granted",
            "account",
            json!({"assigned":false,"permissions":["excluded"]}),
            json!({"assigned":true,"role":"00000000-0000-7000-8000-000000000001"}),
        ),
    ] {
        let mut tx = db.pool.begin().await?;
        crate::audit::append(
            &mut tx,
            crate::audit::Entry {
                context: crate::audit::AuditContext {
                    actor: None,
                    request_id,
                },
                action,
                target,
                before,
                after,
            },
        )
        .await?;
        tx.commit().await?;
    }
    let rows = platform_events(
        &db.pool,
        &Filter {
            request_id: Some(request_id),
            ..Default::default()
        },
        false,
    )
    .await?;
    assert_eq!(rows.len(), 4);
    assert_eq!(
        (&rows[3].before, &rows[3].after),
        (&json!({"title":"old"}), &json!({"title_pl":"new"}))
    );
    assert_eq!(
        (&rows[2].before, &rows[2].after),
        (&Value::Null, &json!({"title":"draft"}))
    );
    assert_eq!(
        (&rows[1].before, &rows[1].after),
        (
            &json!({}),
            &json!({"legal_version":"v1","legal_effective_date":"2020-01-01","title":"Policy"})
        )
    );
    assert_eq!(
        (&rows[0].before, &rows[0].after),
        (
            &json!({"assigned":false}),
            &json!({"assigned":true,"role":"00000000-0000-7000-8000-000000000001"})
        )
    );
    assert_eq!(rows[2].target, None);
    assert_eq!(rows[2].target_summary("en"), "Page target hidden");
    for (target, expected) in [("draft-client-case-4821", 0), ("privacy-policy", 1)] {
        let matching = platform_events(
            &db.pool,
            &Filter {
                request_id: Some(request_id),
                target: Some(target.into()),
                ..Default::default()
            },
            false,
        )
        .await?;
        assert_eq!(matching.len(), expected);
    }
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_audit_uses_only_the_route_pattern_for_historical_page_denials()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db =
        super::super::players::tests::Database::open(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
            .await?;
    let request_id = Uuid::now_v7();
    let path = "/admin/pages/draft-client-case-4821/en";
    let pattern = "/admin/pages/{slug}/{locale}";
    let mut tx = db.pool.begin().await?;
    crate::audit::append(
        &mut tx,
        crate::audit::Entry {
            context: crate::audit::AuditContext {
                actor: None,
                request_id,
            },
            action: "admin.access.denied",
            target: path,
            before: Value::Null,
            after: json!({"allowed":false}),
        },
    )
    .await?;
    tx.commit().await?;

    let mut filter = Filter {
        request_id: Some(request_id),
        ..Default::default()
    };
    let rows = platform_events(&db.pool, &filter, false).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].target_summary("en"), pattern);
    filter.target = Some(path.into());
    assert!(platform_events(&db.pool, &filter, false).await?.is_empty());
    filter.target = Some(pattern.into());
    assert_eq!(platform_events(&db.pool, &filter, false).await?.len(), 1);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_audit_normalizes_timestamp_offsets_and_fractional_seconds()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db =
        super::super::players::tests::Database::open(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
            .await?;
    let request_id = Uuid::now_v7();
    let equivalent_instants = [
        ("Jan 1 2020 00:00:00 UTC", "2020-01-01T00:00:00Z"),
        ("1 January 2020 00:00:00 EST", "2020-01-01T05:00:00Z"),
        ("Wed, 01 Jan 2020 00:00:00 GMT", "2020-01-01T00:00:00Z"),
        ("Wed Jan 01 00:00:00 2020 UTC", "2020-01-01T00:00:00Z"),
        ("Jan 1 2020 at 0:0:0 UTC", "2020-01-01T00:00:00Z"),
        ("Jan 1 2020 00:00:00 UTC on", "2020-01-01T00:00:00Z"),
        ("January 1, 2020 00:00:00 UTC", "2020-01-01T00:00:00Z"),
        ("2020 Jan 1 00:00:00 UTC", "2020-01-01T00:00:00Z"),
        ("2020/1/2 00:00:00 UTC", "2020-01-02T00:00:00Z"),
        ("2020 1 2 UTC", "2020-01-02T00:00:00Z"),
        ("2020.001 00:00:00 UTC", "2020-01-01T00:00:00Z"),
        ("20200101 00:00:00 UTC", "2020-01-01T00:00:00Z"),
        ("J2458850 00:00:00 UTC", "2020-01-01T00:00:00Z"),
        ("2020-01-01 00:00:00+0000", "2020-01-01T00:00:00Z"),
        ("2020-01-01 00:00:00 UTC", "2020-01-01T00:00:00Z"),
        ("2020-01-01 00:00:00 gmt", "2020-01-01T00:00:00Z"),
        ("2020-01-01 00:00:00 EST", "2020-01-01T05:00:00Z"),
        ("2020-01-01 America/New_York", "2020-01-01T05:00:00Z"),
        ("2020-01-01 00:00:00 EST DST", "2020-01-01T04:00:00Z"),
        ("2020-01-01 10:30:00 PM EST", "2020-01-02T03:30:00Z"),
        (
            "2020-07-01 00:00:00 America/New_York",
            "2020-07-01T04:00:00Z",
        ),
        ("2020-01-01 00:00:00 PST8PDT", "2020-01-01T08:00:00Z"),
        ("2020-01-01 00:00:00 Etc/UTC", "2020-01-01T00:00:00Z"),
        ("2020-01-01 00:00:00 Etc/GMT+2", "2020-01-01T02:00:00Z"),
        ("2020-01-01 00:00:00 GMT-01:30", "2019-12-31T22:30:00Z"),
        ("2020-01-01 00:00:00-0230", "2020-01-01T02:30:00Z"),
        ("2020-01-01 00:00:00+01:30:59", "2019-12-31T22:29:01Z"),
        (
            "2020-01-01 00:00:00.1234565Z",
            "2020-01-01T00:00:00.123456Z",
        ),
        ("2020-01-01 00:00:00.0002495Z", "2020-01-01T00:00:00.00025Z"),
        ("2020-01-01 23:59:59.9999995Z", "2020-01-02T00:00:00Z"),
    ];
    for (legacy, canonical) in equivalent_instants {
        let mut tx = db.pool.begin().await?;
        crate::audit::append(
            &mut tx,
            crate::audit::Entry {
                context: crate::audit::AuditContext {
                    actor: None,
                    request_id,
                },
                action: "cms.news_updated",
                target: legacy,
                before: json!({"published_at":canonical,"translation_published_at":canonical}),
                after: json!({"published_at":legacy,"translation_published_at":legacy}),
            },
        )
        .await?;
        tx.commit().await?;
    }
    let padded_zoneless = format!("2020-01-01 00:00:00{}", " at".repeat(23));
    let unknown_instants = [
        ("today", "2020-02-30T00:00:00+0000"),
        ("2020-01-01 00:00:00 Mars/Olympus", "2020-01-01 00:00:00 AD"),
        ("2020-01-01 00:00:00", "2020-01-01 00:00:00 pm"),
        (padded_zoneless.as_str(), "2020-01-01 00:00:00 on"),
        ("01/02/2020 00:00:00 UTC", "Jan 1 2020 00:00:00"),
        ("Jan 1 20 -0500", "Jan 1 20 00:00:00 UTC"),
        ("today 00:00:00 UTC", "2020-01-01"),
    ];
    for (published, translated) in unknown_instants {
        let mut tx = db.pool.begin().await?;
        crate::audit::append(
            &mut tx,
            crate::audit::Entry {
                context: crate::audit::AuditContext {
                    actor: None,
                    request_id,
                },
                action: "cms.news_updated",
                target: "unknown",
                before: json!({"published_at":null,"translation_published_at":null}),
                after: json!({"published_at":published,"translation_published_at":translated}),
            },
        )
        .await?;
        tx.commit().await?;
    }

    let rows = platform_events(
        &db.pool,
        &Filter {
            request_id: Some(request_id),
            ..Default::default()
        },
        false,
    )
    .await?;
    assert_eq!(
        rows.len(),
        equivalent_instants.len() + unknown_instants.len()
    );
    for row in rows {
        let target = row.target.as_deref().ok_or("missing test target")?;
        let changes = changes("en", &row.action, target, &row.before, &row.after);
        if target == "unknown" {
            assert_eq!(changes.len(), 2);
            assert!(
                changes
                    .iter()
                    .all(|change| change.before == "—" && change.after == "Unknown")
            );
        } else {
            assert_eq!(row.before, row.after, "{target}");
            assert!(changes.is_empty(), "{target}");
        }
    }
    db.close().await?;
    Ok(())
}

#[test]
fn diff_masks_email_and_omits_credentials_unknown_fields_and_unchanged_values() {
    let before = json!({"email":"alice@example.invalid", "title":"Private draft alice@example.invalid", "slug":"same"});
    let after = json!({
        "email":"amber@example.invalid",
        "title":"Private draft 192.0.2.42",
        "slug":"same",
        "password_hash":"placeholder",
        "access_token":"placeholder",
        "totp_secret":"placeholder",
        "recovery_codes":["placeholder"],
        "body":"free text"
    });
    assert_eq!(
        diff("en", "cms.news_updated", &before, &after),
        [
            Change {
                field: "Title".into(),
                before: "Value hidden".into(),
                after: "Changed (value hidden)".into()
            },
            Change {
                field: "Email".into(),
                before: "a•••@•••".into(),
                after: "a•••@•••".into()
            },
        ]
    );
}

#[test]
fn diff_refuses_wrong_action_and_nested_or_malformed_values() {
    assert!(diff("en", "unknown", &Value::Null, &json!({"title":"private"})).is_empty());
    assert!(
        diff(
            "en",
            "rbac.role.created",
            &Value::Null,
            &json!({
                "key":{"token":"placeholder"},
                "permissions":["admin.access", {"token":"placeholder"}],
                "email":"invalid"
            })
        )
        .is_empty()
    );
}

#[test]
fn diff_treats_legacy_page_deletion_forms_as_an_absent_after_value() {
    assert_eq!(
        diff(
            "en",
            "cms.page.deleted",
            &json!({"title":"Original"}),
            &json!({"title":"Submitted"})
        ),
        [Change {
            field: "Title".into(),
            before: "Value hidden".into(),
            after: "—".into()
        }]
    );
}

#[test]
fn equivalent_legacy_publication_timestamps_do_not_create_a_change() {
    let before = json!({"published_at":"2020-01-01T00:00:00+00:00", "translation_published_at":"2020-01-01 00:00:00+00"});
    let after = json!({"published_at":"2020-01-01T00:00:00Z", "translation_published_at":"2020-01-01T01:00:00+01:00"});
    assert!(diff("en", "cms.news_updated", &before, &after).is_empty());
    assert!(diff("en", "cms.page.saved", &before, &after).is_empty());
    assert_eq!(
        diff(
            "en",
            "cms.page.saved",
            &before,
            &json!({"published_at":"2020-01-02T01:00:00+01:00"})
        ),
        [Change {
            field: "Publication time".into(),
            before: "2020-01-01T00:00:00Z".into(),
            after: "2020-01-02T00:00:00Z".into(),
        }]
    );
}

#[test]
fn diff_hides_embedded_pii_in_legal_versions() {
    assert_eq!(
        diff(
            "en",
            "cms.page.saved",
            &json!({"legal_version":"v1 reviewer@example.invalid"}),
            &json!({"legal_version":"v2 2001:db8::42"}),
        ),
        [Change {
            field: "Legal version".into(),
            before: "Value hidden".into(),
            after: "Changed (value hidden)".into(),
        }]
    );
}

#[test]
fn diff_hides_editorial_slugs_and_custom_role_keys() {
    for (action, field, label) in [
        ("cms.news_updated", "slug", "URL slug"),
        ("rbac.role.created", "key", "Role key"),
    ] {
        assert_eq!(
            diff(
                "en",
                action,
                &Value::Null,
                &json!({(field):"private-case-42"})
            ),
            [Change {
                field: label.into(),
                before: "—".into(),
                after: "Changed (value hidden)".into(),
            }]
        );
    }
}

#[test]
fn diff_distinguishes_unparseable_historical_timestamps_from_absence() {
    for (before, after, previous, current) in [
        (Value::Null, json!("today"), "—", "Unknown"),
        (json!("today"), json!("tomorrow"), "Unknown", "Unknown"),
        (
            json!("today"),
            json!("2020-01-01T00:00:00Z"),
            "Unknown",
            "2020-01-01T00:00:00Z",
        ),
    ] {
        assert_eq!(
            diff(
                "en",
                "cms.news_updated",
                &json!({"published_at":before}),
                &json!({"published_at":after})
            ),
            [Change {
                field: "Publication time".into(),
                before: previous.into(),
                after: current.into()
            }]
        );
    }
}

#[test]
fn diff_ignores_legacy_legal_inputs_on_non_legal_pages() {
    let before = json!({"locale":"en","title":"Previous"});
    let after = json!({"locale":"en","title":"Updated","legal_version":"discarded","legal_effective_date":"2020-01-01"});
    let changes = changes("en", "cms.page.saved", "support", &before, &after);
    assert_eq!(
        changes,
        [Change {
            field: "Title".into(),
            before: "Value hidden".into(),
            after: "Changed (value hidden)".into()
        }]
    );
    let legal_changes = diff("en", "cms.page.saved", &before, &after);
    assert_eq!(legal_changes.len(), 3);
    assert_eq!(legal_changes[2].after, "2020-01-01");
}

#[test]
fn diff_localizes_known_workflow_values_in_both_languages() {
    for (lang, values) in [
        (
            "en",
            [
                "Draft",
                "Published",
                "Under review",
                "Accepted",
                "Warning",
                "Restriction",
            ],
        ),
        (
            "pl",
            [
                "Szkic",
                "Opublikowany",
                "W trakcie rozpatrywania",
                "Uwzględnione",
                "Ostrzeżenie",
                "Ograniczenie",
            ],
        ),
    ] {
        for ((field, value), label) in [
            ("state", "draft"),
            ("status", "published"),
            ("appeal_status", "reviewing"),
            ("appeal_status", "accepted"),
            ("category", "warning"),
            ("category", "restriction"),
        ]
        .into_iter()
        .zip(values)
        {
            assert_eq!(display(lang, field, &json!(value)).as_deref(), Some(label));
        }
    }
}

#[test]
fn a_legacy_sanction_edit_does_not_infer_an_appeal_status_change() {
    let before = json!({"status":"active"});
    let after = json!({"status":"revoked","appeal_status":"reviewing"});
    assert_eq!(
        diff("en", "support.enforcement_updated", &before, &after),
        [Change {
            field: "Status".into(),
            before: "Active".into(),
            after: "Revoked".into()
        }]
    );
}

#[test]
fn a_legacy_appeal_snapshot_marks_missing_prior_status_unknown() {
    assert_eq!(
        diff(
            "en",
            "support.enforcement_appeal_updated",
            &json!({"status":"active"}),
            &json!({"status":"active","appeal_status":"reviewing"})
        ),
        [Change {
            field: "Appeal status".into(),
            before: "Unknown".into(),
            after: "Under review".into()
        }]
    );
}

#[test]
fn diff_distinguishes_a_missing_value_from_an_empty_permission_set() {
    assert_eq!(
        diff(
            "pl",
            "rbac.role.created",
            &Value::Null,
            &json!({"permissions":[]})
        ),
        [Change {
            field: "Uprawnienia".into(),
            before: "—".into(),
            after: "[]".into()
        }]
    );
}
