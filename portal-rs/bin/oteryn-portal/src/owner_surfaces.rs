//! Host composition for owner-facing account readers and routes.
use axum::{Extension, Router};
use oteryn_characters::overview::Readers;
use oteryn_playerdata::{
    authority::JournalLoginAuthority,
    journal::PROGRESS_SOURCE,
    logins::{self, Logins, UnavailableAuthority},
};
use oteryn_web::session::SessionLayer;
use sqlx::PgPool;
use std::sync::Arc;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub(super) fn mount(app: Router, pool: PgPool) -> Router {
    let enabled = |flag| std::env::var(flag).as_deref() == Ok("true");
    let flags = logins::Flags {
        progress_read_enabled: enabled("OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED"),
        game_login_history_enabled: enabled("OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED"),
        ..logins::Flags::default()
    };
    let source = std::env::var(PROGRESS_SOURCE)
        .ok()
        .filter(|s| !s.is_empty());
    let login_visible =
        flags.progress_read_enabled && flags.game_login_history_enabled && source.is_some();
    let logins = Logins {
        pool: pool.clone(),
        flags,
        authority: match source {
            Some(source) => Arc::new(JournalLoginAuthority { source }),
            None => Arc::new(UnavailableAuthority),
        },
    };

    let mut readers = Readers::default();
    if let Some(outfit) = oteryn_community::families::configured_outfit_link(pool.clone()) {
        readers.outfit = Some(Arc::new(outfit));
    }
    if oteryn_community::profiles::enabled() {
        let directory = oteryn_community::profiles::Directory::configured(pool.clone());
        readers.public_profile = Some(Arc::new(move |character, name| {
            let directory = directory.clone();
            Box::pin(async move {
                directory
                    .identity_by_name(&name)
                    .await
                    .is_ok_and(|profile| profile.is_some_and(|profile| profile.id == character))
            })
        }));
    }
    if login_visible {
        let logins = logins.clone();
        readers.game_login = Some(Arc::new(move |account| {
            let logins = logins.clone();
            Box::pin(async move { latest_game_login(&logins, account).await })
        }));
    }
    if enabled("PANEL_PREMIUM_PAYMENTS") {
        let pool = pool.clone();
        readers.premium_days = Some(Arc::new(move |account| {
            let pool = pool.clone();
            Box::pin(async move { consumed_premium_days(&pool, account).await })
        }));
    }

    let mut layer = SessionLayer::new(pool);
    layer.csrf.trusted_origins = std::env::var("OTERYN_PUBLIC_ORIGIN")
        .ok()
        .into_iter()
        .collect();
    app.layer(Extension(readers))
        .merge(logins::web::router(logins, layer))
}

async fn latest_game_login(logins: &Logins, account: Uuid) -> Option<String> {
    let history = logins.history(account).await.ok()?;
    let latest = history.first().filter(|entry| !entry.stale)?;
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(latest.entered_at) * 1_000_000)
        .ok()?
        .format(&Rfc3339)
        .ok()
}

