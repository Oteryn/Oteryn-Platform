#![allow(clippy::unwrap_used)]
use super::*;
#[path = "../../../../test-support/clock.rs"]
mod test_clock;
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode, header},
    routing::get,
};
use image::{ExtendedColorType, ImageEncoder, codecs::webp::WebPEncoder};
use oteryn_web::{
    csrf::CsrfConfig,
    session::{self, BrowserSession, PrivilegeChange, SessionLayer},
};
use oteryn_world::{WorldOptions, WorldStore};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const POOL_CONNECTIONS: u32 = 6;

// All records and images in this module are synthetic; no game fixtures are copied.
fn text(value: &str) -> Text {
    Text {
        pl: format!("PL {value}"),
        en: value.into(),
    }
}
fn definition(version: Uuid, kind: Kind) -> Definition {
    Definition {
        kind,
        world_version: version,
        question: text("Which creature lives here?"),
        clue: text("A small creature with pointed ears."),
        choices: ["fox", "wolf"]
            .into_iter()
            .map(|key| Choice {
                label: text(key),
                source: EntityRef {
                    kind: "synthetic-creature".into(),
                    key: key.into(),
                },
            })
            .collect(),
        correct_choice: 1,
    }
}
fn webp() -> Vec<u8> {
    let mut bytes = Vec::new();
    WebPEncoder::new_lossless(&mut bytes)
        .write_image(
            &[20, 50, 100, 255].repeat(256 * 256),
            256,
            256,
            ExtendedColorType::Rgba8,
        )
        .unwrap();
    bytes
}

const ATLAS_TILE: &str = "0/0/0.webp";

