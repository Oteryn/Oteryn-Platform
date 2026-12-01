use super::*;
use oteryn_support::sanctions::enforcement::Profiles;
use uuid::Uuid;

const WORKLIST: &str = "/admin/moderation/enforcement";
const CREATE: &str = "/admin/moderation/enforcement/create";
const GAME_FORM: &str = "/admin/moderation/enforcement/create#game-sanction";

#[tokio::test]
async fn postgres_staff_host_confirms_password_and_issues_game_sanctions() -> TestResult {
    const TEST: &str = "staff_host::tests::sanctions::postgres_staff_host_confirms_password_and_issues_game_sanctions";
    const CHILD: &str = "STAFF_SANCTION_BROWSER_TEST_CHILD";
    let Ok(flag) = std::env::var(CHILD) else {
        // Isolate configuration from other browser fixtures.
        for flag in ["true", "false"] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, flag)
                .env("OTERYN_ADMIN_PANEL", "true")
                .env("OTERYN_ADMIN_HOST", STAFF)
                .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_MFA", "true")
                .env("OTERYN_ACCOUNT_CREDENTIALS", "false")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "07".repeat(32))
                .env(
                    "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                    format!("https://{PUBLIC}/unsubscribe"),
                )
                .env("PORTAL_GAME_ENFORCEMENT_ENABLED", flag)
                .status()?;
            assert!(result.success(), "enforcement flag {flag}: {result}");
        }
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let actor: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('operator@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(pool)
    .await?;
    let codes = recovery_codes(pool, actor).await?;
    let grants = sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key IN ('moderator','game_master_senior')",
    )
    .bind(actor)
    .execute(pool)
    .await?;
    assert_eq!(grants.rows_affected(), 2);

    let qualified = Profiles::parse(Some(r#"["MUTE"]"#))?;
    let app = browser_app(pool, qualified)?;
    let idle = browser_app(pool, Profiles::default())?;
    for (lang, recovery_code) in ["pl", "en"].into_iter().zip(&codes) {
        let cookie = finish_mfa(&app, STAFF, "/en/login", recovery_code, "/admin").await?;
        let confirm = format!("/{lang}/admin/moderation/enforcement/confirm");
        assert_game_unavailable(&idle, &cookie, lang, &confirm).await?;
        if flag == "false" {
            assert_game_unavailable(&app, &cookie, lang, &confirm).await?;
            continue;
        }
        let queue = html(browse(&app, &cookie, lang, WORKLIST, None).await?).await?;
        let create = href_with(&queue, "#game-sanction")?;
        assert_eq!(create, GAME_FORM);
        let page = html(
            browse(
                &app,
                &cookie,
                lang,
                create.split('#').next().ok_or("create path")?,
                None,
            )
            .await?,
        )
        .await?;
        let (form, csrf) = game_form(&page)?;
        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,'unused fixture hash','active',$2,now()) RETURNING id",
        )
        .bind(format!("owner-{lang}@example.test"))
        .bind(lang)
        .fetch_one(pool)
        .await?;
        let character = owned_character(pool, owner).await?;
        let (start, end): (i64, i64) = sqlx::query_as(
            "SELECT floor(extract(epoch FROM now()))::bigint,
                    floor(extract(epoch FROM now()))::bigint + 900",
        )
        .fetch_one(pool)
        .await?;
        let body = |csrf: &str| {
            format!(
                "_csrf={csrf}&action=issue_game_sanction&lock_version=1&target={owner}&character={character}&profile=MUTE&reason_code=42&public_reason=Disruption&moderator_notes=&effective_at={start}&expires_at={end}"
            )
        };
        assert_eq!(
            browse(&app, &cookie, lang, form, Some(&body(csrf)))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let heading = page
            .split_once("id=\"game-sanction\"")
            .ok_or("missing Game form")?
            .1;
        let link = href_with(heading, "/")?;
        let confirmation = browse(&app, &cookie, lang, link, None).await?;
        assert_eq!(
            confirmation.status(),
            StatusCode::OK,
            "GET {link} on staff host"
        );
        let confirmation = html(confirmation).await?;
        assert_eq!(link, confirm);
        assert_eq!(
            app.clone()
                .oneshot(
                    browser_request(link, PUBLIC)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert!(confirmation.contains(&format!(r#"<html lang="{lang}""#)));
        let token = csrf_token(&confirmation)?;
        let roles = format!("/{lang}/admin/roles/confirm");
        assert_eq!(
            browse(&app, &cookie, lang, &roles, None).await?.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            browse(
                &app,
                &cookie,
                lang,
                link,
                Some("_csrf=wrong&current_password=test+password")
            )
            .await?
            .status(),
            StatusCode::FORBIDDEN
        );
        let bad = browse(
            &app,
            &cookie,
            lang,
            link,
            Some(&format!("_csrf={token}&current_password=wrong")),
        )
        .await?;
        assert_eq!(bad.status(), StatusCode::FOUND);
        assert_eq!(bad.headers()[header::LOCATION], link);
        let failure = html(browse(&app, &cookie, lang, link, None).await?).await?;
        assert!(failure.contains("role=\"alert\""));
        assert_eq!(
            browse(&app, &cookie, lang, form, Some(&body(csrf)))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let password = format!(
            "_csrf={}&current_password=test+password",
            csrf_token(&failure)?
        );
        let confirmed = browse(&app, &cookie, lang, link, Some(&password)).await?;
        assert_eq!(confirmed.status(), StatusCode::FOUND);
        assert_eq!(confirmed.headers()[header::LOCATION], GAME_FORM);
        let rotated = session_cookie(&confirmed)?;
        assert_ne!(cookie, rotated);
        assert_eq!(
            browse(&app, &cookie, lang, link, Some(&password))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let page = html(browse(&app, &rotated, lang, CREATE, None).await?).await?;
        let (form, csrf) = game_form(&page)?;
        for _ in 0..2 {
            let response = browse(&app, &rotated, lang, form, Some(&body(csrf))).await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(response.headers()[header::LOCATION], WORKLIST);
        }
        let operation: Uuid = form.rsplit('/').next().ok_or("operation id")?.parse()?;
        let streams: Vec<Uuid> = sqlx::query_scalar(
            "SELECT c.sanction_stream_id FROM support_enforcement_commands c
             JOIN audit_log a ON a.request_id=c.operation_id AND a.action='game.enforcement.requested'
             JOIN support_sanction_export_revisions e
               ON e.sanction_stream_id=c.sanction_stream_id AND e.decision_revision=c.decision_revision
             WHERE c.operation_id=$1 AND c.account_id=$2 AND c.character_id=$3 AND c.profile='MUTE'
               AND a.actor=$4 AND e.character_id=$3 AND e.reason_text='Disruption' AND NOT e.revoked",
        ).bind(operation).bind(owner).bind(character).bind(actor).fetch_all(pool).await?;
        assert_eq!(streams.len(), 1);
        let queue = html(browse(&app, &rotated, lang, WORKLIST, None).await?).await?;
        let detail_path = format!("{WORKLIST}/{}", streams[0]);
        let detail = href_with(&queue, &detail_path)?;
        let detail = html(browse(&app, &rotated, lang, detail, None).await?).await?;
        assert!(detail.contains("Disruption"));
        assert!(detail.contains("data-enforcement-profile>MUTE"));
    }
    let confirmations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed'",
    ).bind(actor).fetch_one(pool).await?;
    assert_eq!(confirmations, if flag == "true" { 2 } else { 0 });
    db.close().await?;
    Ok(())
}

fn browser_app(pool: &PgPool, profiles: Profiles) -> TestResult<Router> {
    let origin = format!("https://{PUBLIC}");
    let roles = oteryn_admin::web::configured_guard(
        crate::credentials_http::staff_confirmation_routes(pool.clone()),
        pool.clone(),
        oteryn_admin::rbac::Permission::GrantRoles,
    )?;
    let app = public_routes(pool.clone())
        .merge(crate::login_http::configured_router(pool.clone()))
        .merge(support_routes(pool.clone(), &origin, profiles)?)
        .merge(roles);
    let app = crate::mfa_http::configured(app, pool.clone(), None)?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    configured(oteryn_web::secure_public(oteryn_web::register::configured(
        app,
    )))
}

async fn browse(
    app: &Router,
    cookie: &str,
    lang: &str,
    path: &str,
    form: Option<&str>,
) -> TestResult<Response> {
    let request = Request::builder()
        .uri(path)
        .header(header::HOST, STAFF)
        .header(header::ACCEPT, "text/html")
        .header(header::ACCEPT_LANGUAGE, lang)
        .header(header::COOKIE, cookie)
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1234))));
    let request = match form {
        Some(form) => request
            .method(Method::POST)
            .header(header::ORIGIN, format!("https://{STAFF}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned()))?,
        None => request.body(Body::empty())?,
    };
    Ok(app.clone().oneshot(request).await?)
}

async fn html(response: Response) -> TestResult<String> {
    assert_eq!(response.status(), StatusCode::OK);
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 128 * 1024).await?.to_vec(),
    )?)
}

fn href_with<'a>(page: &'a str, needle: &str) -> TestResult<&'a str> {
    page.split("href=\"")
        .skip(1)
        .filter_map(|link| link.split_once('"'))
        .map(|(url, _)| url)
        .find(|url| url.contains(needle))
        .ok_or_else(|| format!("missing link containing {needle}").into())
}

