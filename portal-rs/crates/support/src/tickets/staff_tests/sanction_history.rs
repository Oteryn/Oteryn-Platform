use super::*;
use axum::{extract::ConnectInfo, http::header, response::Response};
use std::net::SocketAddr;

const ORIGIN: &str = "https://portal.test";

struct Browser {
    app: Router,
    cookie: String,
}

impl Browser {
    async fn new(pool: &PgPool, owner: Uuid, csrf: &str, disabled: Option<&str>) -> Result<Self> {
        let bearer = oteryn_identity::mfa::random_token()?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                user_agent_summary,csrf_token,authorization_generation)
             SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour','test',$2,native_security_generation
             FROM accounts WHERE id=$3",
        )
        .bind(oteryn_identity::mfa::digest(&bearer))
        .bind(csrf)
        .bind(owner)
        .execute(pool)
        .await?;
        Ok(Self {
            app: configured_app(pool, disabled)?,
            cookie: format!("__Host-oteryn_session={bearer}"),
        })
    }

    async fn get(&self, path: &str, cookie: &str) -> Result<Response> {
        Ok(self
            .app
            .clone()
            .oneshot(
                Request::get(path)
                    .header("cookie", cookie)
                    .body(Body::empty())?,
            )
            .await?)
    }

    async fn page(&self, path: &str, lang: &str) -> Result<String> {
        let response = self.get(path, &self.cookie).await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()["content-language"], lang);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        body(response).await
    }

    async fn post(&self, path: &str, cookie: &str, form: &str, source: u8) -> Result<Response> {
        Ok(self
            .app
            .clone()
            .oneshot(
                Request::post(path)
                    .header(header::COOKIE, cookie)
                    .header(header::HOST, "portal.test")
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, source], 12345))))
                    .body(Body::from(form.to_owned()))?,
            )
            .await?)
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn configured_app(pool: &PgPool, disabled: Option<&str>) -> Result<Router> {
    let lookup = |key: &str| {
        if Some(key) == disabled {
            return Some("false".into());
        }
        match key {
            "OTERYN_ADMIN_PANEL" | "OTERYN_ACCOUNT_MFA" | "OTERYN_ACCOUNT_LOGIN" => {
                Some("true".into())
            }
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
            "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("k".repeat(32)),
            "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => Some("https://portal.test/unsubscribe".into()),
            _ => None,
        }
    };
    let routes = super::super::staff::configured_support_router_from(pool.clone(), ORIGIN, &lookup)
        .map_err(|error| error.to_string())?;
    let routes = routes.merge(crate::appeals::router_from(pool.clone(), ORIGIN, &lookup));
    Ok(crate::appeals::with_browser_deadline(routes))
}

async fn body(response: Response) -> Result<String> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 100_000).await?.to_vec(),
    )?)
}

async fn decision(pool: &PgPool, owner: Uuid, profile: &str, reason: &str) -> Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO support_enforcement_decisions
            (id,account_id,character_id,profile,revision,local_only,revoked,
             effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
         VALUES ($1,$2,$3,$4,3,true,false,
                 (extract(epoch FROM now()-interval '1 minute')*1000)::bigint,
                 (extract(epoch FROM now()+interval '1 hour')*1000)::bigint,
                 1,7,$5)",
    )
    .bind(id)
    .bind(owner)
    .bind(Uuid::now_v7())
    .bind(profile)
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn workflow(pool: &PgPool, owner: Uuid, id: Uuid) -> TestResult {
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,typed_enforcement) VALUES($1,$2,true)")
        .bind(id).bind(owner).execute(pool).await?;
    Ok(())
}

pub(super) async fn history(pool: &PgPool, owner: Uuid, staff: Uuid, csrf: &str) -> TestResult {
    let mute = decision(pool, owner, "MUTE", "Typed chat & restriction").await?;
    let jail = decision(pool, owner, "JAIL", "Typed custody").await?;
    let hidden = decision(pool, staff, "JAIL", "Another account's sanction").await?;
    let legacy: Uuid = sqlx::query_scalar(
        "INSERT INTO sanctions(account_id,category,status,public_reason,moderator_notes,
            effective_at,expires_at,created_by,created_at)
         VALUES ($1,'warning','active','Older warning','Private staff note',
                 now()-interval '1 day',now()+interval '1 day',$2,now()-interval '1 day')
         RETURNING id",
    )
    .bind(owner)
    .bind(staff)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by,created_at)
         SELECT $1,'warning','active','Earlier warning',now()-interval '2 days',now()+interval '1 day',
             $2,now()-interval '2 days' FROM generate_series(1,18)",
    ).bind(owner).bind(staff).execute(pool).await?;
    let mut registry = oteryn_ui::Registry::default();
    crate::navigation::register(&mut registry);
    for (lang, disabled) in [("en", None), ("pl", Some("OTERYN_ADMIN_PANEL"))] {
        let browser = Browser::new(pool, owner, csrf, disabled).await?;
        let chrome = registry.chrome(
            lang,
            "/",
            oteryn_ui::Account::SignedIn {
                csrf: csrf.into(),
                passkeys_eligible: false,
            },
        );
        let path = &chrome
            .link("sanctions")
            .ok_or("missing Sanctions menu")?
            .url;
        let html = browser.page(path, lang).await?;
        for id in [mute, jail, legacy] {
            assert!(
                html.contains(&format!("href=\"{path}/{id}\"")),
                "{id} missing from the Sanctions menu destination"
            );
        }
        assert!(html.contains("Typed chat &#38; restriction"));
        assert!(!html.contains(&hidden.to_string()));
        assert!(!html.contains("Private staff note"));
        assert!(html.find("Typed custody") < html.find("Older warning"));
        assert!(html.contains("href=\"?page=2\""));
        let second = browser.page(&format!("{path}?page=2"), lang).await?;
        assert!(second.contains("Earlier warning"));
        assert!(!second.contains("Typed custody"));
        assert!(second.contains("href=\"?page=1\""));
        assert!(!second.contains("href=\"?page=3\""));
        assert_eq!(
            browser
                .get(&format!("{path}?page=0"), &browser.cookie)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(browser.get(path, "").await?.status(), StatusCode::SEE_OTHER);
    }
    Ok(())
}