fn build_atlas(output: &std::path::Path, commit: &str) -> TestResult {
    // A synthetic 1×1 24-bit BMP encoded with LZMA-Alone.
    let chunk = [
        93, 0, 0, 128, 0, 255, 255, 255, 255, 255, 255, 255, 255, 0, 33, 19, 67, 62, 61, 84, 79,
        26, 70, 166, 180, 146, 107, 248, 195, 94, 43, 113, 6, 163, 100, 130, 21, 217, 149, 151,
        255, 254, 11, 160, 0,
    ];
    let input = tempfile::tempdir()?;
    std::fs::write(
        input.path().join(format!(
            "minimap-32-100-200-7-{}.bmp.lzma",
            hex::encode(Sha256::digest(chunk))
        )),
        chunk,
    )?;
    oteryn_atlas::tiles::build(
        oteryn_atlas::tiles::TilePipeline { enabled: true },
        input.path(),
        output,
        commit,
    )
    .map_err(std::io::Error::other)?;
    Ok(())
}
fn media(kind: Kind) -> Option<Media> {
    match kind {
        Kind::Quiz => None,
        Kind::Monster | Kind::Atlas => Some(Media {
            kind,
            source_commit: COMMIT.into(),
            bytes: webp(),
        }),
    }
}
struct Database {
    admin: PgPool,
    pool: PgPool,
    schema: String,
    world: WorldStore,
    service: Puzzles,
    version: Uuid,
    account: Uuid,
    today: Date,
}
impl Database {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let url = match std::env::var("PORTAL_TEST_DATABASE_URL") {
            Ok(url) => url,
            Err(std::env::VarError::NotPresent) => {
                eprintln!("SKIPPED PostgreSQL puzzle test: PORTAL_TEST_DATABASE_URL is unset");
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        let schema = format!("puzzles_test_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let search_path = format!("{schema},pg_catalog");
        let pool = PgPoolOptions::new()
            .max_connections(POOL_CONNECTIONS)
            .after_connect(move |conn, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(search_path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        let instant = time::OffsetDateTime::from_unix_timestamp(1_790_035_199)?;
        test_clock::install(&pool, instant).await?;
        let version = Uuid::now_v7();
        sqlx::query("INSERT INTO world_versions (id,source_commit,status) VALUES ($1,$2,'ready')")
            .bind(version)
            .bind(COMMIT)
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE world_active_version SET version_id=$1")
            .bind(version)
            .execute(&pool)
            .await?;
        for key in ["fox", "wolf"] {
            sqlx::query("INSERT INTO world_entities (version_id,kind,key,data,publishable) VALUES ($1,'synthetic-creature',$2,'{}',true)").bind(version).bind(key).execute(&pool).await?;
        }
        let world = WorldStore::new(pool.clone(), WorldOptions { enabled: true });
        world.allow("synthetic-creature", "fox").await?;
        world.allow("synthetic-creature", "wolf").await?;
        let service = Puzzles::new(
            pool.clone(),
            world.clone(),
            Flags {
                daily_puzzles: true,
            },
        );
        let account = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts (id,email,password_hash,status,email_verified_at,locale) VALUES ($1,'synthetic@example.invalid','unused','active',now(),'en')").bind(account).execute(&pool).await?;
        let today = instant.date();
        Ok(Some(Self {
            admin,
            pool,
            schema,
            world,
            service,
            version,
            account,
            today,
        }))
    }
    async fn publish(&self, kind: Kind) -> Result<Uuid, Error> {
        self.service
            .publish(self.today, definition(self.version, kind), media(kind))
            .await
    }
    async fn seed(&self, day: Date, kind: Kind) -> Result<Uuid, Error> {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO puzzles_daily (id,day,kind,world_version,definition,image) VALUES ($1,$2,$3,$4,$5,$6)")
            .bind(id).bind(day).bind(kind.key()).bind(self.version).bind(sqlx::types::Json(definition(self.version,kind)))
            .bind(media(kind).map(|media|media.bytes)).execute(&self.pool).await?;
        Ok(id)
    }
    async fn switch_catalogue(&self) -> Result<Uuid, sqlx::Error> {
        let next_version = Uuid::now_v7();
        sqlx::query("INSERT INTO world_versions (id, source_commit, status) VALUES ($1, repeat('b', 40), 'ready')")
            .bind(next_version)
            .execute(&self.pool)
            .await?;
        sqlx::query("INSERT INTO world_entities (version_id, kind, key, data, publishable) SELECT $1, kind, key, data, publishable FROM world_entities WHERE version_id=$2")
            .bind(next_version)
            .bind(self.version)
            .execute(&self.pool)
            .await?;
        sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
            .bind(next_version)
            .execute(&self.pool)
            .await?;
        Ok(next_version)
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
    fn router(&self) -> Router {
        router(
            self.pool.clone(),
            self.world.clone(),
            Flags {
                daily_puzzles: true,
            },
            CsrfConfig {
                trusted_origins: vec!["https://portal.example.invalid".into()],
                ..CsrfConfig::default()
            },
        )
    }
    async fn login(&self) -> Result<(String, String), Box<dyn std::error::Error>> {
        // Test-only authentication adapter exercises the production session API.
        async fn login(
            State(id): State<Uuid>,
            Extension(session): Extension<BrowserSession>,
        ) -> Result<String, StatusCode> {
            session::rotate(&session, PrivilegeChange::AuthorizedLogin(id, 1))
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            session
                .csrf_token()
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
        }
        let app = Router::new()
            .route("/test-login", get(login))
            .route_layer(axum::middleware::from_fn_with_state(
                SessionLayer::new(self.pool.clone()),
                session::middleware,
            ))
            .with_state(self.account);
        let response = app
            .oneshot(Request::get("/test-login").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let csrf = String::from_utf8(to_bytes(response.into_body(), 4096).await?.to_vec())?;
        Ok((cookie, csrf))
    }
}

#[test]
fn definitions_refuse_ambiguous_or_bad_input_and_badges_are_durable() {
    let valid = definition(Uuid::now_v7(), Kind::Quiz);
    assert!(valid.validate().is_ok());
    for change in 0..6 {
        let mut bad = valid.clone();
        match change {
            0 => bad.correct_choice = 6,
            1 => bad.choices[1] = bad.choices[0].clone(),
            2 => bad.clue.pl.clear(),
            3 => bad.choices.truncate(1),
            4 => bad.choices[0].source.key = "\n".into(),
            _ => bad.world_version = Uuid::nil(),
        }
        assert!(matches!(bad.validate(), Err(Error::Invalid)));
    }
    assert_eq!(
        Progress {
            current: 0,
            best: 7
        }
        .badges(),
        vec![3, 7]
    );
    assert!(Progress::default().badges().is_empty());
}

#[test]
fn choice_aliases_cannot_reference_the_same_entity() {
    let mut quiz = definition(Uuid::now_v7(), Kind::Quiz);
    quiz.choices[0].source.kind = "Creature".into();
    quiz.choices[1].source.kind = "creatures".into();
    assert!(quiz.validate_publication().is_ok());
    quiz.choices[1].source.key = quiz.choices[0].source.key.clone();
    assert!(quiz.validate().is_ok());
    assert!(matches!(quiz.validate_publication(), Err(Error::Invalid)));
}

#[test]
fn monster_publication_rejects_unknown_sprite_request_fields() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("publication.json");
    let mut document = serde_json::json!({
        "publication_id": Uuid::now_v7(),
        "day": "2026-11-22",
        "puzzles": [{
            "definition": definition(Uuid::now_v7(), Kind::Monster),
            "media": {
                "kind": "monster",
                "manifest": "sprites.json",
                "request": { "kind": "creature", "appearance_id": 1 }
            }
        }]
    });
    for (input, pattern) in [
        (
            serde_json::json!({ "kind": "creature", "appearance_id": 1 }),
            None,
        ),
        (
            serde_json::json!({ "kind": "creature", "appearance_id": 1, "pattern": null }),
            None,
        ),
        (
            serde_json::json!({ "kind": "creature", "appearance_id": 1, "pattern": [1, 2, 3] }),
            Some([1, 2, 3]),
        ),
    ] {
        document["puzzles"][0]["media"]["request"] = input;
        std::fs::write(&path, serde_json::to_vec(&document)?)?;
        let parsed = serde_json::to_value(CliPublication::read(&path)?)?;
        assert_eq!(
            parsed["puzzles"][0]["media"]["request"],
            serde_json::to_value(oteryn_world::sprites::Request {
                kind: oteryn_world::sprites::Kind::Creature,
                appearance_id: 1,
                pattern,
            })?
        );
    }
    document["puzzles"][0]["media"]["request"] =
        serde_json::json!({ "kind": "creature", "appearance_id": 1, "pattren": [1, 2, 3] });
    std::fs::write(&path, serde_json::to_vec(&document)?)?;
    assert!(matches!(CliPublication::read(&path), Err(Error::Invalid)));
    Ok(())
}

#[test]
fn media_are_verified_and_monster_pixels_are_silhouettes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let bytes = webp();
    std::fs::write(dir.path().join("sprite.webp"), &bytes)?;
    let request = oteryn_world::sprites::Request {
        kind: oteryn_world::sprites::Kind::Creature,
        appearance_id: 1,
        pattern: None,
    };
    let mut manifest = oteryn_world::sprites::Manifest {
        format: 1,
        game_commit: COMMIT.into(),
        sources: Default::default(),
        thumbnails: vec![oteryn_world::sprites::Thumbnail {
            request,
            pattern: [0, 0, 0],
            file: "sprite.webp".into(),
            sha256: hex::encode(Sha256::digest(&bytes)),
            width: 256,
            height: 256,
        }],
    };
    let media = Media::monster(dir.path(), &manifest, request)?;
    let decoded = image::load_from_memory(&media.bytes)?.to_rgba8();
    assert_eq!(decoded.get_pixel(0, 0).0, [240, 240, 240, 255]);
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let manifest_hash = hex::encode(Sha256::digest(&manifest_bytes));
    let sprite_output = dir.path().join(COMMIT).join(&manifest_hash);
    std::fs::create_dir_all(&sprite_output)?;
    std::fs::write(sprite_output.join("sprite.webp"), &bytes)?;
    std::fs::write(sprite_output.join("manifest.json"), manifest_bytes)?;
    assert_eq!(
        Media::monster_thumbnail(dir.path(), COMMIT, &manifest_hash, request)?.bytes,
        media.bytes
    );
    std::fs::write(sprite_output.join("manifest.json"), b"{}")?;
    assert!(matches!(
        Media::monster_thumbnail(dir.path(), COMMIT, &manifest_hash, request),
        Err(Error::Unavailable)
    ));
    manifest.thumbnails[0].sha256 = "bad".into();
    assert!(Media::monster(dir.path(), &manifest, request).is_err());
    manifest.thumbnails[0].file = "../sprite.webp".into();
    assert!(matches!(
        Media::monster(dir.path(), &manifest, request),
        Err(Error::Invalid)
    ));
    let tile = oteryn_atlas::tiles::Tile {
        path: "sprite.webp".into(),
        sha256: hex::encode(Sha256::digest(&bytes)),
    };
    let mut atlas = oteryn_atlas::tiles::Manifest {
        format_version: 1,
        world_version: COMMIT.into(),
        floor: 7,
        tile_size: 256,
        bounds: oteryn_atlas::tiles::Bounds {
            min_x: 0,
            min_y: 0,
            max_x: 256,
            max_y: 256,
        },
        levels: vec![oteryn_atlas::tiles::Level {
            z: 0,
            width: 256,
            height: 256,
            columns: 1,
            rows: 1,
        }],
        tiles: vec![tile],
    };
    assert!(Media::atlas(dir.path(), &atlas, "sprite.webp").is_ok());
    atlas.tiles.clear();
    assert!(Media::atlas(dir.path(), &atlas, "sprite.webp").is_err());
    Ok(())
}

#[test]
fn new_quiz_rejects_aliases_for_the_same_source() {
    let mut quiz = definition(Uuid::now_v7(), Kind::Quiz);
    quiz.choices[0].source.kind = "Creature".into();
    quiz.choices[1].source.kind = "creatures".into();
    assert!(quiz.validate_publication().is_ok());
    quiz.choices[1].source.key = quiz.choices[0].source.key.clone();
    assert!(
        quiz.validate().is_ok(),
        "previously stored choices remain readable"
    );
    assert!(matches!(quiz.validate_publication(), Err(Error::Invalid)));
}

#[tokio::test]
async fn postgres_publication_is_immutable_and_validates_media_and_sources() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.publish(Kind::Quiz).await?;
    assert!(matches!(db.publish(Kind::Quiz).await, Err(Error::Conflict)));
    assert!(matches!(
        db.service
            .publish(db.today, definition(db.version, Kind::Monster), None)
            .await,
        Err(Error::Invalid)
    ));
    let mut stale = media(Kind::Monster).unwrap();
    stale.source_commit = "b".repeat(40);
    assert!(matches!(
        db.service
            .publish(db.today, definition(db.version, Kind::Monster), Some(stale))
            .await,
        Err(Error::Unavailable)
    ));
    let old = db.today.previous_day().unwrap();
    assert!(matches!(
        db.service
            .publish(old, definition(db.version, Kind::Quiz), None)
            .await,
        Err(Error::Conflict)
    ));
    assert!(
        sqlx::query("UPDATE puzzles_daily SET definition='{}' WHERE id=$1")
            .bind(id)
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM puzzles_daily WHERE id=$1")
            .bind(id)
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert_eq!(db.service.today(db.account).await?.len(), 1);
    db.close().await
}

#[tokio::test]
async fn postgres_atlas_publication_uses_builder_commit_and_fences_active_uuid() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let tiles = tempfile::tempdir()?;
    let other_commit = "b".repeat(40);
    let load = |commit: &str| -> Result<Media, Box<dyn std::error::Error>> {
        build_atlas(tiles.path(), commit)?;
        let directory = tiles.path().join(commit).join("7");
        let manifest = serde_json::from_slice(&std::fs::read(directory.join("manifest.json"))?)?;
        Ok(Media::atlas(&directory, &manifest, ATLAS_TILE)?)
    };
    let definition = definition(db.version, Kind::Atlas);
    assert!(matches!(
        db.service
            .publish(db.today, definition.clone(), Some(load(&other_commit)?))
            .await,
        Err(Error::Unavailable)
    ));
    let id = db
        .service
        .publish(db.today, definition.clone(), Some(load(COMMIT)?))
        .await?;
    let pixels = image::load_from_memory(&db.service.image(db.account, id).await?)?.to_rgba8();
    assert_eq!(pixels.get_pixel(0, 0).0, [20, 50, 100, 255]);
    assert!(matches!(
        db.service
            .publish(db.today, definition.clone(), Some(load(COMMIT)?))
            .await,
        Err(Error::Conflict)
    ));

    // An import of the same source has reusable tiles and different entity evidence.
    let replacement = Uuid::now_v7();
    sqlx::query("INSERT INTO world_versions (id,source_commit,status) VALUES ($1,$2,'ready')")
        .bind(replacement)
        .bind(COMMIT)
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO world_entities (version_id,kind,key,data,publishable) SELECT $1,kind,key,data,publishable FROM world_entities WHERE version_id=$2")
        .bind(replacement).bind(db.version).execute(&db.pool).await?;
    sqlx::query("UPDATE world_active_version SET version_id=$1")
        .bind(replacement)
        .execute(&db.pool)
        .await?;
    let tomorrow = db.today.next_day().unwrap();
    assert!(matches!(
        db.service
            .publish(tomorrow, definition, Some(load(COMMIT)?))
            .await,
        Err(Error::Unavailable)
    ));

    assert_eq!(db.service.today(db.account).await?[0].id, id);
    assert!(!db.service.image(db.account, id).await?.is_empty());
    let (cookie, csrf) = db.login().await?;
    let landing = async || -> Result<_, Box<dyn std::error::Error>> {
        db.router()
            .oneshot(
                Request::get("/en/puzzles")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await
            .map_err(Into::into)
    };
    let submit = async |body: String| -> Result<_, Box<dyn std::error::Error>> {
        db.router()
            .oneshot(
                Request::post(format!("/en/puzzles/{id}/answer"))
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await
            .map_err(Into::into)
    };
    let response = landing().await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains(&format!("/en/puzzles/{id}/answer")));
    assert!(html.contains(&csrf));
    assert_eq!(
        image::load_from_memory(&db.service.image(db.account, id).await?)?.to_rgba8(),
        pixels
    );

    assert_eq!(
        submit("choice=1".to_owned()).await?.status(),
        StatusCode::FORBIDDEN
    );
    let answer = format!("choice=1&_csrf={csrf}");
    let response = submit(answer.clone()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/en/puzzles");
    let response = landing().await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Correct answer."));
    assert!(db.service.answer(db.account, id, 1).await?.correct);

    db.world.deny("synthetic-creature", "wolf").await?;
    assert_eq!(landing().await?.status(), StatusCode::OK);
    assert_eq!(
        submit(answer).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(matches!(
        db.service.today(db.account).await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        db.service.answer(db.account, id, 1).await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        db.service.image(db.account, id).await,
        Err(Error::Unavailable)
    ));
    db.close().await
}

#[tokio::test]
async fn postgres_world_switch_preserves_released_puzzles_and_rejects_mixed_days() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let replacement = Uuid::now_v7();
    sqlx::query("INSERT INTO world_versions (id,source_commit,status) VALUES ($1,$2,'ready')")
        .bind(replacement)
        .bind(COMMIT)
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO world_entities (version_id,kind,key,data,publishable) SELECT $1,kind,key,data,publishable FROM world_entities WHERE version_id=$2")
        .bind(replacement).bind(db.version).execute(&db.pool).await?;
    sqlx::query("UPDATE world_active_version SET previous_version_id=$1")
        .bind(replacement)
        .execute(&db.pool)
        .await?;

    let released = db.publish(Kind::Quiz).await?;
    assert!(db.service.answer(db.account, released, 1).await?.correct);
    assert!(matches!(
        db.world.rollback().await,
        Err(oteryn_world::WorldError::ReleasedPuzzles)
    ));
    let daily = db.service.today(db.account).await?;
    assert_eq!(daily[0].id, released);
    assert!(
        daily[0]
            .answer
            .as_ref()
            .is_some_and(|answer| answer.correct)
    );
    assert!(db.service.answer(db.account, released, 1).await?.replayed);

    let tomorrow = db.today.next_day().ok_or("date overflow")?;
    let staged = tomorrow.next_day().ok_or("date overflow")?;
    let atlas = db
        .service
        .publish(
            staged,
            definition(db.version, Kind::Atlas),
            media(Kind::Atlas),
        )
        .await?;
    test_clock::set(&db.pool, tomorrow.midnight().assume_utc()).await?;
    assert!(db.service.today(db.account).await?.is_empty());
    for _ in 0..2 {
        assert!(matches!(
            db.world.rollback().await,
            Err(oteryn_world::WorldError::ReleasedPuzzles)
        ));
    }
    assert_eq!(db.world.active_version_id().await?, Some(db.version));

    test_clock::set(&db.pool, staged.midnight().assume_utc()).await?;
    let (cookie, csrf) = db.login().await?;
    for (lang, question) in [
        ("en", "Which creature lives here?"),
        ("pl", "PL Which creature lives here?"),
    ] {
        let image_url = format!("/{lang}/puzzles/{atlas}/image");
        // Build a fresh router after advancing the date, using the persisted rows.
        let app = db.router();
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/puzzles"))
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(question));
        assert!(html.contains(&image_url));
        let response = app
            .clone()
            .oneshot(
                Request::get(image_url)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/webp");
        assert_eq!(
            to_bytes(response.into_body(), 1_048_576).await?.as_ref(),
            webp()
        );
        let response = app
            .oneshot(
                Request::post(format!("/{lang}/puzzles/{atlas}/answer"))
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("choice=1&_csrf={csrf}")))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{lang}/puzzles").as_str()
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM puzzles_answers WHERE puzzle_id=$1 AND account_id=$2 AND correct"
        )
        .bind(atlas)
        .bind(db.account)
        .fetch_one(&db.pool)
        .await?,
        1
    );
    assert!(matches!(
        db.world.rollback().await,
        Err(oteryn_world::WorldError::ReleasedPuzzles)
    ));
    let after_expiry = staged.next_day().ok_or("date overflow")?;
    test_clock::set(&db.pool, after_expiry.midnight().assume_utc()).await?;
    assert_eq!(db.world.rollback().await?, replacement);
    assert!(matches!(
        db.service
            .publish(staged, definition(replacement, Kind::Quiz), None)
            .await,
        Err(Error::Conflict)
    ));
    db.service
        .publish(after_expiry, definition(replacement, Kind::Quiz), None)
        .await?;
    assert_eq!(db.service.today(db.account).await?.len(), 1);
    db.close().await
}

#[tokio::test]
async fn postgres_world_rollback_with_legacy_stranded_puzzle_requires_its_world() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let day = db.today.next_day().ok_or("date overflow")?;
    let atlas = db
        .service
        .publish(day, definition(db.version, Kind::Atlas), media(Kind::Atlas))
        .await?;
    let (active, other) = (Uuid::now_v7(), Uuid::now_v7());
    for id in [active, other] {
        sqlx::query("INSERT INTO world_versions (id,source_commit,status) VALUES ($1,$2,'ready')")
            .bind(id)
            .bind(COMMIT)
            .execute(&db.pool)
            .await?;
        sqlx::query("INSERT INTO world_entities (version_id,kind,key,data,publishable) SELECT $1,kind,key,data,publishable FROM world_entities WHERE version_id=$2")
            .bind(id).bind(db.version).execute(&db.pool).await?;
    }
    // Reproduce the pointers left by an older application that switched too early.
    sqlx::query("UPDATE world_active_version SET version_id=$1,previous_version_id=$2")
        .bind(active)
        .bind(other)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        db.service
            .publish(day, definition(active, Kind::Quiz), None)
            .await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        db.world.rollback().await,
        Err(oteryn_world::WorldError::ReleasedPuzzles)
    ));
    assert_eq!(db.world.active_version_id().await?, Some(active));
    sqlx::query("UPDATE world_active_version SET previous_version_id=$1")
        .bind(db.version)
        .execute(&db.pool)
        .await?;
    assert_eq!(db.world.rollback().await?, db.version);
    test_clock::set(&db.pool, day.midnight().assume_utc()).await?;
    assert_eq!(db.service.today(db.account).await?[0].id, atlas);
    assert_eq!(db.service.image(db.account, atlas).await?, webp());
    db.close().await
}

