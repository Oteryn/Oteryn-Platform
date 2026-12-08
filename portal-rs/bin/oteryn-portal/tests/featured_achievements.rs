#[path = "../src/featured_achievements.rs"]
mod featured_achievements;

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
};
use oteryn_db::test_support::{create_fixture_schema, drop_fixture_schema, global_lock_guard};
use oteryn_web::AppState;
use oteryn_world::catalog::achievements::{Candidate, verify};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const AWARDS: [&str; 2] = ["oteryn:achievement/first", "oteryn:achievement/second"];
const NAMES: [&str; 2] = ["First Expedition", "Second Expedition"];
const AUTHORITY: &str = "featured-router-test";
const OWNER_PATH: &str = "/en/account/badges";
const PUBLIC_PATH: &str = "/en/characters/Aldric";

#[tokio::test]
async fn featured_achievements_through_portal_router() -> Result {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    // Configure the real router in a fresh process without mutating the test runner's environment.
    if std::env::var_os("FEATURED_ROUTER_TEST_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "featured_achievements_through_portal_router",
                "--nocapture",
            ])
            .env("FEATURED_ROUTER_TEST_CHILD", "1")
            .env("OTERYN_ENV", "testing")
            .env("APP_ENV", "testing")
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.invalid")
            .env("OTERYN_ACCOUNT_BADGES_ENABLED", "true")
            .env("OTERYN_CHARACTER_PROFILES_ENABLED", "true")
            .env("OTERYN_LCFA_ENABLED", "true")
            .env("OTERYN_LCFA_SOURCE_AUTHORITY", AUTHORITY)
            .env("PORTAL_PUBLIC_PROFILES_ENABLED", "true")
            .env("PORTAL_PUBLIC_PROJECTIONS_ENABLED", "true")
            .env("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY", AUTHORITY)
            .env("PORTAL_G4_ACHIEVEMENTS_SERVING_ENABLED", "true")
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }

    let _guard = global_lock_guard().await?;
    let admin = PgPool::connect(&url).await?;
    let schema = format!("featured_router_{}", Uuid::now_v7().simple());
    create_fixture_schema(&admin, &schema).await?;
    let db = PgPool::connect_with(
        admin
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", schema.as_str())]),
    )
    .await?;
    let result = exercise(&db).await;
    db.close().await;
    drop_fixture_schema(&admin, &schema).await?;
    result
}