fn game_form(page: &str) -> TestResult<(&str, &str)> {
    let form = page
        .split("<form ")
        .find(|form| form.contains(r#"name="action" value="issue_game_sanction""#))
        .ok_or("missing Game sanction form")?;
    let action = form
        .split_once("action=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing form action")?
        .0;
    Ok((action, csrf_token(form)?))
}

async fn assert_game_unavailable(
    app: &Router,
    cookie: &str,
    lang: &str,
    confirm: &str,
) -> TestResult {
    let queue = html(browse(app, cookie, lang, WORKLIST, None).await?).await?;
    assert!(queue.contains(&format!("href=\"{CREATE}\"")));
    assert!(!queue.contains("#game-sanction"));
    let create = html(browse(app, cookie, lang, CREATE, None).await?).await?;
    assert!(create.contains(r#"name="action" value="sanction""#));
    assert!(!create.contains("issue_game_sanction"));
    assert!(!create.contains(confirm));
    assert_eq!(
        browse(app, cookie, lang, confirm, None).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        browse(
            app,
            cookie,
            lang,
            confirm,
            Some("current_password=test+password")
        )
        .await?
        .status(),
        StatusCode::NOT_FOUND
    );
    Ok(())
}

async fn owned_character(pool: &PgPool, owner: Uuid) -> TestResult<Uuid> {
    let character = Uuid::now_v7();
    let world = Uuid::now_v7();
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='test',complete_through=floor(extract(epoch FROM now()))::bigint,observed_at=floor(extract(epoch FROM now()))::bigint WHERE id=1")
        .execute(pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'test','1','1',0,decode(repeat('00',32),'hex'))")
        .bind(owner).execute(pool).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Test character','AVAILABLE')")
        .bind(owner).bind(character).bind(world).execute(pool).await?;
    sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at) VALUES($1,$2,$3,1,1,1,1,1,now()-interval '1 hour')")
        .bind(character).bind(owner).bind(world).execute(pool).await?;
    Ok(character)
}