#[tokio::test]
async fn postgres_staff_atlas_publication_requires_editorial_authority() -> TestResult {
    #[derive(Clone, Copy)]
    struct Editor {
        account: Uuid,
        permitted: bool,
    }
    impl PublicationAuthority for Editor {
        fn account(&self) -> Uuid {
            self.account
        }

        async fn authorize(
            &self,
            _: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        ) -> Result<(), Error> {
            if !self.permitted {
                return Err(Error::Forbidden);
            }
            Ok(())
        }

        async fn audit(
            &self,
            tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
            publication: &Publication,
        ) -> Result<(), Error> {
            sqlx::query("INSERT INTO audit_log (actor,action,target,before,after,request_id) VALUES ($1,'puzzles.daily.published',$2,'{}',$3,$4)")
                .bind(self.account)
                .bind(publication.id.to_string())
                .bind(serde_json::json!({
                    "day": publication.day.to_string(),
                    "kind": publication.kind,
                    "world_version": publication.world_version
                }))
                .bind(Uuid::now_v7())
                .execute(&mut **tx)
                .await?;
            Ok(())
        }
    }
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let tiles = tempfile::tempdir()?;
    build_atlas(tiles.path(), COMMIT)?;
    let routes = |flags| {
        publication_router(
            db.pool.clone(),
            db.world.clone(),
            flags,
            PublicationDirectories {
                atlas: Some(tiles.path().to_owned()),
                ..PublicationDirectories::default()
            },
            |extensions| extensions.get::<Editor>().copied(),
        )
    };
    let disabled = routes(Flags::default());
    assert_eq!(
        disabled
            .oneshot(Request::post("/admin/puzzles/publish").body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let mut sessions = SessionLayer::new(db.pool.clone());
    sessions.csrf.trusted_origins = vec!["https://staff.example.invalid".into()];
    let app = routes(Flags {
        daily_puzzles: true,
    })
    .route_layer(axum::middleware::from_fn_with_state(
        sessions,
        session::middleware,
    ));
    let (cookie, csrf) = db.login().await?;
    let editor = Editor {
        account: db.account,
        permitted: true,
    };
    let payload = serde_json::json!({
        "day": db.today.to_string(),
        "definition": definition(db.version, Kind::Atlas),
        "media": {"kind": "atlas", "floor": 7, "zoom": 0, "x": 0, "y": 0}
    });
    let request = |editor: Option<Editor>, payload: serde_json::Value| {
        let mut request = Request::post("/admin/puzzles/publish")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "https://staff.example.invalid")
            .header(header::COOKIE, &cookie)
            .header("x-csrf-token", &csrf)
            .body(Body::from(payload.to_string()))
            .unwrap();
        if let Some(editor) = editor {
            request.extensions_mut().insert(editor);
        }
        request
    };
    let submit = |editor, payload| app.clone().oneshot(request(editor, payload));
    let mut no_csrf = request(Some(editor), payload.clone());
    no_csrf.headers_mut().remove("x-csrf-token");
    assert_eq!(
        app.clone().oneshot(no_csrf).await?.status(),
        StatusCode::FORBIDDEN
    );
    // Both publication attempts share the same canonical creature rows.
    let mut quiz = definition(db.version, Kind::Quiz);
    for (choice, family) in quiz.choices.iter_mut().zip(["Creature", "creatures"]) {
        choice.source.kind = family.into();
        sqlx::query("INSERT INTO world_entities (version_id,kind,key,data,publishable) VALUES ($1,'Creature',$2,'{}',true)")
            .bind(db.version).bind(&choice.source.key).execute(&db.pool).await?;
        db.world.allow(family, &choice.source.key).await?;
    }
    let mut duplicates = quiz.clone();
    duplicates.choices[1].source.key = duplicates.choices[0].source.key.clone();
    let duplicate = serde_json::json!({ "day": db.today.to_string(), "definition": duplicates });
    assert_eq!(
        submit(Some(editor), duplicate).await?.status(),
        StatusCode::BAD_REQUEST
    );
    let response = submit(Some(editor), payload.clone()).await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let response: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    let id: Uuid = serde_json::from_value(response["id"].clone())?;
    assert_eq!(response, serde_json::json!({ "id": id }));
    assert_eq!(db.service.today(db.account).await?[0].id, id);
    let replay = submit(Some(editor), payload.clone()).await?;
    assert_eq!(replay.status(), StatusCode::CREATED);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&to_bytes(replay.into_body(), 4096).await?)?,
        serde_json::json!({ "id": id })
    );
    let mut competing = payload.clone();
    competing["definition"]["correct_choice"] = 0.into();
    assert_eq!(
        submit(Some(editor), competing).await?.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        submit(
            Some(Editor {
                permitted: false,
                ..editor
            }),
            payload.clone()
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    let mut future = payload.clone();
    future["day"] = db.today.next_day().unwrap().to_string().into();
    assert_eq!(
        submit(None, future.clone()).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        submit(
            Some(Editor {
                permitted: false,
                ..editor
            }),
            future.clone()
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    let mut bad_day = future.clone();
    bad_day["day"] = "2026-02-30".into();
    assert_eq!(
        submit(Some(editor), bad_day).await?.status(),
        StatusCode::BAD_REQUEST
    );
    let wrong_commit = "b".repeat(40);
    build_atlas(tiles.path(), &wrong_commit)?;
    let active_manifest = tiles.path().join(COMMIT).join("7").join("manifest.json");
    let manifest_bytes = std::fs::read(&active_manifest)?;
    std::fs::copy(
        tiles
            .path()
            .join(wrong_commit)
            .join("7")
            .join("manifest.json"),
        &active_manifest,
    )?;
    assert_eq!(
        submit(Some(editor), future.clone()).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let replay_without_assets = submit(Some(editor), payload.clone()).await?;
    assert_eq!(replay_without_assets.status(), StatusCode::CREATED);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &to_bytes(replay_without_assets.into_body(), 4096).await?
        )?,
        serde_json::json!({ "id": id })
    );
    std::fs::write(active_manifest, manifest_bytes)?;
    // Represent a publication committed before browser receipts were introduced.
    sqlx::query("DELETE FROM puzzle_browser_publication_receipts WHERE puzzle_id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    let older = submit(Some(editor), payload).await?;
    assert_eq!(older.status(), StatusCode::CREATED);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&to_bytes(older.into_body(), 4096).await?)?,
        serde_json::json!({ "id": id })
    );
    db.world.deny("synthetic-creature", "wolf").await?;
    assert_eq!(
        submit(Some(editor), future).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM puzzles_daily")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    let audit: Vec<(Uuid, String, serde_json::Value)> = sqlx::query_as(
        "SELECT actor,target,after FROM audit_log WHERE action='puzzles.daily.published'",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        audit,
        vec![(
            db.account,
            id.to_string(),
            serde_json::json!({
                "day": db.today.to_string(), "kind": "atlas", "world_version": db.version,
            })
        )]
    );
    let mut duplicate = quiz.clone();
    duplicate.choices[1].source.key = duplicate.choices[0].source.key.clone();
    let quiz_payload = |definition| {
        serde_json::json!({
            "day": db.today.to_string(),
            "definition": definition,
        })
    };
    assert_eq!(
        submit(Some(editor), quiz_payload(duplicate))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        submit(Some(editor), quiz_payload(quiz)).await?.status(),
        StatusCode::CREATED
    );

    db.close().await
}

#[tokio::test]
async fn postgres_one_attempt_replay_wrong_answer_and_account_isolation() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.publish(Kind::Quiz).await?;
    assert!(matches!(
        db.service.answer(db.account, id, 8).await,
        Err(Error::Invalid)
    ));
    assert!(db.service.today(db.account).await?[0].answer.is_none());
    let wrong = db.service.answer(db.account, id, 0).await?;
    assert!(!wrong.correct);
    assert!(db.service.answer(db.account, id, 0).await?.replayed);
    assert!(matches!(
        db.service.answer(db.account, id, 1).await,
        Err(Error::Conflict)
    ));
    let other:Uuid=sqlx::query_scalar("INSERT INTO accounts (email,password_hash,status,email_verified_at,locale) VALUES ('other@example.invalid','unused','active',now(),'pl') RETURNING id").fetch_one(&db.pool).await?;
    assert!(db.service.today(other).await?[0].answer.is_none());
    assert!(db.service.answer(other, id, 1).await?.correct);
    assert_eq!(db.service.progress(db.account).await?.current, 0);
    assert!(matches!(
        db.service.answer(Uuid::now_v7(), id, 1).await,
        Err(Error::Forbidden)
    ));
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(db.account)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        db.service.today(db.account).await,
        Err(Error::Forbidden)
    ));
    db.close().await
}