pub(super) async fn detail(
    pool: &PgPool,
    owner: Uuid,
    staff_cookie: &str,
    csrf: &str,
) -> TestResult {
    let mute = decision(pool, owner, "MUTE", "Chat restriction").await?;
    workflow(pool, owner, mute).await?;
    let jail = decision(pool, owner, "JAIL", "Older custody decision").await?;
    sqlx::query(
        "UPDATE support_enforcement_decisions SET effective_at_ms=1,expires_at_ms=2 WHERE id=$1",
    )
    .bind(jail)
    .execute(pool)
    .await?;
    let orphan = decision(pool, owner, "JAIL", "Active without an appeal workflow").await?;
    let scheduled = decision(pool, owner, "MUTE", "Scheduled chat restriction").await?;
    workflow(pool, owner, scheduled).await?;
    sqlx::query(
        "UPDATE support_enforcement_decisions SET effective_at_ms=expires_at_ms-1 WHERE id=$1",
    )
    .bind(scheduled)
    .execute(pool)
    .await?;
    for (lang, disabled) in [
        ("en", None),
        ("pl", Some("OTERYN_ADMIN_PANEL")),
        ("en", Some("OTERYN_ACCOUNT_MFA")),
        ("pl", Some("OTERYN_ACCOUNT_LOGIN")),
    ] {
        let browser = Browser::new(pool, owner, csrf, disabled).await?;
        let path = format!("/{lang}/account/sanctions/{mute}");
        let appeal_path = format!("/{lang}/support/appeals/{mute}");
        let html = browser.page(&path, lang).await?;
        assert!(html.contains("Chat restriction"));
        assert!(html.contains(if lang == "pl" { "Wyciszenie" } else { "Mute" }));
        assert_eq!(
            html.contains(&format!("href=\"{appeal_path}\"")),
            disabled.is_none()
        );
        assert!(!html.contains("<form"));
        assert_eq!(
            browser.get(&path, staff_cookie).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            browser
                .get(
                    &format!("/{lang}/account/sanctions/invalid"),
                    &browser.cookie
                )
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let older = browser
            .page(&format!("/{lang}/account/sanctions/{jail}"), lang)
            .await?;
        assert!(older.contains("Older custody decision"));
        assert!(older.contains(if lang == "pl" { "Uwięzienie" } else { "Jail" }));
        assert!(older.contains(if lang == "pl" { "Wygasła" } else { "Expired" }));
        assert!(!older.contains("/support/appeals"));
        let orphan_page = browser
            .page(&format!("/{lang}/account/sanctions/{orphan}"), lang)
            .await?;
        assert!(orphan_page.contains("Active without an appeal workflow"));
        assert!(!orphan_page.contains("/support/appeals"));
        let scheduled_page = browser
            .page(&format!("/{lang}/account/sanctions/{scheduled}"), lang)
            .await?;
        assert!(scheduled_page.contains(if lang == "pl" {
            "Zaplanowana"
        } else {
            "Scheduled"
        }));
        assert!(!scheduled_page.contains("/support/appeals"));
        if disabled.is_some() {
            let form = format!("_csrf={csrf}&version=3&message=Disabled");
            assert_eq!(
                browser
                    .post(&appeal_path, &browser.cookie, &form, 1)
                    .await?
                    .status(),
                StatusCode::METHOD_NOT_ALLOWED
            );
        }
    }
    Ok(())
}

pub(super) async fn handoff(
    pool: &PgPool,
    owner: Uuid,
    staff_cookie: &str,
    csrf: &str,
) -> TestResult {
    for (lang, profile, source) in [("en", "MUTE", 10), ("pl", "JAIL", 20)] {
        let id = decision(pool, owner, profile, "Review this decision").await?;
        workflow(pool, owner, id).await?;
        let detail = format!("/{lang}/account/sanctions/{id}");
        let path = format!("/{lang}/support/appeals/{id}");
        let browser = Browser::new(pool, owner, csrf, None).await?;
        assert!(
            browser
                .page(&detail, lang)
                .await?
                .contains(&format!("href=\"{path}\""))
        );
        let panel = browser.get(&path, &browser.cookie).await?;
        assert_eq!(panel.status(), StatusCode::OK);
        let html = body(panel).await?;
        assert!(html.contains("name=\"version\" value=\"3\""));
        assert!(html.contains(if lang == "pl" {
            "Złóż odwołanie"
        } else {
            "Submit appeal"
        }));

        let valid = format!("_csrf={csrf}&version=3&message=Please+review");
        assert_eq!(
            browser
                .post(&path, staff_cookie, &valid, source)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            browser
                .post(
                    &path,
                    &browser.cookie,
                    "version=3&message=Please+review",
                    source + 1
                )
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let invalid = format!("_csrf={csrf}&version=3&message=+++");
        assert_eq!(
            browser
                .post(&path, &browser.cookie, &invalid, source + 2)
                .await?
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        sqlx::query(
            "ALTER TABLE audit_log ADD CONSTRAINT reject_test_appeal
             CHECK (action <> 'support.enforcement_appeal_submitted') NOT VALID",
        )
        .execute(pool)
        .await?;
        assert_eq!(
            browser
                .post(&path, &browser.cookie, &valid, source + 3)
                .await?
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_test_appeal")
            .execute(pool)
            .await?;
        let before: (String, i64) = sqlx::query_as(
            "SELECT status,version FROM support_appeal_workflows WHERE sanction_id=$1",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        assert_eq!(before, ("none".into(), 1));

        // Recreate the router and database pool as a separate portal instance.
        let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
            .fetch_one(pool)
            .await?;
        let options = pool
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", schema)]);
        let restarted_pool = sqlx::postgres::PgPoolOptions::new()
            .connect_with(options)
            .await?;
        let restarted = Browser {
            app: configured_app(&restarted_pool, None)?,
            cookie: browser.cookie.clone(),
        };
        let (first, second) = tokio::join!(
            browser.post(&path, &browser.cookie, &valid, source + 4),
            restarted.post(&path, &restarted.cookie, &valid, source + 5),
        );
        let mut results = [first?, second?];
        results.sort_by_key(|response| response.status());
        assert_eq!(results[0].status(), StatusCode::SEE_OTHER);
        assert_eq!(results[0].headers()[header::LOCATION], path);
        assert_eq!(results[1].status(), StatusCode::CONFLICT);

        let persisted: (String, String, i64, bool, i64) = sqlx::query_as(
            "SELECT status,message,version,typed_enforcement,
                (SELECT count(*) FROM audit_log WHERE target=$2 AND actor=$3
                    AND action='support.enforcement_appeal_submitted')
             FROM support_appeal_workflows WHERE sanction_id=$1 AND owner_id=$3",
        )
        .bind(id)
        .bind(id.to_string())
        .bind(owner)
        .fetch_one(pool)
        .await?;
        assert_eq!(
            persisted,
            ("requested".into(), "Please review".into(), 2, true, 1)
        );
        let history = restarted.page(&detail, lang).await?;
        assert!(history.contains("Please review"));
        assert!(!history.contains(&path));
    }
    Ok(())
}

pub(super) async fn legacy_collision(
    pool: &PgPool,
    owner: Uuid,
    staff: Uuid,
    csrf: &str,
) -> TestResult {
    let id = decision(pool, owner, "JAIL", "Typed authoritative decision").await?;
    sqlx::query(
        "INSERT INTO sanctions(id,account_id,category,status,public_reason,effective_at,expires_at,created_by)
         VALUES ($1,$2,'warning','active','Shadowed legacy entry',now(),now()+interval '1 day',$3)",
    ).bind(id).bind(owner).bind(staff).execute(pool).await?;
    let browser = Browser::new(pool, owner, csrf, Some("OTERYN_ADMIN_PANEL")).await?;
    let base = format!("/en/account/sanctions/{id}");
    for (path, fields, source) in [
        (base.clone(), "action=submit&message=Blocked", 1),
        (format!("{base}/appeal"), "message=Blocked", 2),
        (format!("{base}/acknowledge"), "", 3),
    ] {
        let form = format!("_csrf={csrf}&version=1&{fields}");
        assert_eq!(
            browser
                .post(&path, &browser.cookie, form.trim_end_matches('&'), source)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM support_appeal_workflows WHERE sanction_id=$1)",
        )
        .bind(id)
        .fetch_one(pool)
        .await?
    );
    let html = browser.page(&base, "en").await?;
    assert!(html.contains("Typed authoritative decision"));
    assert!(!html.contains("Shadowed legacy entry"));
    Ok(())
}
