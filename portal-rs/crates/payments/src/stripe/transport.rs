use std::{future::Future, pin::Pin, time::Duration};

use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use http_body_util::Full;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};

use crate::Error;

pub(super) const DEADLINE: Duration = Duration::from_secs(8);
pub(super) type Reply<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, Error>> + Send + 'a>>;

pub(super) trait Transport: Send + Sync {
    fn send(&self, request: Request<String>) -> Reply<'_>;
}

type Bytes = axum::body::Bytes;
pub(super) struct HttpTransport(Client<HttpsConnector<HttpConnector>, Full<Bytes>>);

impl HttpTransport {
    pub(super) fn new() -> Result<Self, Error> {
        let mut tcp = HttpConnector::new();
        tcp.enforce_http(false);
        tcp.set_connect_timeout(Some(Duration::from_secs(3)));
        let connector = HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(rustls::crypto::aws_lc_rs::default_provider())
            .map_err(|_| Error::Unavailable)?
            .https_only()
            .enable_http1()
            .wrap_connector(tcp);
        Ok(Self(
            Client::builder(TokioExecutor::new())
                .retry_canceled_requests(false)
                .build(connector),
        ))
    }
}

impl Transport for HttpTransport {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            let refund_post = request.method() == "POST" && request.uri().path() == "/v1/refunds";
            let request = request.map(|body| Full::new(Bytes::from(body)));
            let response = self
                .0
                .request(request)
                .await
                .map_err(|_| Error::Unavailable)?;
            if response.status() == axum::http::StatusCode::NOT_FOUND {
                return Err(Error::NotFound);
            }
            if refund_post && response.status() == axum::http::StatusCode::BAD_REQUEST {
                let body = to_bytes(Body::new(response.into_body()), 256 * 1024)
                    .await
                    .map_err(|_| Error::Unavailable)?;
                let error: serde_json::Value =
                    serde_json::from_slice(&body).map_err(|_| Error::Unavailable)?;
                if error["error"]["type"] == "invalid_request_error"
                    && error["error"]["code"] == "charge_disputed"
                {
                    return Err(Error::StripeChargeDisputed);
                }
                return Err(Error::Unavailable);
            }
            if !response.status().is_success() {
                return Err(Error::Unavailable);
            }
            read_body(Body::new(response.into_body())).await
        })
    }
}

async fn read_body(body: Body) -> Result<Vec<u8>, Error> {
    let bytes = to_bytes(body, 256 * 1024).await.map_err(|error| {
        if std::error::Error::source(&error)
            .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
        {
            Error::ProviderResponseTooLarge
        } else {
            Error::Unavailable
        }
    })?;
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_three_stripe_transport_distinguishes_body_limit() -> Result<(), Error> {
        let within_limit = vec![0; 256 * 1024];
        assert_eq!(
            read_body(Body::from(within_limit.clone())).await?,
            within_limit
        );
        assert!(matches!(
            read_body(Body::from(vec![0; 256 * 1024 + 1])).await,
            Err(Error::ProviderResponseTooLarge)
        ));
        Ok(())
    }
}
