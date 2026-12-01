use super::*;
use oteryn_support::sanctions::enforcement::Profiles;
use sha2::{Digest, Sha256};
use uuid::Uuid;

const REVIEW: &str = "/admin/console/sanctions";
const REVIEW_CONFIRM: &str = "/admin/console/sanction-confirmation";
const ENFORCEMENT: &str = "/admin/moderation/enforcement";
const GAME_CREATE: &str = "/admin/moderation/enforcement/create";
const GAME_CONFIRM: &str = "/admin/moderation/game-sanction-confirmation";
const PASSWORD: &str = "test password";

fn mode(test: &str, feature: &str) -> TestResult<Option<String>> {
    const MODE: &str = "STAFF_SANCTION_CONFIRMATION_TEST_MODE";
    if let Ok(mode) = std::env::var(MODE) {
        return Ok(Some(mode));
    }
    for mode in ["enabled", "no-credentials", "no-feature", "no-panel"] {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([test, "--nocapture"])
            .env(MODE, mode)
            .env("OTERYN_ADMIN_PANEL", (mode != "no-panel").to_string())
            .env("OTERYN_ADMIN_HOST", STAFF)
            .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
            .env("OTERYN_ACCOUNT_MFA", "true")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE","JAIL"]"#)
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env(
                "OTERYN_ACCOUNT_CREDENTIALS",
                (mode != "no-credentials").to_string(),
            )
            .env(feature, (mode != "no-feature").to_string())
            .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "a".repeat(32))
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                format!("https://{PUBLIC}/unsubscribe"),
            )
            .status()?;
        assert!(result.success(), "{test}: {mode}");
    }
    Ok(None)
}

fn app(pool: &PgPool, profiles: Profiles) -> TestResult<Router> {
    let (credentials, _) = crate::credentials_http::configured_router(pool.clone(), false);
    let routes = public_routes(pool.clone())
        .merge(credentials)
        .merge(oteryn_admin::console::access::configured_router(
            pool.clone(),
        )?)
        .merge(
            oteryn_support::tickets::configured_support_router_with_enforcement(
                pool.clone(),
                &format!("https://{PUBLIC}"),
                profiles,
            )?,
        );
    let routes = routes.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let routes = oteryn_admin::support::web::with_browser_deadline(routes);
    Ok(configured(oteryn_web::secure_public(routes))?)
}

async fn account(pool: &PgPool, password_hash: &str) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES($1,$2,'active',now(),'en') RETURNING id",
    )
    .bind(format!("{}@example.test", Uuid::now_v7()))
    .bind(password_hash)
    .fetch_one(pool)
    .await?)
}

struct Staff {
    id: Uuid,
    cookie: String,
    csrf: String,
}