async fn exercise(db: &PgPool) -> Result {
    oteryn_db::migrate(db).await?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let [owner, character, world] = [(); 3].map(|()| Uuid::now_v7());
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'featured@example.invalid','fixture','active','en',now())")
        .bind(owner).execute(db).await?;
    sqlx::query("INSERT INTO world_status(id,name) VALUES($1,'Fixture World')")
        .bind(world)
        .execute(db)
        .await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'1','1',$3,$4)")
        .bind(owner).bind(AUTHORITY).bind(now).bind([0u8;32].as_slice()).execute(db).await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority=$1,complete_through=$2,observed_at=$2 WHERE id=1")
        .bind(AUTHORITY).bind(now).execute(db).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Aldric','AVAILABLE')")
        .bind(owner).bind(character).bind(world).execute(db).await?;
    sqlx::query(
        "INSERT INTO character_profiles(account_id,character_id,hidden) VALUES($1,$2,false)",
    )
    .bind(owner)
    .bind(character)
    .execute(db)
    .await?;
    sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation) VALUES($1,$2,$3,1,1,1,1,1)")
        .bind(character).bind(owner).bind(world).execute(db).await?;
    sqlx::query("UPDATE public_projection_state SET highest_epoch=1 WHERE id=1")
        .execute(db)
        .await?;
    sqlx::query(
        "INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload)
        VALUES('character_profile','',true,1,1,$1,'null'),('character_profile',$2,false,1,1,$1,$3)",
    )
    .bind(now)
    .bind(character.to_string())
    .bind(json!({"profile":[{"world_id":world,"name":"Aldric","level":"42","vocation":1}]}))
    .execute(db)
    .await?;

    let session = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
        SELECT $1,id,$3,'fixture',now()+interval '1 hour',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2")
        .bind(Sha256::digest(session.as_bytes()).to_vec()).bind(owner).bind(&csrf).execute(db).await?;
    let cookie = format!("{}={session}", oteryn_web::session::COOKIE_NAME);
    let web = || oteryn_web::router_with_portal_entry_points(AppState { db: db.clone() }, "static");
    let app = featured_achievements::mount(web(), db.clone());
    let save = |version, awards: &[&str]| {
        let mut fields = vec![
            ("_csrf", csrf.clone()),
            ("profile", character.to_string()),
            ("version", i64::to_string(&version)),
        ];
        fields.extend(
            awards
                .iter()
                .map(|award| ("achievement", (*award).to_owned())),
        );
        serde_urlencoded::to_string(fields)
    };

    let first = catalogue('a', true)?;
    install(db, &first).await?;
    request(
        &app,
        OWNER_PATH,
        Some(&cookie),
        Some(save(0, &[])?),
        StatusCode::SEE_OTHER,
    )
    .await?;
    let owner_unavailable = request(&app, OWNER_PATH, Some(&cookie), None, StatusCode::OK).await?;
    assert!(owner_unavailable.contains("No successful update yet"));

    publish(db, &first, character, world, now, 1).await?;
    let form = request(&app, OWNER_PATH, Some(&cookie), None, StatusCode::OK).await?;
    assert!(NAMES.iter().all(|name| form.contains(name)));
    request(
        &app,
        OWNER_PATH,
        Some(&cookie),
        Some(save(1, &AWARDS)?),
        StatusCode::SEE_OTHER,
    )
    .await?;
    let public = request(&app, PUBLIC_PATH, None, None, StatusCode::OK).await?;
    assert!(public.contains("Featured achievements"));
    assert!(public.contains("<li>First Expedition</li><li>Second Expedition</li>"));
    assert!(!public.contains("oteryn:achievement/"));
    assert!(!public.contains(&owner.to_string()));
    let polish = request(&app, "/pl/characters/Aldric", None, None, StatusCode::OK).await?;
    assert!(polish.contains("Wyróżnione osiągnięcia"));
    assert!(NAMES.iter().all(|name| polish.contains(name)));

    request(
        &app,
        OWNER_PATH,
        Some(&cookie),
        Some(save(2, &[AWARDS[1], AWARDS[0]])?),
        StatusCode::SEE_OTHER,
    )
    .await?;
    let conflict = request(
        &app,
        OWNER_PATH,
        Some(&cookie),
        Some(save(2, &[])?),
        StatusCode::CONFLICT,
    )
    .await?;
    assert!(conflict.contains("Your selections changed"));
    let ordered = request(&app, PUBLIC_PATH, None, None, StatusCode::OK).await?;
    assert!(ordered.contains("<li>Second Expedition</li><li>First Expedition</li>"));

    let mut disabled = oteryn_characters::badges::http::configured(db.clone());
    disabled.enabled = false;
    let off = featured_achievements::mount_with_service(web(), db.clone(), disabled);
    let off_profile = request(&off, PUBLIC_PATH, None, None, StatusCode::OK).await?;
    assert!(!off_profile.contains("Featured achievements"));
    assert!(NAMES.iter().all(|name| !off_profile.contains(name)));
    request(
        &off,
        OWNER_PATH,
        Some(&cookie),
        Some(save(3, &[])?),
        StatusCode::NOT_FOUND,
    )
    .await?;

    let next = catalogue('b', false)?;
    install(db, &next).await?;
    let unavailable = request(&app, PUBLIC_PATH, None, None, StatusCode::OK).await?;
    assert!(unavailable.contains(&format!(
        "Unavailable. Last successful update (Unix seconds) {now}"
    )));
    assert!(NAMES.iter().all(|name| !unavailable.contains(name)));
    publish(db, &next, character, world, now, 2).await?;
    let current = request(&app, PUBLIC_PATH, None, None, StatusCode::OK).await?;
    assert!(current.contains("<li>First Expedition</li>"));
    assert!(!current.contains(NAMES[1]));

    sqlx::query("UPDATE public_character_families_v2_watermarks SET complete_through=$1 WHERE family='character_achievements'")
        .bind(now - 60).execute(db).await?;
    let stale_feed = request(&app, PUBLIC_PATH, None, None, StatusCode::OK).await?;
    assert!(stale_feed.contains(&format!(
        "Unavailable. Last successful update (Unix seconds) {now}"
    )));
    assert!(NAMES.iter().all(|name| !stale_feed.contains(name)));
    sqlx::query("UPDATE public_character_families_v2_watermarks SET complete_through=$1 WHERE family='character_achievements'")
        .bind(now).execute(db).await?;

    request(
        &app,
        OWNER_PATH,
        Some(&cookie),
        Some(save(3, &[])?),
        StatusCode::SEE_OTHER,
    )
    .await?;
    let cleared = request(&app, PUBLIC_PATH, None, None, StatusCode::OK).await?;
    assert!(!cleared.contains("Featured achievements"));
    assert!(NAMES.iter().all(|name| !cleared.contains(name)));
    Ok(())
}

