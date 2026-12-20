//! Check the serving portal before releasing a durable News email to SMTP.
use bytes::Bytes;
use http::{Method, Request, StatusCode, header};
use http_body_util::Empty;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use oteryn_db::outbox::Uuid;
use std::time::Duration;
use url::Url;

use crate::{Result, Unsubscribe};

#[doc(hidden)]
pub const UNSUBSCRIBE_PROBE_TOKEN: &str = "x-oteryn-unsubscribe-token";
#[doc(hidden)]
pub const UNSUBSCRIBE_PROBE_READY: &str = "x-oteryn-unsubscribe-ready";

#[derive(Debug, thiserror::Error)]
#[error("serving unsubscribe endpoint unavailable")]
pub(crate) struct Unavailable;

/// The portal answered but serves no unsubscribe probe yet: it predates the
/// probe or its unsubscribe routes are not mounted. For a bounded window the
/// job waits without using an attempt.
#[derive(Debug, thiserror::Error)]
#[error("serving portal has no unsubscribe probe")]
pub(crate) struct NotServing;

#[derive(Debug, thiserror::Error)]
#[error("invalid stored unsubscribe link")]
pub(crate) struct InvalidLink;

/// Classify a probe answer: ready, not yet served, or unavailable.
fn probe_result(status: StatusCode, ready: Option<&header::HeaderValue>) -> Result<()> {
    match status {
        StatusCode::NO_CONTENT if ready.is_some_and(|value| value == "1") => Ok(()),
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => Err(NotServing.into()),
        _ => Err(Unavailable.into()),
    }
}

#[derive(Debug)]
pub(crate) struct NewsEndpoint {
    pub(crate) base: Url,
    client: Client<HttpsConnector<HttpConnector>, Empty<Bytes>>,
}

impl NewsEndpoint {
    pub(crate) fn new(base: &str) -> Result<Self> {
        let base = Unsubscribe::route_base(base)?;
        let mut tcp = HttpConnector::new();
        tcp.enforce_http(false);
        tcp.set_connect_timeout(Some(Duration::from_secs(2)));
        let connector = HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(rustls::crypto::aws_lc_rs::default_provider())?
            .https_only()
            .enable_http1()
            .wrap_connector(tcp);
        let client = Client::builder(TokioExecutor::new())
            .retry_canceled_requests(false)
            .build(connector);
        Ok(Self { base, client })
    }

    pub(crate) async fn check(&self, mut endpoint: Url, token: &str) -> Result<()> {
        // Use the same route as GET and one-click POST. A fresh query keeps
        // intermediary responses from being reused across dispatch attempts.
        endpoint.set_query(Some(&format!("dispatch-check={}", Uuid::now_v7())));
        let mut request = Request::builder()
            .method(Method::OPTIONS)
            .uri(endpoint.as_str())
            .header(header::CACHE_CONTROL, "no-store")
            .body(Empty::new())?;
        let mut token = header::HeaderValue::from_str(token)?;
        token.set_sensitive(true);
        request.headers_mut().insert(UNSUBSCRIBE_PROBE_TOKEN, token);
        let response = tokio::time::timeout(Duration::from_secs(5), self.client.request(request))
            .await
            .map_err(|_| Unavailable)?
            .map_err(|_| Unavailable)?;
        probe_result(
            response.status(),
            response.headers().get(UNSUBSCRIBE_PROBE_READY),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_answers_separate_ready_not_served_and_unavailable() {
        let ready = header::HeaderValue::from_static("1");
        let other = header::HeaderValue::from_static("0");
        let outcome = |status, value| match probe_result(status, value) {
            Ok(()) => "ready",
            Err(error) if error.is::<NotServing>() => "not-serving",
            Err(error) if error.is::<Unavailable>() => "unavailable",
            Err(_) => "other",
        };
        assert_eq!(outcome(StatusCode::NO_CONTENT, Some(&ready)), "ready");
        assert_eq!(outcome(StatusCode::NO_CONTENT, Some(&other)), "unavailable");
        assert_eq!(outcome(StatusCode::NO_CONTENT, None), "unavailable");
        assert_eq!(outcome(StatusCode::OK, Some(&ready)), "unavailable");
        assert_eq!(outcome(StatusCode::NOT_FOUND, None), "not-serving");
        assert_eq!(outcome(StatusCode::METHOD_NOT_ALLOWED, None), "not-serving");
        assert_eq!(
            outcome(StatusCode::UNPROCESSABLE_ENTITY, None),
            "unavailable"
        );
        assert_eq!(
            outcome(StatusCode::SERVICE_UNAVAILABLE, None),
            "unavailable"
        );
    }
}