#[tokio::test]
async fn postgres_concurrent_answers_complete_once_and_award_streak_badges() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::query("INSERT INTO puzzles_streaks (account_id,last_completed,current_streak,best_streak) VALUES ($1,$2-1,6,6)").bind(db.account).bind(db.today).execute(&db.pool).await?;
    let monster = db.publish(Kind::Monster).await?;
    let atlas = db.publish(Kind::Atlas).await?;
    let quiz = db.publish(Kind::Quiz).await?;
    let (a, b, c, d) = tokio::join!(
        db.service.answer(db.account, monster, 1),
        db.service.answer(db.account, atlas, 1),
        db.service.answer(db.account, quiz, 1),
        db.service.answer(db.account, quiz, 1)
    );
    assert!(a?.correct && b?.correct && c?.correct && d?.correct);
    assert_eq!(
        db.service.progress(db.account).await?,
        Progress {
            current: 7,
            best: 7
        }
    );
    assert_eq!(db.service.progress(db.account).await?.badges(), vec![3, 7]);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM puzzles_answers")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 3);
    // As many first answers as pool connections, one per account, must all
    // finish through the full answer path: the public reads before the
    // transaction release their connections, so nothing starves, and distinct
    // accounts never queue on each other's account row.
    let mut accounts = std::collections::HashSet::from([db.account]);
    for index in 1..POOL_CONNECTIONS {
        let account = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts (id,email,password_hash,status,email_verified_at,locale) VALUES ($1,$2,'unused','active',now(),'en')")
            .bind(account).bind(format!("synthetic{index}@example.invalid")).execute(&db.pool).await?;
        accounts.insert(account);
    }
    assert_eq!(accounts.len(), POOL_CONNECTIONS as usize);
    let others: Vec<Uuid> = accounts
        .iter()
        .copied()
        .filter(|account| *account != db.account)
        .collect();
    let mut requests = tokio::task::JoinSet::new();
    for account in others.iter().copied().chain([db.account]) {
        let service = db.service.clone();
        // The other accounts answer for the first time; this one replays.
        requests.spawn(async move { (account, service.answer(account, quiz, 1).await) });
    }
    let mut finished = std::collections::HashSet::new();
    while let Some(joined) = requests.join_next().await {
        let (account, answer) = joined?;
        let answer = answer?;
        assert!(answer.correct);
        assert_eq!(answer.replayed, account == db.account);
        assert!(finished.insert(account));
    }
    assert_eq!(finished, accounts);
    // One account beyond the pool sheds load at the W3-04 bounds instead of
    // queueing: pool admission (250 ms) and the account row lock (500 ms).
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let service = db.service.clone();
        let account = db.account;
        requests.spawn(async move { service.answer(account, quiz, 1).await });
    }
    let mut replayed = 0;
    while let Some(answer) = requests.join_next().await {
        match answer? {
            Ok(answer) => {
                assert!(answer.replayed);
                replayed += 1;
            }
            Err(Error::Database(sqlx::Error::PoolTimedOut)) => {}
            Err(Error::Database(sqlx::Error::Database(error)))
                if error.code().as_deref() == Some("55P03") => {}
            Err(error) => return Err(error.into()),
        }
    }
    assert!(replayed >= 1);
    assert!(db.service.answer(db.account, quiz, 1).await?.replayed);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM puzzles_answers WHERE account_id=$1")
        .bind(db.account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 3);
    assert_eq!(db.service.progress(db.account).await?.current, 7);
    db.close().await
}

#[tokio::test]
async fn postgres_gap_resets_streak_without_removing_badges_and_days_expire() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::query("INSERT INTO puzzles_streaks (account_id,last_completed,current_streak,best_streak) VALUES ($1,$2-2,7,30)").bind(db.account).bind(db.today).execute(&db.pool).await?;
    assert_eq!(
        db.service.progress(db.account).await?,
        Progress {
            current: 0,
            best: 30
        }
    );
    let past = db
        .seed(db.today.previous_day().unwrap(), Kind::Quiz)
        .await?;
    let future = db.seed(db.today.next_day().unwrap(), Kind::Quiz).await?;
    for id in [past, future] {
        assert!(matches!(
            db.service.answer(db.account, id, 1).await,
            Err(Error::NotFound)
        ));
    }
    for kind in [Kind::Monster, Kind::Atlas, Kind::Quiz] {
        let id = db.publish(kind).await?;
        db.service.answer(db.account, id, 1).await?;
    }
    assert_eq!(
        db.service.progress(db.account).await?,
        Progress {
            current: 1,
            best: 30
        }
    );
    assert_eq!(
        db.service.progress(db.account).await?.badges(),
        vec![3, 7, 30]
    );
    assert_eq!(db.service.today(db.account).await?.len(), 3);
    db.close().await
}

#[tokio::test]
async fn postgres_hidden_inactive_or_disabled_sources_fail_closed() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.publish(Kind::Monster).await?;
    db.world.deny("synthetic-creature", "wolf").await?;
    assert!(matches!(
        db.service.today(db.account).await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        db.service.image(db.account, id).await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        db.service.answer(db.account, id, 1).await,
        Err(Error::Unavailable)
    ));
    db.world.allow("synthetic-creature", "wolf").await?;
    assert!(!db.service.image(db.account, id).await?.is_empty());
    sqlx::query("UPDATE world_active_version SET previous_version_id=version_id,version_id=NULL")
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        db.service.today(db.account).await,
        Err(Error::Unavailable)
    ));
    let disabled = Puzzles::new(db.pool.clone(), db.world.clone(), Flags::default());
    assert!(matches!(
        disabled.today(db.account).await,
        Err(Error::Disabled)
    ));
    assert!(matches!(
        disabled.answer(db.account, id, 1).await,
        Err(Error::Disabled)
    ));
    assert!(matches!(
        disabled
            .publish(db.today, definition(db.version, Kind::Quiz), None)
            .await,
        Err(Error::Disabled)
    ));
    db.close().await
}

