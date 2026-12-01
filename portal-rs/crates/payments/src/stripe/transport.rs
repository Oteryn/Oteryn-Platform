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

#[derive(Debug)]
pub(crate) enum RefundPostError {
    DisputedCharge,
    Other(Error),
}

impl From<Error> for RefundPostError {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

impl From<RefundPostError> for Error {
    fn from(error: RefundPostError) -> Self {
        match error {
            RefundPostError::DisputedCharge => Self::Unavailable,
            RefundPostError::Other(error) => error,
        }
    }
}

pub(super) type RefundReply<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<u8>, RefundPostError>> + Send + 'a>>;

pub(super) trait Transport: Send + Sync {
    fn send(&self, request: Request<String>) -> Reply<'_>;

    fn send_refund(&self, request: Request<String>) -> RefundReply<'_> {
        Box::pin(async move { Ok(self.send(request).await?) })
    }
}

type Bytes = axum::body::Bytes;
pub(super) struct HttpTransport(Client<HttpsConnector<HttpConnector>, Full<Bytes>>);

impl HttpTransport {
    pub(super) fn new() -> Result<Self, Error> {
        let mut tcp = HttpConnector::new();
        tcp.enforce_http(false);
        tcp.set_connect_timeout(Some(Duration::from_secs(3)));
        let connector = HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(rustls::crypto::ring::default_provider())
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

impl HttpTransport {
    async fn send_request(
        &self,
        request: Request<String>,
        refund: bool,
    ) -> Result<Vec<u8>, RefundPostError> {
        let request = request.map(|body| Full::new(Bytes::from(body)));
        let response = self
            .0
            .request(request)
            .await
            .map_err(|_| Error::Unavailable)?;
        let status = response.status();
        if !refund && status == axum::http::StatusCode::NOT_FOUND {
            return Err(Error::NotFound.into());
        }
        if !(status.is_success() || refund && status == axum::http::StatusCode::BAD_REQUEST) {
            return Err(Error::Unavailable.into());
        }
        let bytes = to_bytes(Body::new(response.into_body()), 256 * 1024)
            .await
            .map_err(|_| Error::Unavailable)?;
        if status.is_success() {
            Ok(bytes.to_vec())
        } else {
            Err(refund_rejection(&bytes))
        }
    }
}

fn refund_rejection(bytes: &[u8]) -> RefundPostError {
    #[derive(serde::Deserialize)]
    struct Failure {
        error: Detail,
    }
    #[derive(serde::Deserialize)]
    struct Detail {
        code: String,
        #[serde(rename = "type")]
        kind: String,
    }

    match serde_json::from_slice::<Failure>(bytes) {
        Ok(failure)
            if failure.error.code == "charge_disputed"
                && failure.error.kind == "invalid_request_error" =>
        {
            RefundPostError::DisputedCharge
        }
        _ => Error::Unavailable.into(),
    }
}

impl Transport for HttpTransport {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move { Ok(self.send_request(request, false).await?) })
    }

    fn send_refund(&self, request: Request<String>) -> RefundReply<'_> {
        Box::pin(self.send_request(request, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refund_dispute_refusal_requires_exact_provider_error() {
        assert!(matches!(
            refund_rejection(
                br#"{"error":{"type":"invalid_request_error","code":"charge_disputed"}}"#
            ),
            RefundPostError::DisputedCharge
        ));
        for body in [
            &br#"{"error":{"type":"invalid_request_error","code":"charge_already_refunded"}}"#[..],
            &br#"{"error":{"type":"api_error","code":"charge_disputed"}}"#[..],
            &br#"{"error":{"message":"charge_disputed"}}"#[..],
            &b""[..],
        ] {
            assert!(matches!(
                refund_rejection(body),
                RefundPostError::Other(Error::Unavailable)
            ));
        }
    }
}