async fn consumed_premium_days(pool: &PgPool, account: Uuid) -> Option<i32> {
    // Match Store's interval calculation. The latest lifecycle event determines
    // each interval's end, and only elapsed seconds contribute to whole days.
    sqlx::query_scalar(
        "WITH instant AS (SELECT date_trunc('second', statement_timestamp()) AS now)
         SELECT LEAST(2147483647,
             FLOOR(COALESCE(SUM(GREATEST(0, EXTRACT(EPOCH FROM
                 LEAST(i.effective_until,t.now)-i.effective_from))),0)/86400))::integer
         FROM premium_authority p
         JOIN accounts a ON a.id=p.account_id AND a.status='active'
         CROSS JOIN instant t
         LEFT JOIN LATERAL (
             SELECT DISTINCT ON (entitlement_id,effective_from) effective_from,effective_until
             FROM premium_ledger
             WHERE account_id=p.account_id AND effective_from<t.now
             ORDER BY entitlement_id,effective_from,lifecycle_revision DESC
         ) i ON true
         WHERE p.account_id=$1
         GROUP BY p.account_id",
    )
    .bind(account)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::{PROGRESS_SOURCE, mount};
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_web::{AppState, session};
    use sha2::{Digest, Sha256};
    use sqlx::PgPool;
    use tower::ServiceExt;
    use uuid::Uuid;

    const SOURCE: &str = "oteryn:progress:overview-test";

    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    async fn overview(app: &axum::Router, cookie: &str, lang: &str) -> Result<String> {
        let response = app
            .clone()
            .oneshot(
                Request::get("/account")
                    .header(header::ACCEPT_LANGUAGE, lang)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        Ok(String::from_utf8(
            to_bytes(response.into_body(), 65536).await?.to_vec(),
        )?)
    }

    fn app(pool: PgPool) -> axum::Router {
        let app =
            oteryn_web::router_with_portal_entry_points(AppState { db: pool.clone() }, "static");
        mount(
            app.merge(oteryn_community::profiles::configured_router(pool.clone())),
            pool,
        )
    }

    #[tokio::test]
    async fn mounted_overview_uses_qualified_owner_evidence() -> Result {
        const NAME: &str = "owner_surfaces::tests::mounted_overview_uses_qualified_owner_evidence";
        if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
            eprintln!(
                "Skipping PostgreSQL mounted overview test: PORTAL_TEST_DATABASE_URL is unset"
            );
            return Ok(());
        }
        let Ok(flag) = std::env::var("OTERYN_TEST_ACCT_B02_CHILD") else {
            for flag in ["true", "false"] {
                let status = std::process::Command::new(std::env::current_exe()?)
                    .args(["--exact", NAME, "--nocapture"])
                    .env("OTERYN_TEST_ACCT_B02_CHILD", flag)
                    .env("OTERYN_ACCOUNT_OVERVIEW_ENABLED", "true")
                    .env("PANEL_PREMIUM_PAYMENTS", flag)
                    .env("OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED", flag)
                    .env("OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED", flag)
                    .env("OTERYN_ENV", "testing")
                    .env("OTERYN_LCFA_ENABLED", "true")
                    .env("OTERYN_CHARACTER_PROFILES_ENABLED", "true")
                    .env("PORTAL_PUBLIC_PROFILES_ENABLED", "true")
                    .env("OTERYN_LCFA_SOURCE_AUTHORITY", SOURCE)
                    .env(PROGRESS_SOURCE, SOURCE)
                    .status()?;
                assert!(status.success());
            }
            return Ok(());
        };
        let db = crate::reset_http::tests::db::Database::open()
            .await?
            .ok_or("PostgreSQL fixture required")?;
        let pool = &db.pool;
        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
             VALUES('overview-owner@example.test','test-hash','en','active',now()) RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        let foreign: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status)
             VALUES('overview-foreign@example.test','test-hash','en','active') RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        let raw = Uuid::now_v7().simple().to_string().repeat(2);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
             SELECT $1,id,$2,'overview test',now()+interval '1 hour',now()+interval '1 day',native_security_generation
             FROM accounts WHERE id=$3",
        )
        .bind(Sha256::digest(raw.as_bytes()).to_vec())
        .bind("b".repeat(64))
        .bind(owner)
        .execute(pool)
        .await?;
        let cookie = format!("{}={raw}", session::COOKIE_NAME);

        sqlx::query("INSERT INTO premium_authority(account_id) VALUES($1),($2)")
            .bind(owner)
            .bind(foreign)
            .execute(pool)
            .await?;
        sqlx::query(
            "WITH t AS (SELECT date_trunc('second', now()) AS now, uuidv7() AS entitlement)
             INSERT INTO premium_ledger(request_id,account_id,actor_id,event_type,duration_days,reason_sha256,
                                      entitlement_id,lifecycle_revision,delta_seconds,effective_from,effective_until)
             SELECT uuidv7(),$1,$1,'GRANT',20,decode(repeat('00',32),'hex'),
                    entitlement,1,1728000,now-interval '5 days',now+interval '15 days' FROM t
             UNION ALL SELECT uuidv7(),$1,$1,'REVOKE',NULL,decode(repeat('00',32),'hex'),
                    entitlement,2,-1468800,now-interval '5 days',now-interval '2 days' FROM t
             UNION ALL SELECT uuidv7(),$1,$1,'GRANT',4,decode(repeat('00',32),'hex'),
                    uuidv7(),3,345600,now+interval '1 day',now+interval '5 days' FROM t
             UNION ALL SELECT uuidv7(),$2,$2,'GRANT',17,decode(repeat('00',32),'hex'),
                    uuidv7(),1,1468800,now-interval '18 days',now-interval '1 day' FROM t",
        )
        .bind(owner)
        .bind(foreign)
        .execute(pool)
        .await?;
        let (entered, expected_game): (i64, String) = sqlx::query_as(
            "SELECT (extract(epoch FROM t)*1000)::bigint,
                    to_char(t AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
             FROM (SELECT date_trunc('second',now())-interval '1 hour' AS t) login",
        )
        .fetch_one(pool)
        .await?;
        let foreign_entered = entered + 60_000;
        sqlx::query(
            "INSERT INTO pd_game_logins(account_id,login_event_id,projection_epoch,recovery_generation,source_revision,entered_at)
             VALUES($1,uuidv7(),1,1,1,$3),($2,uuidv7(),1,1,1,$4)",
        )
        .bind(owner)
        .bind(foreign)
        .bind(entered)
        .bind(foreign_entered)
        .execute(pool)
        .await?;
        sqlx::query(
            "UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority=$1,
                    complete_through=floor(extract(epoch FROM now())),observed_at=floor(extract(epoch FROM now()))
             WHERE id=1",
        )
        .bind(SOURCE)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
             VALUES($1,$2,'1','1',0,decode(repeat('00',32),'hex'))",
        )
        .bind(owner)
        .bind(SOURCE)
        .execute(pool)
        .await?;
        sqlx::query(
            "WITH world AS (INSERT INTO world_status(id,name) VALUES(uuidv7(),'Amber Reach') RETURNING id)
             INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
             SELECT $1,uuidv7(),id,'Aldric','AVAILABLE' FROM world",
        )
        .bind(owner)
        .execute(pool)
        .await?;
        sqlx::query("UPDATE public_projection_state SET highest_epoch=1 WHERE id=1")
            .execute(pool)
            .await?;
        sqlx::query(
            "INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload)
             SELECT 'character_profile','',true,1,1,floor(extract(epoch FROM now())),'{}'
             UNION ALL
             SELECT 'character_profile',c.character_id::text,false,1,2,floor(extract(epoch FROM now())),
                    jsonb_build_object('profile',jsonb_build_array(jsonb_build_object(
                        'world_id',c.world_id::text,'name',c.name,'level','20','vocation',1)))
             FROM account_characters c WHERE c.account_id=$1",
        ).bind(owner).execute(pool).await?;
        sqlx::query("INSERT INTO character_profiles(account_id,character_id,hidden)
                     SELECT account_id,character_id,false FROM account_characters WHERE account_id=$1")
            .bind(owner).execute(pool).await?;
        let stream = format!("{}:{SOURCE}|36:{owner}|1:1|10:game_login", SOURCE.len());
        sqlx::query(
            "INSERT INTO pd_streams(stream_key,authority,account_id,family,progress,
                                    highest_seen,stored_through,applied_through,published_through,observed_ms,baseline_complete,watermark_recovery)
             VALUES($1,$2,$3,'game_login',true,1,1,1,1,(extract(epoch FROM now())*1000)::bigint,true,1)",
        )
        .bind(&stream)
        .bind(SOURCE)
        .bind(owner.to_string())
        .execute(pool)
        .await?;
        let app = app(pool.clone());
        let pages = [
            (
                "en",
                "Consumed Premium days",
                "Loyalty title",
                "Last game login",
                "Unavailable",
            ),
            (
                "pl",
                "Wykorzystane dni Premium",
                "Tytuł lojalności",
                "Ostatnie logowanie w grze",
                "Niedostępne",
            ),
        ];
        let result = async {
            for (lang, points, title, game, unavailable) in pages {
                let html = overview(&app, &cookie, lang).await?;
                assert!(html.contains(&format!("<dt>{title}</dt><dd>{unavailable}</dd>")));
                let expected = if flag == "true" {
                    &expected_game
                } else {
                    unavailable
                };
                assert!(html.contains(&format!("<dt>{game}</dt><dd>{expected}</dd>")));
                assert!(
                    html.contains(&format!(
                        "<dt>{points}</dt><dd>{}</dd>",
                        if flag == "true" { "3" } else { unavailable }
                    )),
                    "{lang}: wrong consumed Premium total"
                );
                assert!(html.contains("Amber Reach"));
            }
            // The fixture's rate-limit clock starts at the end of the minute.
            // Align it with the publication clock for the profile freshness fence.
            sqlx::query("UPDATE audit_rate_clock SET instant=pg_catalog.statement_timestamp()")
                .execute(pool)
                .await?;
            for (hidden, expected) in [(false, StatusCode::OK), (true, StatusCode::NOT_FOUND)] {
                sqlx::query("UPDATE character_profiles SET hidden=$2 WHERE account_id=$1")
                    .bind(owner)
                    .bind(hidden)
                    .execute(pool)
                    .await?;
                let profile = app
                    .clone()
                    .oneshot(Request::get("/en/characters/Aldric").body(Body::empty())?)
                    .await?;
                assert_eq!(profile.status(), expected);
                let html = overview(&app, &cookie, "en").await?;
                assert!(html.contains("Aldric"));
                assert_eq!(html.contains("href=\"/en/characters/Aldric\""), !hidden);
            }
            sqlx::query("UPDATE pd_streams SET observed_ms=observed_ms-15000 WHERE stream_key=$1")
                .bind(&stream)
                .execute(pool)
                .await?;
            for (lang, _, _, game, unavailable) in pages {
                let html = overview(&app, &cookie, lang).await?;
                assert!(html.contains(&format!("<dt>{game}</dt><dd>{unavailable}</dd>")));
                assert!(!html.contains(&expected_game));
            }
            sqlx::query("UPDATE account_character_feed SET complete_through=946684800 WHERE id=1")
                .execute(pool)
                .await?;
            for (lang, _, _, _, _) in pages {
                let html = overview(&app, &cookie, lang).await?;
                assert!(html.contains("data-roster-verified"));
                assert!(html.contains("2000-01-01 00:00:00 UTC"));
                assert!(!html.contains("Aldric"));
                assert!(!html.contains("Amber Reach"));
            }
            Ok(())
        }
        .await;
        db.close().await?;
        result
    }
}
