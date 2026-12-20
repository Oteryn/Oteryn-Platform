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

#[derive(Debug, thiserror::Error)]
#[error("invalid stored unsubscribe link")]
pub(crate) struct InvalidLink;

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
        if response.status() != StatusCode::NO_CONTENT
            || response
                .headers()
                .get(UNSUBSCRIBE_PROBE_READY)
                .is_none_or(|value| value != "1")
        {
            return Err(Unavailable.into());
        }
        Ok(())
    }
}
