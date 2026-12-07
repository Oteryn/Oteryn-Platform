use super::{HttpError, VerifiedAgent};
use axum::{
    Router,
    body::{Bytes, HttpBody},
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use oteryn_internal_api::guard::{self, IdentityMap, RoutePolicy};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor, value::MapAccessDeserializer},
};
use std::{
    fmt,
    future::poll_fn,
    io::{BufReader, Read},
    marker::PhantomData,
    sync::Arc,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use uuid::Uuid;

#[derive(Clone)]
struct Admission {
    policy: RoutePolicy,
    slots: Arc<Semaphore>,
}

pub(super) fn route<S: Clone + Send + Sync + 'static>(
    router: Router<S>,
    identities: Arc<IdentityMap>,
    policy: RoutePolicy,
    slots: Arc<Semaphore>,
) -> Router<S> {
    guard::protect_peer(
        router.route_layer(middleware::from_fn_with_state(
            Admission {
                policy: policy.clone(),
                slots,
            },
            receive,
        )),
        identities,
        policy,
    )
}

struct Permits {
    _connection: OwnedSemaphorePermit,
    _global: OwnedSemaphorePermit,
}

impl Admission {
    fn admit(&self, request: &Request) -> Result<Arc<Permits>, HttpError> {
        guard::transport(request.headers(), &self.policy).map_err(|status| {
            if status == StatusCode::PAYLOAD_TOO_LARGE {
                HttpError::limit()
            } else {
                HttpError::invalid()
            }
        })?;
        let peer = request
            .extensions()
            .get::<VerifiedAgent>()
            .ok_or_else(HttpError::forbidden)?;
        let busy = |_| HttpError(StatusCode::SERVICE_UNAVAILABLE, "ADM_INTERNAL");
        let connection = peer.stream_slot.clone().try_acquire_owned().map_err(busy)?;
        let global = self.slots.clone().try_acquire_owned().map_err(busy)?;
        Ok(Arc::new(Permits {
            _connection: connection,
            _global: global,
        }))
    }
}

async fn receive(State(admission): State<Admission>, request: Request, next: Next) -> Response {
    let permits = match admission.admit(&request) {
        Ok(permits) => permits,
        Err(error) => return error.into_response(),
    };
    let (mut parts, mut body) = request.into_parts();
    let (send, recv) = mpsc::channel(1);
    // The blocking decoder uses serde's reader API. The single-frame channel
    // backpressures the upload, and closing it on cancellation ends the reader.
    let worker_permits = permits.clone();
    let mut decode = tokio::task::spawn_blocking(move || {
        let _permits = worker_permits;
        serde_json::from_reader::<_, Object<Parsed>>(BufReader::new(BodyReader {
            recv,
            pending: Bytes::new(),
        }))
    });
    let mut remaining = admission.policy.max_body_bytes;
    loop {
        let frame = tokio::select! {
            frame = poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)) => frame,
            // Successful deserialization requires EOF, which is sent below.
            _ = &mut decode => return HttpError::invalid().into_response(),
        };
        let Some(frame) = frame else { break };

        let Ok(frame) = frame else {
            return HttpError::invalid().into_response();
        };
        if let Ok(bytes) = frame.into_data() {
            let Some(left) = remaining.checked_sub(bytes.len()) else {
                return HttpError::limit().into_response();
            };
            remaining = left;
            if send.send(bytes).await.is_err() {
                return HttpError::invalid().into_response();
            }
        }
    }
    drop(send);
    let Ok(Ok(Object(payload))) = decode.await else {
        return HttpError::invalid().into_response();
    };
    parts.extensions.insert(payload);
    let response = next
        .run(Request::from_parts(parts, axum::body::Body::empty()))
        .await;
    drop(permits);
    response
}

struct BodyReader {
    recv: mpsc::Receiver<Bytes>,
    pending: Bytes,
}

impl Read for BodyReader {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while self.pending.is_empty() {
            let Some(bytes) = self.recv.blocking_recv() else {
                return Ok(0);
            };
            self.pending = bytes;
        }
        let len = output.len().min(self.pending.len());
        output[..len].copy_from_slice(&self.pending.split_to(len));
        Ok(len)
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Parsed {
    pub(super) agent_id: String,
    pub(super) owner_epoch: i64,
    pub(super) request_id: Uuid,
    pub(super) chunks: Chunks,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Chunk {
    pub(super) index: u8,
    pub(super) data: String,
}

#[derive(Clone)]
pub(super) struct Chunks {
    pub(super) items: Vec<Chunk>,
    pub(super) overflow: bool,
}

impl<'de> Deserialize<'de> for Chunks {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ChunkList;
        impl<'de> Visitor<'de> for ChunkList {
            type Value = Chunks;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an array of stream chunks")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Chunks, A::Error> {
                let mut items = Vec::new();
                while items.len() < 64 {
                    let Some(Object(chunk)) = seq.next_element()? else {
                        return Ok(Chunks {
                            items,
                            overflow: false,
                        });
                    };
                    items.push(chunk);
                }
                let mut overflow = false;
                while seq.next_element::<de::IgnoredAny>()?.is_some() {
                    overflow = true;
                }
                Ok(Chunks { items, overflow })
            }
        }

        d.deserialize_seq(ChunkList)
    }
}

