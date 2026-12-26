use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use oteryn_gameauth::event_instances::Instance;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const OBSERVED_MS: i64 = 1_790_000_001_000;

fn channel(name: Option<&str>, view: View) -> ChannelView {
    ChannelView {
        world_id: Uuid::now_v7(),
        channel_id: Uuid::now_v7(),
        name: name.map(str::to_owned),
        view,
    }
}
fn observed(instances: Vec<Instance>) -> View {
    View::Observed {
        observed_at_ms: OBSERVED_MS,
        instances,
    }
}
async fn body(response: Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 65_536).await?.to_vec(),
    )?)
}

#[tokio::test]
async fn event_page_separates_active_absent_and_unavailable_channels() -> TestResult {
    let instance = Instance {
        event_instance_id: Uuid::now_v7(),
        event_definition_id: "raid:abdendriel.bearsandwasps".to_owned(),
        bundle_digest: "07".repeat(32),
        fired_at_ms: OBSERVED_MS - 1_000,
        deadline_ms: OBSERVED_MS + 59_000,
    };
    for (lang, none, unavailable, start, end) in [
        (
            "en",
            "No active events.",
            "Event data for this channel is unavailable.",
            "2026-09-21 14:13:20 UTC",
            "2026-09-21 14:14:20 UTC",
        ),
        (
            "pl",
            "Brak aktywnych wydarzeń.",
            "Dane o wydarzeniach na tym kanale są niedostępne.",
            "21.09.2026 14:13:20 UTC",
            "21.09.2026 14:14:20 UTC",
        ),
    ] {
        let content = Content::Channels(vec![
            channel(Some("Running <1>"), observed(vec![instance.clone()])),
            channel(Some("Quiet"), observed(vec![])),
            channel(None, View::Unavailable),
        ]);
        let response = render(lang, content, vec![])?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[axum::http::header::CACHE_CONTROL],
            "no-store"
        );
        let html = body(response).await?;
        assert!(!html.contains("Running <1>"));
        let (running, rest) = html.split_once("<h2>Quiet</h2>").ok_or("quiet channel")?;
        let (quiet, missing) = rest.split_once("<h2>").ok_or("missing channel")?;
        for value in [
            instance.event_definition_id.as_str(),
            &instance.event_instance_id.to_string(),
            start,
            end,
        ] {
            assert!(running.contains(value), "missing {value}");
        }
        assert!(!running.contains(none) && !running.contains(unavailable));
        assert!(quiet.contains(none) && !quiet.contains(unavailable));
        assert!(missing.contains(unavailable) && !missing.contains(none));
    }
    Ok(())
}

#[tokio::test]
async fn event_page_never_shows_a_failed_or_disabled_read_as_no_events() -> TestResult {
    for (content, status, message) in [
        (Content::Off, StatusCode::OK, "gpo11-off"),
        (
            Content::Unavailable,
            StatusCode::SERVICE_UNAVAILABLE,
            "gpo11-unavailable",
        ),
        (
            Content::Channels(vec![]),
            StatusCode::OK,
            "gpo11-no-channels",
        ),
    ] {
        let response = render("en", content, vec![])?;
        assert_eq!(response.status(), status);
        let html = body(response).await?;
        assert!(html.contains(&text("en", message)), "missing {message}");
        assert!(!html.contains(&text("en", "gpo11-none")));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Role(Operation);

impl Permissions for Role {
    async fn check(&self, _: CheckContext, operation: Operation) -> Result<(), super::Error> {
        if self.0 == operation {
            Ok(())
        } else {
            Err(super::Error::Denied)
        }
    }
}

#[tokio::test]
async fn event_page_needs_the_world_read_permission() -> TestResult {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://portal@127.0.0.1:1/unreachable")?;
    let context = CheckContext::new(Uuid::now_v7());
    for (operation, linked, status) in [
        (Operation::Worlds, 1, StatusCode::OK),
        (Operation::Nodes, 0, StatusCode::FORBIDDEN),
    ] {
        let links = navigation(&Role(operation), context, "en").await;
        let url = format!("{PATH}?lang=en");
        assert_eq!(links.iter().filter(|link| link.url == url).count(), linked);
        let state = || Events {
            pool: pool.clone(),
            permissions: Role(operation),
            settings: Default::default(),
        };
        for (enabled, expected) in [(true, status), (false, StatusCode::NOT_FOUND)] {
            let response = router(enabled, state())
                .layer(Extension(context))
                .oneshot(Request::get(url.as_str()).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), expected);
        }
    }
    let rejected = router(
        true,
        Events {
            pool,
            permissions: Role(Operation::Worlds),
            settings: Default::default(),
        },
    )
    .layer(Extension(context))
    .oneshot(Request::get(format!("{PATH}?world=1")).body(Body::empty())?)
    .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    Ok(())
}