#[tokio::test]
async fn postgres_legacy_aliases_leave_daily_page_and_answers_available() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO world_entities (version_id,kind,key,data,publishable)
         VALUES ($1,'Creature','fox','{}',true)",
    )
    .bind(db.version)
    .execute(&db.pool)
    .await?;
    db.world.allow("Creature", "fox").await?;

    let other_id = db.publish(Kind::Atlas).await?;
    let mut legacy = definition(db.version, Kind::Quiz);
    legacy.choices[0].source.kind = "Creature".into();
    legacy.choices[1].source.kind = "creatures".into();
    legacy.choices[1].source.key = legacy.choices[0].source.key.clone();
    assert!(matches!(
        db.service.publish(db.today, legacy.clone(), None).await,
        Err(Error::Invalid)
    ));

    // Reproduce a row written before publication started checking aliases.
    let legacy_id: Uuid = sqlx::query_scalar(
        "INSERT INTO puzzles_daily (day,kind,world_version,definition)
         VALUES ($1,'quiz',$2,$3) RETURNING id",
    )
    .bind(db.today)
    .bind(db.version)
    .bind(sqlx::types::Json(&legacy))
    .fetch_one(&db.pool)
    .await?;
    let (cookie, _) = db.login().await?;
    let response = db
        .router()
        .oneshot(
            Request::get("/en/puzzles")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    for id in [legacy_id, other_id] {
        assert!(html.contains(&format!("/en/puzzles/{id}/answer")));
    }
    assert!(
        db.service
            .answer(db.account, legacy_id, legacy.correct_choice)
            .await?
            .correct
    );
    db.close().await
}

#[tokio::test]
async fn postgres_landing_pages_hide_only_the_puzzle_with_a_withdrawn_source() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::query("INSERT INTO world_entities (version_id,kind,key,data,publishable) VALUES ($1,'synthetic-creature','hare','{}',true)")
        .bind(db.version)
        .execute(&db.pool)
        .await?;
    db.world.allow("synthetic-creature", "hare").await?;
    let monster = db.publish(Kind::Monster).await?;
    let mut quiz = definition(db.version, Kind::Quiz);
    quiz.question = text("Which creature has long ears?");
    quiz.choices[1].label = text("hare");
    quiz.choices[1].source.key = "hare".into();
    let quiz_id = db.service.publish(db.today, quiz, None).await?;
    assert_eq!(db.service.today(db.account).await?.len(), 2);

    db.world.deny("synthetic-creature", "wolf").await?;
    let (cookie, csrf) = db.login().await?;
    let app = db.router();
    for lang in ["en", "pl"] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/puzzles"))
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{lang} landing page");
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(&format!("/{lang}/puzzles/{quiz_id}/answer")));
        assert!(!html.contains(&monster.to_string()));
        assert!(!html.contains("Which creature lives here?"));
    }

    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/en/puzzles/{monster}/image"))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    for (id, expected) in [
        (monster, StatusCode::SERVICE_UNAVAILABLE),
        (quiz_id, StatusCode::SEE_OTHER),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("/en/puzzles/{id}/answer"))
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("choice=1&_csrf={csrf}")))?,
            )
            .await?;
        assert_eq!(response.status(), expected);
    }
    db.close().await
}

