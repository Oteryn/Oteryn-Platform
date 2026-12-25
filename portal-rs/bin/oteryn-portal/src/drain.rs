//! A single stop signal for all listeners owned by this process.
use axum::{Router, body::Body};
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::sync::{OwnedRwLockReadGuard, RwLock, watch};

pub type Stop = watch::Receiver<()>;

pub async fn stopped(mut stop: Stop) {
    let _ = stop.changed().await;
}

// Native TLS owns its connection tasks. Keep a permit through the final body
// frame and decline further keep-alive requests once a writer starts waiting.
#[derive(Default, Clone)]
pub struct Native(Arc<RwLock<()>>);

impl Native {
    pub fn track(&self, app: Router) -> Router {
        let permits = self.0.clone();
        app.layer(axum::middleware::from_fn(
            move |request, next: axum::middleware::Next| {
                let permit = permits.clone().try_read_owned();
                async move {
                    let Ok(permit) = permit else {
                        return axum::response::IntoResponse::into_response(
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        );
                    };
                    next.run(request).await.map(|body| {
                        Body::new(Tracked {
                            body,
                            _permit: permit,
                        })
                    })
                }
            },
        ))
    }

    pub async fn finish(self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        self.0.write_owned().await
    }
}

struct Tracked {
    body: Body,
    _permit: OwnedRwLockReadGuard<()>,
}

impl hyper::body::Body for Tracked {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

#[tokio::test]
async fn native_drain_waits_for_response_and_closes_admission()
-> Result<(), Box<dyn std::error::Error>> {
    use tower::ServiceExt;
    let gate = Native::default();
    let app = gate.track(Router::new().route("/", axum::routing::get(|| async { "complete" })));
    let request = || axum::http::Request::new(Body::empty());
    let response = app.clone().oneshot(request()).await?;
    let finish = gate.finish();
    tokio::pin!(finish);
    assert!(futures_util::poll!(&mut finish).is_pending());
    assert_eq!(app.oneshot(request()).await?.status(), 503);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 32).await?,
        "complete"
    );
    let _closed = finish.await;
    Ok(())
}