// Derived struct deserialization also accepts positional arrays. ADM stream
// envelopes and chunk entries have always required objects with unique keys.
struct Object<T>(T);
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a stream object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Object<T>, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }

        d.deserialize_map(ObjectVisitor(PhantomData))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{HeaderValue, Method, Uri, header},
        routing::post,
    };
    use guard::{Binding, Identity, JsonRule, VerifiedClient};
    use tower::ServiceExt;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const VALID: &str = r#"{"agent_id":"agent","owner_epoch":1,"request_id":"019a0000-0000-7000-8000-000000000001","chunks":[{"index":0,"data":"AQ"}]}"#;

    fn policy() -> RoutePolicy {
        RoutePolicy {
            enabled: true,
            group: "agent".into(),
            max_body_bytes: 256,
            max_json_depth: 32,
            json: JsonRule::Object,
        }
    }

    fn agent() -> VerifiedAgent {
        VerifiedAgent {
            id: "agent".into(),
            stream_slot: Arc::new(Semaphore::new(1)),
        }
    }

    fn identity() -> Identity {
        Identity::spki_sha256([1; 32])
    }

    fn request(peer: VerifiedAgent, body: &'static str) -> Request {
        let mut request = Request::new(Body::from(body));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = Uri::from_static("/stream");
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        request.extensions_mut().insert(peer);
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(identity()));
        request
    }

    fn app(slots: Arc<Semaphore>) -> Result<Router, guard::ConfigError> {
        let identities = IdentityMap::new(vec![Binding {
            identity: identity(),
            group: "agent".into(),
        }])?;
        Ok(route(
            Router::new().route(
                "/stream",
                post(|mut request: Request| async move {
                    let Some(parsed) = request.extensions_mut().remove::<Parsed>() else {
                        return StatusCode::INTERNAL_SERVER_ERROR;
                    };
                    assert_eq!(parsed.agent_id, "agent");
                    assert_eq!(parsed.chunks.items[0].data, "AQ");
                    assert!(request.body().is_end_stream());
                    StatusCode::OK
                }),
            ),
            Arc::new(identities),
            policy(),
            slots,
        ))
    }

    #[test]
    fn stream_body_parses_across_frames() -> TestResult {
        let (send, recv) = mpsc::channel(2);
        let (first, last) = VALID.split_at(VALID.len() - 5);
        send.try_send(Bytes::from_static(first.as_bytes()))?;
        send.try_send(Bytes::from_static(last.as_bytes()))?;
        drop(send);
        let reader = BodyReader {
            recv,
            pending: Bytes::new(),
        };
        let Object(parsed) = serde_json::from_reader::<_, Object<Parsed>>(reader)?;
        assert_eq!(parsed.chunks.items[0].data, "AQ");
        Ok(())
    }

    #[tokio::test]
    async fn stream_body_accepts_valid_payload() -> TestResult {
        let response = app(Arc::new(Semaphore::new(2)))?
            .oneshot(request(agent(), VALID))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        Ok(())
    }

    #[tokio::test]
    async fn stream_body_refuses_connection_and_global_saturation() -> TestResult {
        let admission = Admission {
            policy: policy(),
            slots: Arc::new(Semaphore::new(2)),
        };
        let router = app(admission.slots.clone())?;
        let peer = agent();
        let first = admission
            .admit(&request(peer.clone(), VALID))
            .map_err(|error| format!("{error:?}"))?;
        let refused = router.clone().oneshot(request(peer.clone(), VALID)).await?;
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        let second = admission
            .admit(&request(agent(), VALID))
            .map_err(|error| format!("{error:?}"))?;
        let other = agent();
        let refused = router
            .clone()
            .oneshot(request(other.clone(), VALID))
            .await?;
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        drop((first, second));
        let accepted = router.oneshot(request(other, VALID)).await?;
        assert_eq!(accepted.status(), StatusCode::OK);
        Ok(())
    }

    #[tokio::test]
    async fn stream_body_checks_length_before_admission_and_caps_actual_bytes() -> TestResult {
        let mut oversized = request(agent(), VALID);
        oversized
            .headers_mut()
            .insert(header::CONTENT_LENGTH, "257".parse()?);
        let refused = app(Arc::new(Semaphore::new(0)))?.oneshot(oversized).await?;
        assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let mut oversized = request(agent(), VALID);
        *oversized.body_mut() = Body::from(format!("{VALID:257}"));
        let refused = app(Arc::new(Semaphore::new(2)))?.oneshot(oversized).await?;
        assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);
        Ok(())
    }

    #[tokio::test]
    async fn stream_body_rejects_bad_input() -> TestResult {
        let router = app(Arc::new(Semaphore::new(2)))?;
        for body in [
            r#"{}"#,
            r#"["agent",1,"019a0000-0000-7000-8000-000000000001",[]]"#,
            r#"{"agent_id":"agent","agent_id":"agent","owner_epoch":1,"request_id":"019a0000-0000-7000-8000-000000000001","chunks":[]}"#,
            r#"{"agent_id":"agent","owner_epoch":1,"request_id":"019a0000-0000-7000-8000-000000000001","chunks":[[0,"AQ"]]}"#,
        ] {
            let response = router.clone().oneshot(request(agent(), body)).await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        }
        Ok(())
    }
}