#[tokio::test]
async fn postgres_landing_pages_show_saved_progress_when_all_puzzles_are_withdrawn() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::query("INSERT INTO puzzles_streaks (account_id,last_completed,current_streak,best_streak) VALUES ($1,$2-1,6,6)")
        .bind(db.account)
        .bind(db.today)
        .execute(&db.pool)
        .await?;
    let (cookie, csrf) = db.login().await?;
    let quiz = db.publish(Kind::Quiz).await?;

    for multiple in [false, true] {
        let mut ids = vec![quiz];
        if multiple {
            ids.push(db.publish(Kind::Monster).await?);
            ids.push(db.publish(Kind::Atlas).await?);
            for id in &ids {
                let response = db
                    .router()
                    .oneshot(
                        Request::post(format!("/en/puzzles/{id}/answer"))
                            .header(header::COOKIE, &cookie)
                            .header(header::ORIGIN, "https://portal.example.invalid")
                            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                            .body(Body::from(format!("choice=1&_csrf={csrf}")))?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
            }
        }
        let streak = if multiple { 7 } else { 6 };
        for withdrawn in [false, true, false] {
            if withdrawn {
                db.world.deny("synthetic-creature", "wolf").await?;
            } else {
                db.world.allow("synthetic-creature", "wolf").await?;
            }
            for (lang, current, best, badge3, badge7, empty) in [
                (
                    "en",
                    "Current streak in days",
                    "Best streak in days",
                    "Explorer — 3 days",
                    "Expert — 7 days",
                    "puzzles are unavailable.",
                ),
                (
                    "pl",
                    "Obecna seria dni",
                    "Najlepsza seria dni",
                    "Odkrywca — 3 dni",
                    "Znawca — 7 dni",
                    "Dzisiejsze zagadki są niedostępne.",
                ),
            ] {
                let response = db
                    .router()
                    .oneshot(
                        Request::get(format!("/{lang}/puzzles"))
                            .header(header::COOKIE, &cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{lang}, multiple={multiple}, withdrawn={withdrawn}"
                );
                assert_eq!(
                    response.headers()[header::CACHE_CONTROL],
                    "private, no-store"
                );
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
                assert!(html.contains(&format!("{current}: {streak}")));
                assert!(html.contains(&format!("{best}: {streak}")));
                assert!(html.contains(badge3));
                assert_eq!(html.contains(badge7), multiple);
                assert_eq!(html.contains(empty), withdrawn);
                assert_eq!(html.contains("Which creature lives here?"), !withdrawn);
                for id in &ids {
                    assert_eq!(html.contains(&id.to_string()), !withdrawn);
                }
            }
        }
        assert_eq!(
            db.service.progress(db.account).await?,
            Progress {
                current: streak,
                best: streak,
            }
        );
    }
    db.close().await
}

#[tokio::test]
async fn postgres_browser_flow_localization_csrf_bad_input_and_replay() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.publish(Kind::Quiz).await?;
    crate::browser::assert_login_availability(db.router(), "/en/puzzles").await?;
    let (cookie, csrf) = db.login().await?;
    for (lang, title) in [("en", "Daily puzzles"), ("pl", "Codzienne zagadki")] {
        let response = db
            .router()
            .oneshot(
                Request::get(format!("/{lang}/puzzles"))
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::REFERRER_POLICY], "same-origin");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(title));
        assert!(html.contains(r##"class="op-skip" href="#main""##));
        assert!(html.contains(&format!(
            r#"class="site-header op-row" aria-label="{title}""#
        )));
        assert!(!html.contains("<header"));
        assert!(html.contains("<label for=\"choice-"));
        assert!(!html.contains("synthetic-creature"));
        assert!(!html.contains("correct_choice"));
        assert!(html.contains(&csrf));
    }
    for (body, origin, expected) in [
        (
            "choice=1".to_owned(),
            "https://portal.example.invalid",
            StatusCode::FORBIDDEN,
        ),
        (
            format!("choice=1&_csrf={csrf}"),
            "https://foreign.example.invalid",
            StatusCode::FORBIDDEN,
        ),
        (
            format!("choice=8&_csrf={csrf}"),
            "https://portal.example.invalid",
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("choice=1&choice=0&_csrf={csrf}"),
            "https://portal.example.invalid",
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("choice=bad&_csrf={csrf}"),
            "https://portal.example.invalid",
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("choice=1&account_id={}&_csrf={csrf}", Uuid::now_v7()),
            "https://portal.example.invalid",
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("choice=1&_csrf={csrf}"),
            "https://portal.example.invalid",
            StatusCode::SEE_OTHER,
        ),
        (
            format!("choice=1&_csrf={csrf}"),
            "https://portal.example.invalid",
            StatusCode::SEE_OTHER,
        ),
        (
            format!("choice=0&_csrf={csrf}"),
            "https://portal.example.invalid",
            StatusCode::CONFLICT,
        ),
    ] {
        let response = db
            .router()
            .oneshot(
                Request::post(format!("/en/puzzles/{id}/answer"))
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, origin)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(response.status(), expected);
    }
    let response = db
        .router()
        .oneshot(
            Request::get("/en/puzzles")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Correct answer."));
    assert!(!html.contains("<form"));
    db.close().await
}

#[tokio::test]
async fn disabled_router_never_connects_to_database() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    let app = router(
        pool.clone(),
        WorldStore::new(pool, WorldOptions::default()),
        Flags::default(),
        CsrfConfig::default(),
    );
    let id = Uuid::now_v7();
    for lang in ["pl", "en"] {
        for path in [
            format!("/{lang}/puzzles"),
            format!("/{lang}/puzzles/{id}/image"),
            format!("/{lang}/puzzles/invalid/image"),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(Request::get(path).body(Body::empty())?)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(
            app.clone()
                .oneshot(Request::post(format!("/{lang}/puzzles/{id}/answer")).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    Ok(())
}

#[tokio::test]
async fn postgres_answer_rechecks_locked_account() -> TestResult {
    let started = std::time::Instant::now();
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.publish(Kind::Quiz).await?;
    let mut suspension = db.pool.begin().await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(db.account)
        .execute(&mut *suspension)
        .await?;
    {
        let answer = db.service.answer(db.account, id, 0);
        tokio::pin!(answer);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    result = &mut answer => panic!("answer passed suspension: {result:?}"),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
                }
                let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity a WHERE a.wait_event_type='Lock' AND EXISTS(SELECT 1 FROM pg_locks l WHERE l.pid=a.pid AND l.relation='accounts'::regclass))")
                    .fetch_one(&db.pool).await?;
                if waiting { break; }
            }
            Ok::<(), sqlx::Error>(())
        }).await??;
        suspension.commit().await?;
        assert!(matches!(answer.await, Err(Error::Forbidden)));
    }
    let counts:(i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM puzzles_answers WHERE account_id=$1),(SELECT count(*) FROM puzzles_streaks WHERE account_id=$1)").bind(db.account).fetch_one(&db.pool).await?;
    assert_eq!(counts, (0, 0));
    db.close().await?;
    eprintln!(
        "postgres_answer_rechecks_locked_account duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_answer_holds_account_lock_while_waiting_for_streak() -> TestResult {
    let started = std::time::Instant::now();
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.publish(Kind::Quiz).await?;
    sqlx::query("INSERT INTO puzzles_streaks(account_id) VALUES($1)")
        .bind(db.account)
        .execute(&db.pool)
        .await?;
    let mut streak = db.pool.begin().await?;
    sqlx::query("SELECT account_id FROM puzzles_streaks WHERE account_id=$1 FOR UPDATE")
        .bind(db.account)
        .fetch_one(&mut *streak)
        .await?;
    {
        let answer = db.service.answer(db.account, id, 0);
        tokio::pin!(answer);
        // Poll the answer until PostgreSQL reports its domain-row lock wait.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    result = &mut answer => panic!("answer did not wait: {result:?}"),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
                }
                let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity a WHERE a.wait_event_type='Lock' AND a.query LIKE 'SELECT account_id FROM puzzles_streaks%' AND EXISTS(SELECT 1 FROM pg_locks l WHERE l.pid=a.pid AND l.relation='puzzles_streaks'::regclass))")
                    .fetch_one(&db.pool).await?;
                if waiting { break; }
            }
            Ok::<(), sqlx::Error>(())
        }).await??;
        let suspension = sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
            .bind(db.account)
            .execute(&db.pool);
        tokio::pin!(suspension);
        tokio::select! {
            result = &mut suspension => panic!("suspension bypassed account lock: {result:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
        // Account-before-domain ordering serializes suspension after the answer.
        streak.commit().await?;
        answer.await?;
        suspension.await?;
    }
    assert!(matches!(
        db.service.answer(db.account, id, 0).await,
        Err(Error::Forbidden)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM puzzles_answers WHERE account_id=$1")
        .bind(db.account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    db.close().await?;
    eprintln!(
        "postgres_answer_holds_account_lock_while_waiting_for_streak duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_controlled_midnight_changes_available_puzzles() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let old = db.publish(Kind::Monster).await?;
    let tomorrow = db.today.next_day().ok_or("date overflow")?;
    let next = db.seed(tomorrow, Kind::Quiz).await?;
    assert_eq!(db.service.today(db.account).await?[0].id, old);
    test_clock::set(&db.pool, tomorrow.midnight().assume_utc()).await?;
    assert_eq!(db.service.today(db.account).await?[0].id, next);
    assert!(matches!(
        db.service.answer(db.account, old, 1).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        db.service.image(db.account, old).await,
        Err(Error::NotFound)
    ));
    assert!(db.service.answer(db.account, next, 1).await?.correct);
    db.close().await
}

async fn during_utc_rollover<T>(
    db: &Database,
    read: impl std::future::Future<Output = T>,
) -> Result<T, Box<dyn std::error::Error>> {
    async fn wait_for_reader(pool: &PgPool, day: Date) -> TestResult {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory'
                     AND classid='puzzles_daily'::regclass::oid AND mode='ShareLock'
                     AND objid=($1::date - DATE '2000-01-01')::oid AND NOT granted)",
                )
                .bind(day)
                .fetch_one(pool)
                .await?;
                if waiting {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await??;
        Ok(())
    }

    let next = db.today.next_day().ok_or("date overflow")?;
    let midnight = next.midnight().assume_utc();
    test_clock::set(&db.pool, midnight - time::Duration::seconds(1)).await?;
    let mut publisher = db.pool.begin().await?;
    Puzzles::lock_publication_day(&mut publisher, db.today).await?;
    let mut next_publisher = db.pool.begin().await?;
    Puzzles::lock_publication_day(&mut next_publisher, next).await?;

    let rollover = async {
        // Both locks use the operator's production lock order on separate connections.
        wait_for_reader(&db.pool, db.today).await?;
        test_clock::set(&db.pool, midnight).await?;
        publisher.commit().await?;
        wait_for_reader(&db.pool, next).await
    };
    tokio::pin!(read);
    tokio::select! {
        biased;
        result = rollover => result?,
        _ = &mut read => return Err("reader finished before taking the new UTC day's lock".into()),
    }
    next_publisher.rollback().await?;
    Ok(read.await)
}

#[tokio::test]
async fn postgres_landing_reads_locked_day_across_utc_midnight() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let old = db.publish(Kind::Monster).await?;
    let tomorrow = db.today.next_day().ok_or("date overflow")?;
    let next = db
        .service
        .publish(
            tomorrow,
            definition(db.version, Kind::Monster),
            media(Kind::Monster),
        )
        .await?;
    let (cookie, _) = db.login().await?;
    let app = crate::with_browser_deadlines(db.router());
    for (lang, title) in [("en", "Daily puzzles"), ("pl", "Codzienne zagadki")] {
        let request = || {
            Request::get(format!("/{lang}/puzzles"))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
        };
        let waiting = during_utc_rollover(&db, app.clone().oneshot(request()?)).await??;
        let after_midnight = app.clone().oneshot(request()?).await?;
        for response in [waiting, after_midnight] {
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains(title));
            for suffix in ["image", "answer"] {
                assert!(
                    html.contains(&format!("/{lang}/puzzles/{next}/{suffix}")),
                    "landing omitted puzzle {next}"
                );
                assert!(!html.contains(&format!("/{lang}/puzzles/{old}/{suffix}")));
            }
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_today_relocks_after_utc_rollover() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    db.publish(Kind::Quiz).await?;
    let tomorrow = db.today.next_day().ok_or("date overflow")?;
    let next = db.seed(tomorrow, Kind::Quiz).await?;
    let daily = during_utc_rollover(&db, db.service.today(db.account)).await??;
    assert_eq!(daily.iter().map(|card| card.id).collect::<Vec<_>>(), [next]);
    db.close().await
}

#[tokio::test]
async fn postgres_image_relocks_after_utc_rollover() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let old = db.publish(Kind::Monster).await?;
    let tomorrow = db.today.next_day().ok_or("date overflow")?;
    let next = db.seed(tomorrow, Kind::Monster).await?;
    let (cookie, _) = db.login().await?;
    let app = db.router();
    let request = |id| {
        Request::get(format!("/pl/puzzles/{id}/image"))
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
    };
    let response = during_utc_rollover(&db, app.clone().oneshot(request(next)?)).await??;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/webp");
    assert_eq!(
        to_bytes(response.into_body(), 1_048_576).await?.as_ref(),
        webp()
    );
    assert_eq!(
        app.oneshot(request(old)?).await?.status(),
        StatusCode::NOT_FOUND
    );
    db.close().await
}

#[tokio::test]
async fn postgres_answer_relocks_after_utc_rollover() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let old = db.publish(Kind::Quiz).await?;
    let tomorrow = db.today.next_day().ok_or("date overflow")?;
    let next = db.seed(tomorrow, Kind::Quiz).await?;
    let (cookie, csrf) = db.login().await?;
    let app = db.router();
    let request = |id, body| {
        Request::post(format!("/en/puzzles/{id}/answer"))
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "https://portal.example.invalid")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
    };
    let valid = || format!("choice=1&_csrf={csrf}");
    let response = during_utc_rollover(&db, app.clone().oneshot(request(next, valid())?)).await??;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/en/puzzles");
    for (id, body, status) in [
        (old, valid(), StatusCode::NOT_FOUND),
        (next, "choice=1".into(), StatusCode::FORBIDDEN),
        (
            next,
            format!("choice=8&_csrf={csrf}"),
            StatusCode::BAD_REQUEST,
        ),
        (next, valid(), StatusCode::SEE_OTHER),
        (next, format!("choice=0&_csrf={csrf}"), StatusCode::CONFLICT),
    ] {
        assert_eq!(
            app.clone().oneshot(request(id, body)?).await?.status(),
            status
        );
    }
    let answers: Vec<(Uuid, i16, bool)> = sqlx::query_as(
        "SELECT puzzle_id, choice, correct FROM puzzles_answers WHERE account_id=$1",
    )
    .bind(db.account)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(answers, [(next, 1, true)]);
    db.close().await
}

#[tokio::test]
async fn postgres_answer_rechecks_source_after_account_wait() -> TestResult {
    let started = std::time::Instant::now();
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.publish(Kind::Quiz).await?;
    let mut blocker = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(db.account)
        .execute(&mut *blocker)
        .await?;
    // The source is withdrawn in the blocking transaction, so the answer's
    // unlocked reads still see it visible and only the recheck under lock can
    // refuse it. Committing releases the account row right after the answer
    // starts waiting, well inside the 500 ms browser lock bound (W3-04).
    sqlx::query("UPDATE world_visibility SET allowed=false,updated_at=now() WHERE kind='synthetic-creature' AND key='wolf'")
        .execute(&mut *blocker)
        .await?;
    let service = db.service.clone();
    let account = db.account;
    let answer = tokio::spawn(async move { service.answer(account, id, 1).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity a WHERE a.wait_event_type='Lock' AND EXISTS(SELECT 1 FROM pg_locks l WHERE l.pid=a.pid AND l.relation='accounts'::regclass))").fetch_one(&db.pool).await?;
            if waiting { break; }
            tokio::task::yield_now().await;
        }
        Ok::<_, sqlx::Error>(())
    }).await??;
    blocker.commit().await?;
    let answered = answer.await?;
    assert!(matches!(answered, Err(Error::Unavailable)), "{answered:?}");
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM puzzles_answers),(SELECT count(*) FROM puzzles_streaks)",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(counts, (0, 0));
    db.close().await?;
    eprintln!(
        "postgres_answer_rechecks_source_after_account_wait duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_browser_lock_waits_release_saturated_pool() -> TestResult {
    let started = std::time::Instant::now();
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.publish(Kind::Quiz).await?;
    let mut blocker = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(db.account)
        .execute(&mut *blocker)
        .await?;
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let service = db.service.clone();
        let account = db.account;
        requests.spawn(async move { service.answer(account, id, 1).await });
    }
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        while let Some(result) = requests.join_next().await {
            assert!(result?.is_err());
        }
        Ok::<_, tokio::task::JoinError>(())
    })
    .await??;
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_millis(250),
            sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&db.pool)
        )
        .await??,
        1
    );
    blocker.rollback().await?;
    db.close().await?;
    eprintln!(
        "postgres_browser_lock_waits_release_saturated_pool duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_account_lock_wait_sheds_as_unavailable() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.publish(Kind::Quiz).await?;
    let (cookie, csrf) = db.login().await?;
    let post = || -> Result<Request<Body>, axum::http::Error> {
        Request::post(format!("/en/puzzles/{id}/answer"))
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "https://portal.example.invalid")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("choice=1&_csrf={csrf}")))
    };
    // Hold the account row longer than the 500 ms browser lock bound (W3-04).
    let mut holder = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(db.account)
        .execute(&mut *holder)
        .await?;
    match db.service.answer(db.account, id, 1).await {
        Err(Error::Database(sqlx::Error::Database(error)))
            if error.code().as_deref() == Some("55P03") => {}
        other => return Err(format!("expected lock timeout, got {other:?}").into()),
    }
    let shed = db.router().oneshot(post()?).await?;
    assert_eq!(shed.status(), StatusCode::SERVICE_UNAVAILABLE);
    holder.rollback().await?;
    let answered = db.router().oneshot(post()?).await?;
    assert_eq!(answered.status(), StatusCode::SEE_OTHER);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM puzzles_answers")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    db.close().await
}

