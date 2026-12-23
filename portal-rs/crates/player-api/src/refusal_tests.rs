use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;

#[test]
fn refusals_have_stable_reason_codes() {
    for (error, code) in [
        (Error::Unauthorized, "native_bearer_unauthenticated"),
        (Error::Unavailable, "native_auth_unavailable"),
        (Error::RateLimited, "native_rate_limited"),
    ] {
        assert_eq!(error_reason(error), code);
    }
    for (state, code) in [
        (ReadState::Stale, "roster_stale"),
        (ReadState::Invalid, "roster_invalid"),
        (ReadState::Unavailable, "roster_unavailable"),
        (ReadState::Denied, "roster_denied"),
        (ReadState::Ready, "roster_oversize"),
    ] {
        assert_eq!(roster_reason(state), code);
    }
}

#[test]
fn watermark_age_reads_the_projection_format() {
    for (watermark, epoch) in [
        ("1970-01-01 00:00:01 UTC", 1),
        ("2000-02-29 12:34:56 UTC", 951_827_696),
        ("2000-03-01 00:00:00 UTC", 951_868_800),
        ("2026-12-23 23:59:59 UTC", 1_798_070_399),
    ] {
        assert_eq!(age_seconds(watermark, epoch + 45), Some(45), "{watermark}");
    }
    for watermark in [
        "",
        "2026-12-23 23:59:59",
        "2026-12-23T23:59:59 UTC",
        "2026-13-01 00:00:00 UTC",
        "2026-12-23-1 00:00:00 UTC",
    ] {
        assert_eq!(age_seconds(watermark, 0), None, "{watermark}");
    }
}

#[tokio::test]
async fn logged_and_suppressed_bearer_refusals_answer_alike()
-> Result<(), Box<dyn std::error::Error>> {
    // A missing bearer is refused before the database is used.
    let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let app = router(Api {
        tickets: Tickets::new(
            pool,
            Settings {
                enabled: true,
                nonproduction: true,
            },
            Arc::new(oteryn_gameauth::tickets::DenyOAuth),
        ),
        projection: None,
    });
    for (method, path) in [
        ("POST", "/api/v1/game-auth/tickets"),
        ("GET", "/api/v1/game-auth/native-characters"),
    ] {
        let mut first = None;
        // The first refusal is logged, the second only counted.
        for _ in 0..2 {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())?;
            let Ok(response) = app.clone().oneshot(request).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            let headers = response.headers().clone();
            assert_eq!(headers[header::CACHE_CONTROL], "no-store, private");
            assert_eq!(
                to_bytes(response.into_body(), 1024).await?,
                &br#"{"error":"unauthenticated"}"#[..]
            );
            assert_eq!(&headers, first.get_or_insert_with(|| headers.clone()));
        }
    }
    Ok(())
}
