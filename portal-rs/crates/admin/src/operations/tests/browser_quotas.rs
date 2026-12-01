use super::*;
use axum::http::Method;
use oteryn_minigames::{collection, collection_pvp as pvp};
use oteryn_playerdata::{places, progress, reports};
use oteryn_web::csrf::CsrfConfig;
use oteryn_world::{WorldOptions, WorldStore};
use std::sync::Arc;
use uuid::Uuid;

pub(super) async fn charge(
    pool: &PgPool,
    actor: Uuid,
    cookie: &str,
) -> TestResult<Vec<(&'static str, i64, i64)>> {
    let csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(actor)
            .fetch_one(pool)
            .await?;
    let csrf_config = CsrfConfig {
        trusted_origins: vec!["https://portal.test".into()],
        ..CsrfConfig::default()
    };
    let collection_router = |enabled| {
        let world = WorldStore::new(pool.clone(), WorldOptions { enabled });
        let catalogue = collection::Collection::new(
            pool.clone(),
            world,
            progress::ProgressStore::new(pool.clone(), progress::Flags::default(), vec![]),
            collection::Flags {
                collection: enabled,
            },
            None,
        );
        pvp::http::router(
            pvp::Service::new(
                pool.clone(),
                pvp::Flags {
                    pvp: enabled,
                    sets: false,
                },
                pvp::PlatformCollection::new(catalogue, enabled),
                pvp::Unavailable,
            ),
            csrf_config.clone(),
        )
    };
    let places_router = |enabled| {
        places::router(places::PlacesStore::new(
            pool.clone(),
            places::Flags {
                aggregate: enabled,
                ingest: false,
            },
            Arc::new(places::UnresolvedSource),
        ))
        .layer(Extension(csrf_config.clone()))
    };
    let note_router = reports::http::router(reports::Reports::with_session_source(
        pool.clone(),
        reports::Flags::default(),
        |_| None,
    ))
    .layer(Extension(csrf_config.clone()));
    let send = |app: Router, lang: &str, path: &str, form: Option<&str>, token: &str| {
        let request = Request::builder()
            .method(if form.is_some() {
                Method::POST
            } else {
                Method::GET
            })
            .uri(format!("/{lang}/{path}"))
            .header(header::HOST, "portal.test")
            .header(header::COOKIE, cookie);
        let request = match form {
            Some(form) => request
                .header(header::ORIGIN, "https://portal.test")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={token}&{form}"))),
            None => request.body(Body::empty()),
        };
        async move { Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request?).await?.status()) }
    };
    let pvp_path = "collection-pvp";
    let places_path = "atlas/places";
    let participation = "atlas/places/participation";
    let note = "account/journal/reports/weekly-note";
    let export = "account/journal/reports/weekly-note/export";
    let create = Some("op=create&capacity=2");
    let save = Some("body=quota+fixture");
    let opt_in = Some("participating=true");
    let mut observed = Vec::new();
    for (policy, limit, app, path, form, success, invalid_path, invalid_form, invalid_status) in [
        (
            "collection-pvp-action",
            60_i64,
            collection_router(true),
            pvp_path,
            create,
            StatusCode::SEE_OTHER,
            pvp_path,
            Some("op=create&capacity=bad"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "journal-weekly-note-save",
            30,
            note_router.clone(),
            note,
            save,
            StatusCode::SEE_OTHER,
            "account/journal/reports/weekly-note?week=1",
            save,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "journal-weekly-note-export",
            10,
            note_router.clone(),
            export,
            None,
            StatusCode::OK,
            "account/journal/reports/weekly-note/export?format=csv",
            None,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "atlas-hunting-places-read",
            30,
            places_router(true),
            places_path,
            None,
            StatusCode::OK,
            "atlas/places?account_id=another",
            None,
            StatusCode::BAD_REQUEST,
        ),
        (
            "atlas-hunting-places-participation",
            10,
            places_router(true),
            participation,
            opt_in,
            StatusCode::SEE_OTHER,
            participation,
            Some("participating=maybe"),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        for lang in ["en", "pl"] {
            if form.is_some() {
                assert_eq!(
                    send(app.clone(), lang, path, form, "wrong").await?,
                    StatusCode::FORBIDDEN,
                    "{policy} {lang}"
                );
            }
            assert_eq!(
                send(app.clone(), lang, invalid_path, invalid_form, &csrf).await?,
                invalid_status,
                "{policy} {lang}"
            );
            assert_eq!(
                send(app.clone(), lang, path, form, &csrf).await?,
                success,
                "{policy} {lang}"
            );
        }
        // Put the actor one charge from denial across the minute boundary.
        // Keep separate rows for an older denial, an expired denial and a window at the limit.
        sqlx::query(
            "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
             SELECT $1, sha256(CASE WHEN $1 = 'collection-pvp-action' THEN uuid_send($2)
                                   ELSE convert_to($1, 'UTF8') || uuid_send($2) END),
                    date_trunc('minute', statement_timestamp()) + age, $3 + excess
             FROM (VALUES (interval '-2 hours', 1), (interval '-2 minutes', 1),
                          (interval '-1 minute', 0), (interval '0 minutes', 0),
                          (interval '1 minute', 0)) AS sample(age,excess)
             ON CONFLICT(limiter_name,key_hash,window_start) DO UPDATE SET count=excluded.count",
        )
        .bind(policy)
        .bind(actor)
        .bind(limit)
        .execute(pool)
        .await?;
        // Both the first denial and a repeated request must leave a saturated counter.
        for lang in ["pl", "en", "pl"] {
            assert_eq!(
                send(app.clone(), lang, path, form, &csrf).await?,
                StatusCode::TOO_MANY_REQUESTS,
                "{policy} {lang}"
            );
        }
        let rows: Vec<(i64, Option<i64>, bool)> = sqlx::query_as(
            "SELECT count,limit_threshold,denied FROM web_rate_limits
             WHERE limiter_name=$1 AND window_start >= date_trunc('minute',statement_timestamp()) - interval '1 minute'
               AND count > $2",
        )
        .bind(policy)
        .bind(limit)
        .fetch_all(pool)
        .await?;
        assert!((1..=2).contains(&rows.len()), "{policy}");
        assert!(
            rows.iter().all(|row| *row == (limit + 1, None, false)),
            "{policy}: {rows:?}"
        );
        observed.push((policy, limit, i64::try_from(rows.len())? + 1));
    }

    for lang in ["en", "pl"] {
        for (app, path, form, expected) in [
            (
                collection_router(false),
                pvp_path,
                create,
                StatusCode::NOT_FOUND,
            ),
            (
                places_router(false),
                places_path,
                None,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                places_router(false),
                participation,
                opt_in,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            assert_eq!(send(app, lang, path, form, &csrf).await?, expected);
        }
    }
    let tournaments: i64 =
        sqlx::query_scalar("SELECT count(*) FROM collection_pvp_tournaments WHERE organizer=$1")
            .bind(actor)
            .fetch_one(pool)
            .await?;
    assert_eq!(tournaments, 2);
    let note_body: String =
        sqlx::query_scalar("SELECT body FROM pd_weekly_notes WHERE account_id=$1")
            .bind(actor)
            .fetch_one(pool)
            .await?;
    assert_eq!(note_body, "quota fixture");
    let participating: bool =
        sqlx::query_scalar("SELECT participating FROM pd_places_preferences WHERE account_id=$1")
            .bind(actor)
            .fetch_one(pool)
            .await?;
    assert!(participating);
    Ok(observed)
}