#[tokio::test]
async fn postgres_answer_sheds_held_world_visibility_lock() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.publish(Kind::Quiz).await?;
    let mut blocker = db.pool.begin().await?;
    sqlx::query(
        "SELECT key FROM world_visibility WHERE kind='synthetic-creature' AND key='wolf' FOR UPDATE",
    )
    .execute(&mut *blocker)
    .await?;

    let answer = tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        db.service.answer(db.account, id, 1),
    )
    .await?;
    assert!(matches!(answer, Err(Error::Unavailable)), "{answer:?}");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM puzzles_answers")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    blocker.rollback().await?;
    assert!(db.service.answer(db.account, id, 1).await?.correct);
    db.close().await
}

#[tokio::test]
async fn postgres_answer_retains_visibility_fence_through_commit() -> TestResult {
    let started = std::time::Instant::now();
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.publish(Kind::Quiz).await?;
    sqlx::query("INSERT INTO puzzles_streaks(account_id) VALUES($1)")
        .bind(db.account)
        .execute(&db.pool)
        .await?;
    let mut blocker = db.pool.begin().await?;
    sqlx::query("SELECT account_id FROM puzzles_streaks WHERE account_id=$1 FOR UPDATE")
        .bind(db.account)
        .execute(&mut *blocker)
        .await?;
    let service = db.service.clone();
    let account = db.account;
    let answer = tokio::spawn(async move { service.answer(account, id, 1).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity a WHERE a.wait_event_type='Lock' AND a.query LIKE 'SELECT account_id FROM puzzles_streaks%' AND EXISTS(SELECT 1 FROM pg_locks l WHERE l.pid=a.pid AND l.relation='puzzles_streaks'::regclass))").fetch_one(&db.pool).await?;
            if waiting { return Ok::<_,sqlx::Error>(()); }
            tokio::task::yield_now().await;
        }
    }).await??;
    let world = db.world.clone();
    let hide = tokio::spawn(async move { world.deny("synthetic-creature", "wolf").await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity a WHERE a.wait_event_type='Lock' AND a.query LIKE 'INSERT INTO world_visibility%' AND EXISTS(SELECT 1 FROM pg_locks l WHERE l.pid=a.pid AND l.relation='world_visibility'::regclass))").fetch_one(&db.pool).await?;
            if waiting { return Ok::<_,sqlx::Error>(()); }
            assert!(!hide.is_finished(), "visibility changed before answer committed");
            tokio::task::yield_now().await;
        }
    }).await??;
    blocker.commit().await?;
    assert!(answer.await??.correct);
    hide.await??;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM puzzles_answers")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    assert!(matches!(
        db.service.answer(db.account, id, 1).await,
        Err(Error::Unavailable)
    ));
    db.close().await?;
    eprintln!(
        "postgres_answer_retains_visibility_fence_through_commit duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_publication_is_atomic_and_replays_by_id() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let bytes = webp();
    let floor = format!("{COMMIT}/7");
    let tile = "0/0/0.webp";
    let manifest_path = format!("{floor}/manifest.json");
    std::fs::create_dir_all(dir.path().join(&floor).join("0/0"))?;
    std::fs::write(dir.path().join(&floor).join(tile), &bytes)?;
    let manifest = serde_json::json!({
        "format_version": 1, "world_version": COMMIT, "floor": 7, "tile_size": 256,
        "bounds": {"min_x": 0, "min_y": 0, "max_x": 256, "max_y": 256},
        "levels": [{"z": 0, "width": 256, "height": 256, "columns": 1, "rows": 1}],
        "tiles": [{"path": tile, "sha256": hex::encode(Sha256::digest(&bytes))}]
    });
    let manifest_file = dir.path().join(&manifest_path);
    std::fs::write(&manifest_file, serde_json::to_vec(&manifest)?)?;
    let tile_response = oteryn_atlas::web::router(oteryn_atlas::web::Viewer {
        enabled: true,
        directory: dir.path().into(),
        world: db.world.clone(),
    })
    .oneshot(Request::get(format!("/atlas/tiles/{floor}/{tile}")).body(Body::empty())?)
    .await?;
    assert_eq!(tile_response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(tile_response.into_body(), 1_048_576).await?,
        bytes.as_slice()
    );
    let id = Uuid::now_v7();
    let mut document = serde_json::json!({
        "publication_id": id,
        "day": db.today.to_string(),
        "puzzles": [
            {"definition": definition(db.version, Kind::Atlas),
             "media": {"kind": "atlas", "manifest": manifest_path, "tile": tile}},
            {"definition": definition(db.version, Kind::Quiz)}
        ]
    });
    let mut wrong_version = manifest.clone();
    wrong_version["world_version"] = db.version.to_string().into();
    std::fs::write(&manifest_file, serde_json::to_vec(&wrong_version)?)?;
    let prepared = db
        .service
        .prepare_publication(serde_json::from_value(document.clone())?, dir.path())
        .await?;
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        db.service.activate_publication(&mut tx, prepared).await,
        Err(Error::Unavailable)
    ));
    tx.rollback().await?;
    assert!(db.service.today(db.account).await?.is_empty());
    std::fs::write(&manifest_file, serde_json::to_vec(&manifest)?)?;

    document["puzzles"][1]["definition"]["choices"][0]["source"]["key"] = "hidden".into();

    let prepared = db
        .service
        .prepare_publication(serde_json::from_value(document.clone())?, dir.path())
        .await?;
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        db.service.activate_publication(&mut tx, prepared).await,
        Err(Error::Unavailable)
    ));
    tx.rollback().await?;
    assert!(db.service.today(db.account).await?.is_empty());

    document["puzzles"][1]["definition"] =
        serde_json::to_value(definition(db.version, Kind::Quiz))?;
    let prepared = db
        .service
        .prepare_publication(serde_json::from_value(document.clone())?, dir.path())
        .await?;
    let concurrent = db
        .service
        .prepare_publication(serde_json::from_value(document.clone())?, dir.path())
        .await?;
    // Activation can use the prepared media even if the files are retired.
    dir.close()?;
    let mut tx = db.pool.begin().await?;
    let ids = db
        .service
        .activate_publication(&mut tx, prepared)
        .await?
        .unwrap();
    tx.commit().await?;
    assert_eq!(ids.len(), 2);
    let stored_ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM puzzles_daily WHERE publication_id=$1 ORDER BY kind")
            .bind(id)
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(stored_ids, ids);
    assert_eq!(db.service.image(db.account, ids[0]).await?, bytes);

    // A prepared concurrent attempt must check the now-committed claim.
    let mut tx = db.pool.begin().await?;
    assert_eq!(
        db.service.activate_publication(&mut tx, concurrent).await?,
        None
    );
    tx.commit().await?;

    // A retry after the editorial assets have been retired keeps the original rows.
    let root = std::path::Path::new("unused");
    let replay = db
        .service
        .prepare_publication(serde_json::from_value(document.clone())?, root)
        .await?;
    let mut tx = db.pool.begin().await?;
    assert_eq!(
        db.service.activate_publication(&mut tx, replay).await?,
        None
    );
    tx.commit().await?;

    document["puzzles"][1]["definition"]["correct_choice"] = 0.into();
    let conflict = db
        .service
        .prepare_publication(serde_json::from_value(document)?, root)
        .await?;
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        db.service.activate_publication(&mut tx, conflict).await,
        Err(Error::Conflict)
    ));
    tx.rollback().await?;
    assert_eq!(db.service.today(db.account).await?.len(), 2);
    db.close().await
}

#[tokio::test]
async fn postgres_publication_rejects_mixed_catalogues_on_the_same_utc_day() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let atlas = db.publish(Kind::Atlas).await?;
    let next_version = db.switch_catalogue().await?;

    let publication_id = Uuid::now_v7();
    let tomorrow = db.today.next_day().unwrap();
    let document = |day: Date| -> Result<CliPublication, serde_json::Error> {
        serde_json::from_value(serde_json::json!({
            "publication_id": publication_id,
            "day": day.to_string(),
            "puzzles": [{"definition": definition(next_version, Kind::Quiz)}]
        }))
    };
    let root = std::path::Path::new(".");
    let prepared = db
        .service
        .prepare_publication(document(db.today)?, root)
        .await?;
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        db.service.activate_publication(&mut tx, prepared).await,
        Err(Error::Conflict)
    ));
    tx.rollback().await?;
    let remaining: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM puzzles_daily WHERE day=$1")
        .bind(db.today)
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(remaining, [atlas]);

    // A different day may use the new catalogue. The refused claim rolls back.
    let prepared = db
        .service
        .prepare_publication(document(tomorrow)?, root)
        .await?;
    let mut tx = db.pool.begin().await?;
    assert_eq!(
        db.service
            .activate_publication(&mut tx, prepared)
            .await?
            .unwrap()
            .len(),
        1
    );
    tx.commit().await?;

    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(db.version)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        db.service
            .publish(
                tomorrow,
                definition(db.version, Kind::Atlas),
                media(Kind::Atlas)
            )
            .await,
        Err(Error::Conflict)
    ));
    let daily = db.service.today(db.account).await?;
    assert_eq!(daily.len(), 1);
    assert_eq!(daily[0].id, atlas);
    db.close().await
}