impl Staff {
    async fn create(pool: &PgPool, password_hash: &str, roles: &[&str]) -> TestResult<Self> {
        let id = account(pool, password_hash).await?;
        let grant = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
        let bearer = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
        let csrf = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
        let assigned = sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=ANY($2)")
            .bind(id).bind(roles).execute(pool).await?;
        assert_eq!(assigned.rows_affected(), roles.len() as u64);
        sqlx::query(
            "WITH m AS (INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true) RETURNING generation)
             INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
             SELECT $3,$1,generation,$4,'grant',now()+interval '1 hour' FROM m",
        ).bind(id).bind([0u8; 32].as_slice()).bind(Sha256::digest(grant.as_bytes()).to_vec())
            .bind(Sha256::digest(password_hash.as_bytes()).to_vec()).execute(pool).await?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,data,authorization_generation)
             SELECT $2,id,'staff-confirmation-test',$3,now()+interval '1 hour',now()+interval '1 day',
                    jsonb_build_object('mfa_grant',$4::text),native_security_generation FROM accounts WHERE id=$1",
        ).bind(id).bind(Sha256::digest(bearer.as_bytes()).to_vec()).bind(&csrf).bind(grant).execute(pool).await?;
        Ok(Self {
            id,
            cookie: format!("{COOKIE_NAME}={bearer}"),
            csrf,
        })
    }

    fn request(&self, path: &str, host: &str, lang: &str) -> Builder {
        localized_request(path, host, lang).header(header::COOKIE, &self.cookie)
    }

    async fn get(&self, app: &Router, path: &str, lang: &str) -> TestResult<Response> {
        Ok(app
            .clone()
            .oneshot(self.request(path, STAFF, lang).body(Body::empty())?)
            .await?)
    }

    async fn post(&self, app: &Router, path: &str, lang: &str, body: &str) -> TestResult<Response> {
        self.post_from(app, path, lang, STAFF, body).await
    }

    async fn post_from(
        &self,
        app: &Router,
        path: &str,
        lang: &str,
        origin: &str,
        body: &str,
    ) -> TestResult<Response> {
        Ok(app
            .clone()
            .oneshot(
                self.request(path, STAFF, lang)
                    .method(Method::POST)
                    .header(header::ORIGIN, format!("https://{origin}"))
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={}&{body}", self.csrf)))?,
            )
            .await?)
    }

    async fn confirmations(&self, pool: &PgPool) -> TestResult<i64> {
        Ok(sqlx::query_scalar("SELECT count(*) FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed'")
            .bind(self.id).fetch_one(pool).await?)
    }

    async fn confirm(
        &mut self,
        app: &Router,
        pool: &PgPool,
        link: &str,
        lang: &str,
        back: &str,
    ) -> TestResult {
        let page = self.get(app, link, lang).await?;
        assert_eq!(page.status(), StatusCode::OK, "{link}");
        assert_eq!(
            self.get(app, &format!("/{lang}/account/sudo"), lang)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(page.headers()[header::CONTENT_LANGUAGE], lang);
        let page = html(page, StatusCode::OK).await?;
        assert_eq!(csrf_token(&page)?, self.csrf);
        assert!(page.contains(if lang == "pl" {
            "Potwierdź hasło"
        } else {
            "Confirm your password"
        }));
        assert!(page.contains(&back.replace('&', "&#38;")));
        let password = serde_urlencoded::to_string([("current_password", PASSWORD)])?;
        let count = self.confirmations(pool).await?;
        let bad_query = format!("{link}&next=https%3A%2F%2Foutside.example");
        assert_eq!(
            self.post(app, &bad_query, lang, &password).await?.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            self.post_from(app, link, lang, PUBLIC, &password)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let refused = self.post(app, link, lang, "current_password=wrong").await?;
        assert!(
            html(refused, StatusCode::UNPROCESSABLE_ENTITY)
                .await?
                .contains("role=\"alert\"")
        );
        assert_eq!(self.confirmations(pool).await?, count);
        assert_eq!(
            app.clone()
                .oneshot(self.request(link, PUBLIC, lang).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );

        // Two submissions with the same live cookie can earn at most one confirmation.
        let (first, second) = tokio::join!(
            self.post(app, link, lang, &password),
            self.post(app, link, lang, &password)
        );
        let (mut first, mut second) = (first?, second?);
        if first
            .headers()
            .get(header::LOCATION)
            .is_none_or(|value| value != back)
        {
            std::mem::swap(&mut first, &mut second);
        }
        assert_eq!(first.status(), StatusCode::SEE_OTHER);
        assert_eq!(first.headers()[header::LOCATION], back);
        assert!(
            second
                .headers()
                .get(header::LOCATION)
                .is_none_or(|value| value != back)
        );
        assert_eq!(self.confirmations(pool).await?, count + 1);
        let cookie = session_cookie(&first)?;
        assert_ne!(cookie, self.cookie);
        let page = html(
            app.clone()
                .oneshot(
                    localized_request(back, STAFF, lang)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?,
            StatusCode::OK,
        )
        .await?;
        let csrf = csrf_token(&page)?;
        assert_ne!(csrf, self.csrf);
        self.cookie = cookie;
        self.csrf = csrf.to_owned();
        Ok(())
    }
}

async fn html(response: Response, status: StatusCode) -> TestResult<String> {
    let actual = response.status();
    let body = String::from_utf8(to_bytes(response.into_body(), 512 * 1024).await?.to_vec())?;
    assert_eq!(actual, status, "{body}");
    Ok(body)
}

fn confirmation_link(page: &str, path: &str) -> TestResult<String> {
    Ok(page
        .split("href=\"")
        .skip(1)
        .filter_map(|link| link.split_once('"'))
        .map(|(link, _)| link)
        .find(|link| link.starts_with(path) || link.ends_with("/account/sudo"))
        .ok_or("missing password confirmation link")?
        .replace("&amp;", "&")
        .replace("&#38;", "&"))
}

#[tokio::test]
async fn postgres_staff_host_confirms_sanction_review() -> TestResult {
    let Some(mode) = mode(
        "postgres_staff_host_confirms_sanction_review",
        "OTERYN_ADMIN_CONSOLE",
    )?
    else {
        return Ok(());
    };
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let password = oteryn_identity::password::hash(PASSWORD)?;
    let owner = account(pool, &password).await?;
    let (target, report): (Uuid, Uuid) = sqlx::query_as(
        "WITH w AS (INSERT INTO world_status(id,name) VALUES(uuidv7(),'Review World') RETURNING id),
          t AS (INSERT INTO admin_sanction_review_targets(world_id,account_id,character_id) SELECT id,$1,uuidv7() FROM w RETURNING id),
          p AS (INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
                VALUES($1,uuidv7(),'player','conduct',($1::uuid)::text) RETURNING id)
         SELECT t.id,p.id FROM t,p",
    ).bind(owner).fetch_one(pool).await?;

    let profiles = Profiles::default();
    let app = app(pool, profiles)?;
    let reader = Staff::create(pool, &password, &["game_viewer"]).await?;
    for (lang, kind) in [("en", "ban"), ("pl", "mute")] {
        let role = if kind == "ban" {
            "game_master_senior"
        } else {
            "game_support"
        };
        let mut writer = Staff::create(pool, &password, &[role]).await?;
        let mut reviewer = Staff::create(pool, &password, &[role]).await?;
        for staff in [&writer, &reviewer, &reader] {
            sqlx::query("INSERT INTO admin_sanction_review_grants(staff_id,target_id) VALUES($1,$2) ON CONFLICT DO NOTHING")
                .bind(staff.id).bind(target).execute(pool).await?;
        }
        let list = format!("{REVIEW}?lang={lang}");
        let confirm = format!("{REVIEW_CONFIRM}?lang={lang}");
        if matches!(mode.as_str(), "no-feature" | "no-panel") {
            assert_eq!(
                writer.get(&app, &list, lang).await?.status(),
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                writer
                    .post(&app, &confirm, lang, "current_password=test")
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
            continue;
        }
        let page = html(writer.get(&app, &list, lang).await?, StatusCode::OK).await?;
        if mode == "no-credentials" {
            assert!(confirmation_link(&page, REVIEW_CONFIRM).is_err());
            assert_eq!(
                writer.get(&app, &confirm, lang).await?.status(),
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                writer
                    .post(&app, &confirm, lang, "current_password=test")
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
            continue;
        }
        let readonly = html(reader.get(&app, &list, lang).await?, StatusCode::OK).await?;
        assert!(confirmation_link(&readonly, REVIEW_CONFIRM).is_err());
        let expires = (time::OffsetDateTime::now_utc() + time::Duration::hours(1))
            .format(&time::format_description::well_known::Rfc3339)?;
        let expires = if kind == "ban" { "" } else { &expires[..16] };
        let proposal = serde_urlencoded::to_string([
            ("lang", lang),
            ("kind", kind),
            ("reason", "conduct"),
            ("expires", expires),
            ("target", &target.to_string()),
            ("report", &report.to_string()),
        ])?;
        assert_eq!(
            writer.post(&app, REVIEW, lang, &proposal).await?.status(),
            StatusCode::FORBIDDEN
        );
        let link = confirmation_link(&page, REVIEW_CONFIRM)?;
        writer.confirm(&app, pool, &link, lang, &list).await?;
        assert_eq!(
            reader.get(&app, &link, lang).await?.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            reader
                .post(&app, &link, lang, "current_password=test+password")
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );

        let submitted = writer.post(&app, REVIEW, lang, &proposal).await?;
        assert_eq!(submitted.status(), StatusCode::SEE_OTHER);
        let detail = submitted.headers()[header::LOCATION].to_str()?;
        let id = Uuid::parse_str(detail.split_once("&id=").ok_or("missing review ID")?.1)?;
        let page = html(reviewer.get(&app, detail, lang).await?, StatusCode::OK).await?;
        let link = confirmation_link(&page, REVIEW_CONFIRM)?;
        reviewer.confirm(&app, pool, &link, lang, detail).await?;
        let advance = format!("{REVIEW}/{id}");
        let approve = format!("lang={lang}&revision=1&action=approve");
        assert_eq!(
            writer.post(&app, &advance, lang, &approve).await?.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            reviewer
                .post(&app, &advance, lang, &approve)
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            reviewer
                .post(&app, &advance, lang, &approve)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        let approved: Uuid =
            sqlx::query_scalar("SELECT apply_approved_by FROM admin_sanction_reviews WHERE id=$1")
                .bind(id)
                .fetch_one(pool)
                .await?;
        assert_eq!(approved, reviewer.id);
        let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE target=$1 AND action='sanctions.apply_review_approved'")
            .bind(id.to_string()).fetch_one(pool).await?;
        assert_eq!(audits, 1);
        let page = html(reviewer.get(&app, detail, lang).await?, StatusCode::OK).await?;
        assert!(!page.contains("value=\"approve\""));
        assert!(page.contains("value=\"lift\""));
        let list_page = html(writer.get(&app, &list, lang).await?, StatusCode::OK).await?;
        assert!(list_page.contains(&detail.replace('&', "&amp;")));

        // The existing review remains actionable after the five-minute lease expires.
        sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '9 minutes' WHERE account_id=$1")
            .bind(writer.id).execute(pool).await?;
        let lift = format!("lang={lang}&revision=2&action=lift&reason=review");
        assert_eq!(
            writer.post(&app, &advance, lang, &lift).await?.status(),
            StatusCode::FORBIDDEN
        );
        let page = html(writer.get(&app, detail, lang).await?, StatusCode::OK).await?;
        let link = confirmation_link(&page, REVIEW_CONFIRM)?;
        writer.confirm(&app, pool, &link, lang, detail).await?;
        assert_eq!(
            writer.post(&app, &advance, lang, &lift).await?.status(),
            StatusCode::SEE_OTHER
        );
        let approve_lift = format!("lang={lang}&revision=3&action=approve");
        assert_eq!(
            reviewer
                .post(&app, &advance, lang, &approve_lift)
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        let lift_approver: Uuid =
            sqlx::query_scalar("SELECT lift_approved_by FROM admin_sanction_reviews WHERE id=$1")
                .bind(id)
                .fetch_one(pool)
                .await?;
        assert_eq!(lift_approver, reviewer.id);
    }
    db.close().await
}

#[tokio::test]
async fn postgres_staff_host_confirms_game_sanction_issuance() -> TestResult {
    let Some(mode) = mode(
        "postgres_staff_host_confirms_game_sanction_issuance",
        "PORTAL_GAME_ENFORCEMENT_ENABLED",
    )?
    else {
        return Ok(());
    };
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let password = oteryn_identity::password::hash(PASSWORD)?;
    let moderator = Staff::create(pool, &password, &["moderator"]).await?;
    let profiles = Profiles::parse(Some(r#"["MUTE","JAIL"]"#))?;
    let initial = app(pool, profiles)?;
    let unqualified = app(pool, Profiles::default())?;
    for (lang, profile) in [("en", "MUTE"), ("pl", "JAIL")] {
        let mut staff =
            Staff::create(pool, &password, &["moderator", "game_master_senior"]).await?;
        let confirm = format!("{GAME_CONFIRM}?lang={lang}");
        if mode == "no-panel" {
            assert_eq!(
                staff.get(&initial, GAME_CREATE, lang).await?.status(),
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                staff
                    .post(&initial, &confirm, lang, "current_password=test")
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
            continue;
        }
        let page = html(
            staff.get(&initial, GAME_CREATE, lang).await?,
            StatusCode::OK,
        )
        .await?;
        assert_eq!(
            page.contains("value=\"issue_game_sanction\""),
            mode != "no-feature"
        );
        let link = confirmation_link(&page, GAME_CONFIRM);
        if mode == "enabled" {
            assert_eq!(
                staff
                    .get(&initial, link.as_ref().map_err(|e| e.to_string())?, lang)
                    .await?
                    .status(),
                StatusCode::OK,
                "the Game form must link to the dedicated-host confirmation page"
            );
        }
        assert!(page.contains("value=\"sanction\""));
        for (router, actor) in [(&initial, &moderator), (&unqualified, &staff)] {
            let page = html(actor.get(router, GAME_CREATE, lang).await?, StatusCode::OK).await?;
            assert!(!page.contains("value=\"issue_game_sanction\""));
            assert!(confirmation_link(&page, GAME_CONFIRM).is_err());
        }
        assert_eq!(
            staff.get(&unqualified, &confirm, lang).await?.status(),
            StatusCode::NOT_FOUND
        );
        if mode != "enabled" {
            assert!(link.is_err());
            assert_eq!(
                staff.get(&initial, &confirm, lang).await?.status(),
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                staff
                    .post(&initial, &confirm, lang, "current_password=test")
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
            if mode == "no-feature" {
                let request = format!("{ENFORCEMENT}/{}", Uuid::now_v7());
                let target = Uuid::now_v7();
                let character = Uuid::now_v7();
                let (start, end) = (1_800_000_000, 1_800_003_600);
                let command = game_form(profile, target, character, start, end);
                assert_eq!(
                    staff
                        .post(&initial, &request, lang, &command)
                        .await?
                        .status(),
                    StatusCode::NOT_FOUND
                );
            }
            continue;
        }
        let link = link?;
        assert_eq!(
            moderator.get(&initial, &confirm, lang).await?.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            moderator
                .post(&initial, &confirm, lang, "current_password=test+password")
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );

        let target = account(pool, &password).await?;
        let character = Uuid::now_v7();
        let world = Uuid::now_v7();
        let (start, end): (i64, i64) = sqlx::query_as(
            "SELECT floor(extract(epoch FROM clock_timestamp()))::bigint,
                    floor(extract(epoch FROM clock_timestamp()+interval '1 hour'))::bigint",
        )
        .fetch_one(pool)
        .await?;
        sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='fixture',complete_through=$1,observed_at=$1 WHERE id=1")
            .bind(start).execute(pool).await?;
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'fixture','1','1',$2,decode(repeat('00',32),'hex'))")
            .bind(target).bind(start).execute(pool).await?;
        sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Review Fixture','AVAILABLE')")
            .bind(target).bind(character).bind(world).execute(pool).await?;
        sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at) VALUES($1,$2,$3,1,1,1,1,1,now()-interval '1 hour')")
            .bind(character).bind(target).bind(world).execute(pool).await?;
        let (before_confirmation, _) = game_action(&page)?;
        let command = game_form(profile, target, character, start, end);
        assert_eq!(
            staff
                .post(&initial, before_confirmation, lang, &command)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        staff
            .confirm(&initial, pool, &link, lang, GAME_CREATE)
            .await?;
        // A newly built server uses the durable confirmation from the old process.
        let restarted = app(pool, profiles)?;
        let page = html(
            staff.get(&restarted, GAME_CREATE, lang).await?,
            StatusCode::OK,
        )
        .await?;
        let (path, operation) = game_action(&page)?;
        let bad_character = game_form(profile, target, Uuid::nil(), start, end);
        assert_eq!(
            staff
                .post(&restarted, path, lang, &bad_character)
                .await?
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        for _ in 0..2 {
            let issued = staff.post(&restarted, path, lang, &command).await?;
            assert_eq!(issued.status(), StatusCode::SEE_OTHER);
            assert_eq!(issued.headers()[header::LOCATION], ENFORCEMENT);
        }
        let stream: Uuid = sqlx::query_scalar(
            "SELECT sanction_stream_id FROM support_enforcement_commands WHERE operation_id=$1 AND profile=$2 AND intent='APPLY'",
        ).bind(operation).bind(profile).fetch_one(pool).await?;
        let audits: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='game.enforcement.requested'",
        ).bind(operation).fetch_one(pool).await?;
        assert_eq!(audits, 1);
        let list = html(
            staff.get(&restarted, ENFORCEMENT, lang).await?,
            StatusCode::OK,
        )
        .await?;
        let detail = format!("{ENFORCEMENT}/{stream}");
        assert!(list.contains(&detail));
        let detail = html(staff.get(&restarted, &detail, lang).await?, StatusCode::OK).await?;
        assert!(detail.contains("Chat conduct"));
        let export = oteryn_support::sanctions::export::read_page(
            pool,
            oteryn_support::sanctions::export::Page {
                after: None,
                limit: 10,
            },
        )
        .await?;
        assert!(String::from_utf8(export)?.contains(&stream.to_string()));
        sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp() WHERE account_id=$1")
            .bind(staff.id)
            .execute(pool)
            .await?;
        assert_eq!(
            staff.post(&restarted, path, lang, &command).await?.status(),
            StatusCode::FORBIDDEN
        );
    }
    db.close().await
}

fn game_action(page: &str) -> TestResult<(&str, Uuid)> {
    let (form, _) = page
        .split_once("value=\"issue_game_sanction\"")
        .ok_or("missing Game form")?;
    let (_, action) = form
        .rsplit_once("action=\"")
        .ok_or("missing Game form action")?;
    let (path, _) = action
        .split_once('"')
        .ok_or("unterminated Game form action")?;
    let operation = path
        .strip_prefix(ENFORCEMENT)
        .and_then(|tail| tail.strip_prefix('/'))
        .ok_or("unexpected Game form action")?;
    Ok((path, Uuid::parse_str(operation)?))
}

fn game_form(profile: &str, target: Uuid, character: Uuid, start: i64, end: i64) -> String {
    format!(
        "action=issue_game_sanction&lock_version=1&profile={profile}&target={target}&character={character}&effective_at={start}&expires_at={end}&reason_code=7&public_reason=Chat+conduct&moderator_notes="
    )
}