fn catalogue(revision: char, second_featureable: bool) -> Result<Candidate> {
    let source = "a".repeat(40);
    let data = serde_json::to_vec(&json!({
        "contract_version":1, "source_revision":source,
        "catalogue_revision":format!("sha256:{}", revision.to_string().repeat(64)),
        "achievements":[
            {"achievement_id":AWARDS[0],"name":NAMES[0],"version":"1","featureable":true},
            {"achievement_id":AWARDS[1],"name":NAMES[1],"version":"1","featureable":second_featureable}
        ]
    }))?;
    let digest = format!("{:x}", Sha256::digest(&data));
    Ok(verify(
        &data,
        format!("{digest}\n").as_bytes(),
        &source,
        &digest,
    )?)
}

async fn install(db: &PgPool, candidate: &Candidate) -> Result {
    let mut tx = db.begin().await?;
    candidate.persist_inactive(&mut tx).await?;
    candidate.activate(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

// Seed the accepted feed storage cut. The router must go through Community for
// ownership, coverage, catalogue activation and name resolution.
async fn publish(
    db: &PgPool,
    catalogue: &Candidate,
    character: Uuid,
    world: Uuid,
    now: i64,
    revision: i64,
) -> Result {
    let mut tx = db.begin().await?;
    let body = json!([{
        "world_id":world,"character_revision":"1","catalogue_revision":catalogue.catalogue_revision(),
        "earned":AWARDS.map(|key| json!({"key":key,"earned_at":(now-10).to_string()})),
    }]);
    sqlx::query("INSERT INTO achievement_feed_heads(source_authority,character_id,epoch,revision,observed,body,activation_id,bound_world,bound_character_revision)
         SELECT $1,$2,1,$3,$4,$5,activation_id,$6,'1' FROM achievement_catalogue_revisions WHERE catalogue_revision=$7
         ON CONFLICT(source_authority,character_id) DO UPDATE SET revision=excluded.revision,body=excluded.body,activation_id=excluded.activation_id")
         .bind(AUTHORITY).bind(character).bind(revision).bind(now).bind(body).bind(world.to_string()).bind(catalogue.catalogue_revision()).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO public_character_families_v2_watermarks(family,source_authority,epoch,complete_through)
        VALUES('character_achievements',$1,1,$2) ON CONFLICT(family) DO UPDATE SET complete_through=excluded.complete_through")
        .bind(AUTHORITY).bind(now).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn request(
    app: &Router,
    path: &str,
    cookie: Option<&str>,
    form: Option<String>,
    expected: StatusCode,
) -> Result<String> {
    let mut request = Request::builder()
        .uri(path)
        .header(header::HOST, "portal.example.invalid")
        .extension(ConnectInfo(
            "192.0.2.10:443".parse::<std::net::SocketAddr>()?,
        ));
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    if form.is_some() {
        request = request
            .method("POST")
            .header(header::ORIGIN, "https://portal.example.invalid")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(form.unwrap_or_default()))?)
        .await?;
    let status = response.status();
    let html = String::from_utf8(to_bytes(response.into_body(), 256_000).await?.to_vec())?;
    assert_eq!(status, expected, "{path}: {html}");
    Ok(html)
}