#[tokio::test]
async fn postgres_staged_publication_can_replace_stale_slots_only_before_release() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let day = db.today.next_day().unwrap();
    let original_id = Uuid::now_v7();
    let quiz = |publication_id, version| {
        serde_json::from_value(serde_json::json!({
            "publication_id": publication_id,
            "day": day.to_string(),
            "puzzles": [{"definition": definition(version, Kind::Quiz)}]
        }))
    };
    let root = std::path::Path::new(".");
    let original = db
        .service
        .prepare_publication(quiz(original_id, db.version)?, root)
        .await?;
    let mut tx = db.pool.begin().await?;
    let staged = db
        .service
        .activate_publication(&mut tx, original)
        .await?
        .unwrap()[0];
    tx.commit().await?;

    let next_version = db.switch_catalogue().await?;
    assert!(db.service.today(db.account).await?.is_empty());
    assert!(matches!(
        db.service.answer(db.account, staged, 1).await,
        Err(Error::NotFound)
    ));
    let replacement = db
        .service
        .prepare_publication(quiz(Uuid::now_v7(), next_version)?, root)
        .await?;
    let mut tx = db.pool.begin().await?;
    let released = db
        .service
        .activate_publication(&mut tx, replacement)
        .await?
        .unwrap()[0];
    tx.commit().await?;
    assert_ne!(released, staged);

    // An old receipt stays idempotent and cannot restore its superseded slot.
    let replay = db
        .service
        .prepare_publication(quiz(original_id, db.version)?, root)
        .await?;
    let mut tx = db.pool.begin().await?;
    assert_eq!(
        db.service.activate_publication(&mut tx, replay).await?,
        None
    );
    tx.commit().await?;

    let late = db
        .service
        .prepare_publication(quiz(Uuid::now_v7(), next_version)?, root)
        .await?;
    let mut tx = db.pool.begin().await?;
    db.service.activate_publication(&mut tx, late).await?;
    test_clock::set(&db.pool, day.midnight().assume_utc()).await?;
    let error = tx.commit().await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().message(),
        "published daily puzzles are immutable"
    );
    let daily = db.service.today(db.account).await?;
    assert_eq!(daily.len(), 1);
    assert_eq!(daily[0].id, released);
    assert!(db.service.answer(db.account, released, 1).await?.correct);

    let after_release = db
        .service
        .prepare_publication(quiz(Uuid::now_v7(), next_version)?, root)
        .await?;
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        db.service
            .activate_publication(&mut tx, after_release)
            .await,
        Err(Error::Conflict)
    ));
    tx.rollback().await?;
    db.close().await
}

#[tokio::test]
async fn postgres_configured_puzzle_reads_honor_world_flags() -> TestResult {
    const MODE: &str = "PORTAL_TEST_PUZZLE_WORLD_MODE";
    const TEST: &str = "puzzles::tests::postgres_configured_puzzle_reads_honor_world_flags";
    let Ok(mode) = std::env::var(MODE) else {
        use std::ffi::OsStr;
        #[cfg(unix)]
        use std::os::unix::ffi::OsStrExt;

        for (name, primary, legacy) in [
            ("primary", Some("true"), None),
            ("legacy", None, Some(OsStr::new("1"))),
            ("legacy-veto", Some("true"), Some(OsStr::new("0"))),
            ("primary-veto", Some("false"), Some(OsStr::new("1"))),
            #[cfg(unix)]
            (
                "invalid-legacy",
                Some("true"),
                Some(OsStr::from_bytes(b"\xff")),
            ),
        ] {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command
                .args(["--exact", TEST, "--nocapture"])
                .env(MODE, name)
                .env("OTERYN_DAILY_PUZZLES_ENABLED", "true")
                .env_remove("OTERYN_WORLD_ENABLED")
                .env_remove("PORTAL_WORLD_ENABLED");
            if let Some(value) = primary {
                command.env("OTERYN_WORLD_ENABLED", value);
            }
            if let Some(value) = legacy {
                command.env("PORTAL_WORLD_ENABLED", value);
            }
            let output = command.output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{name}: {stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return Ok(());
    };

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    db.publish(Kind::Quiz).await?;
    let (cookie, _) = db.login().await?;
    let route = configured_router(db.pool.clone());
    for lang in ["en", "pl"] {
        let response = route
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/puzzles"))
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        let admitted = matches!(mode.as_str(), "primary" | "legacy");
        assert_eq!(
            response.status(),
            if admitted {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            },
            "{mode} {lang}",
        );
        let html = to_bytes(response.into_body(), 65_536).await?;
        assert_eq!(
            String::from_utf8_lossy(&html).contains("Which creature lives here?"),
            admitted
        );
    }
    db.close().await
}

#[tokio::test]
async fn postgres_puzzle_routes_use_one_source_snapshot() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.publish(Kind::Monster).await?;
    let replacement = Uuid::now_v7();
    sqlx::query("INSERT INTO world_versions (id,source_commit,status) VALUES ($1,$2,'ready')")
        .bind(replacement)
        .bind("b".repeat(40))
        .execute(&db.pool)
        .await?;
    sqlx::query(
        "INSERT INTO world_entities (version_id,kind,key,data,publishable)
         SELECT $1,kind,key,data,publishable FROM world_entities WHERE version_id=$2",
    )
    .bind(replacement)
    .bind(db.version)
    .execute(&db.pool)
    .await?;

    // Pause the read of fox after PostgreSQL has acquired the statement snapshot.
    // A separate writer can then commit without blocking the reader's MVCC scan.
    sqlx::raw_sql(
        "ALTER TABLE world_visibility RENAME TO puzzle_test_visibility;
         CREATE FUNCTION puzzle_test_source_gate() RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$
         BEGIN
             PERFORM pg_advisory_xact_lock('puzzle_test_visibility'::regclass::oid::bigint);
             RETURN true;
         END;
         $$;
         CREATE VIEW world_visibility AS
             SELECT * FROM puzzle_test_visibility
             WHERE CASE WHEN key='fox' THEN puzzle_test_source_gate() ELSE true END;",
    )
    .execute(&db.pool)
    .await?;

    let (cookie, csrf) = db.login().await?;
    for (swap_approvals, lang) in [(true, "en"), (true, "pl"), (false, "en"), (false, "pl")] {
        // Landing holds the active pointer while it builds the page.
        let routes: &[_] = if swap_approvals {
            &["page", "image", "answer"]
        } else {
            &["image", "answer"]
        };
        for &route in routes {
            sqlx::query("UPDATE puzzle_test_visibility SET allowed=(key='fox' OR $1)")
                .bind(!swap_approvals)
                .execute(&db.pool)
                .await?;
            let mut writer = db.pool.begin().await?;
            sqlx::query(
                "SELECT pg_advisory_xact_lock('puzzle_test_visibility'::regclass::oid::bigint)",
            )
            .execute(&mut *writer)
            .await?;

            let page = format!("/{lang}/puzzles");
            let request = match route {
                "page" => Request::get(&page)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
                "image" => Request::get(format!("{page}/{id}/image"))
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
                _ => Request::post(format!("{page}/{id}/answer"))
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("choice=1&_csrf={csrf}")))?,
            };
            let response = tokio::spawn(db.router().oneshot(request));
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory'
                         AND database=(SELECT oid FROM pg_database WHERE datname=current_database())
                         AND classid=0 AND objid='puzzle_test_visibility'::regclass::oid
                         AND objsubid=1 AND NOT granted)",
                    )
                    .fetch_one(&db.pool)
                    .await?;
                    if waiting {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                Ok::<_, sqlx::Error>(())
            })
            .await??;
            if swap_approvals {
                sqlx::query("UPDATE puzzle_test_visibility SET allowed=(key='wolf')")
                    .execute(&mut *writer)
                    .await?;
            } else {
                sqlx::query(
                    "UPDATE world_active_version SET previous_version_id=version_id,
                     version_id=CASE WHEN version_id=$1 THEN $2 ELSE $1 END WHERE singleton",
                )
                .bind(db.version)
                .bind(replacement)
                .execute(&mut *writer)
                .await?;
            }
            writer.commit().await?;
            let response = response.await??;
            let expected = match (swap_approvals, route) {
                (true, "page") => StatusCode::OK,
                (true, _) => StatusCode::SERVICE_UNAVAILABLE,
                (false, "answer") => StatusCode::SEE_OTHER,
                (false, _) => StatusCode::OK,
            };
            assert_eq!(
                response.status(),
                expected,
                "{lang} {route}, swap approvals: {swap_approvals}"
            );
            if route == "page" {
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
                assert!(!html.contains(&format!("{page}/{id}/image")));
                assert!(!html.contains(&format!("{page}/{id}/answer")));
            } else if !swap_approvals && route == "image" {
                assert_eq!(response.headers()[header::CONTENT_TYPE], "image/webp");
                assert_eq!(to_bytes(response.into_body(), 1_048_576).await?, webp());
            }
        }
        let answers: Vec<(i16, bool)> = sqlx::query_as(
            "SELECT choice,correct FROM puzzles_answers WHERE puzzle_id=$1 AND account_id=$2",
        )
        .bind(id)
        .bind(db.account)
        .fetch_all(&db.pool)
        .await?;
        if swap_approvals {
            assert!(answers.is_empty());
        } else {
            assert_eq!(answers, [(1, true)]);
        }
    }
    db.close().await
}
