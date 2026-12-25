//! Stateless, opt-in native login gateway. No database or signing configuration is loaded.
pub mod config;
pub mod errors;
pub mod issuer;
pub mod limiter;
pub mod recover;
pub mod v3;
pub mod wire;

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use errors::{Code, Refusal};
use issuer::IssuerClient;
use limiter::WindowLimiter;
use recover::{RecoverCode, RecoverRefusal};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Debug)]
struct StateData {
    trusted_proxies: Vec<IpAddr>,
    issuer: IssuerClient,
    enabled: bool,
    protocol3: bool,
    version: String,
    start: Instant,
    sources: Mutex<WindowLimiter>,
    attempts: Mutex<AttemptLimits>,
    recovery: RecoveryLimits,
}
/// §19.9: `/v1/recover` per source and per (`attempt_ref`, handle hash),
/// `/v1/recover/revoke` per source; separate from the login budgets.
#[derive(Debug)]
struct RecoveryLimits {
    sources: Mutex<WindowLimiter>,
    attempts: Mutex<AttemptLimits>,
    revoke_sources: Mutex<WindowLimiter>,
}
impl Default for RecoveryLimits {
    fn default() -> Self {
        Self {
            sources: Mutex::new(WindowLimiter::new(30, Duration::from_secs(60), 100_000)),
            attempts: Mutex::new(attempt_limiter()),
            revoke_sources: Mutex::new(WindowLimiter::new(30, Duration::from_secs(60), 100_000)),
        }
    }
}
/// Public surface switches. Protocol 3 (contract §19.1) is a separate
/// default-off switch that applies only while native login is enabled.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub enabled: bool,
    pub protocol3: bool,
    pub version: String,
}
/// Constructs the same public HTTP surface as the Go gateway, with native login off unless enabled.
pub fn router(issuer: IssuerClient, enabled: bool, version: String) -> Router {
    router_with(
        issuer,
        Options {
            enabled,
            protocol3: false,
            version,
        },
    )
}
/// `router` with the §19 switches.
pub fn router_with(issuer: IssuerClient, options: Options) -> Router {
    router_with_proxies(issuer, options, Vec::new())
}
/// Only these exact socket peers may supply the single Caddy-overwritten address.
pub fn router_with_proxies(
    issuer: IssuerClient,
    options: Options,
    trusted_proxies: Vec<IpAddr>,
) -> Router {
    let state = Arc::new(StateData {
        trusted_proxies,
        issuer,
        enabled: options.enabled,
        protocol3: options.enabled && options.protocol3,
        version: options.version,
        start: Instant::now(),
        sources: Mutex::new(WindowLimiter::new(30, Duration::from_secs(60), 100_000)),
        attempts: Mutex::new(attempt_limiter()),
        recovery: RecoveryLimits::default(),
    });
    Router::new()
        .route("/v1/login", post(login))
        .route("/v1/recover", post(recover_route))
        .route("/v1/recover/revoke", post(revoke_route))
        .route_layer(middleware::from_fn(request_deadline))
        .route(
            "/health",
            get(|| async { json(200, &serde_json::json!({"status":"ok"})) }),
        )
        .route("/ready", get(ready))
        .route("/version", get(version_info))
        .layer(middleware::from_fn(request_log))
        .with_state(state)
}
pub const BODY_DEADLINE: Duration = Duration::from_secs(5);
// Allow the complete body budget plus the issuer's maximum 8 s exchange so its
// existing typed refusals still win for completed requests.
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(14);
pub const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(6);

async fn request_deadline(req: Request, next: Next) -> Response {
    match tokio::time::timeout(REQUEST_DEADLINE, next.run(req)).await {
        Ok(response) => response,
        Err(_) => request_timeout(),
    }
}
fn request_timeout() -> Response {
    close_after_timeout(StatusCode::REQUEST_TIMEOUT.into_response())
}
fn close_after_timeout(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert("connection", HeaderValue::from_static("close"));
    no_store(&mut response);
    response
}
/// Bound header reads, then drain or abort tracked connections on shutdown.
pub async fn serve_until(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    serve_with_accept(async move || listener.accept().await, app, shutdown).await
}

async fn accept_with_retry<T>(
    accept: &mut impl AsyncFnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mut delay = Duration::from_millis(25);
    for _ in 0..7 {
        match accept().await {
            Ok(connection) => return Ok(connection),
            Err(error) => {
                tracing::warn!(%error, "gateway accept failed, retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
        }
    }
    accept().await
}

async fn serve_with_accept(
    mut accept: impl AsyncFnMut() -> std::io::Result<(tokio::net::TcpStream, SocketAddr)>,
    app: Router,
    shutdown: impl std::future::Future<Output = ()>,
) -> std::io::Result<()> {
    let (drain, draining) = tokio::sync::watch::channel(false);
    let mut connections = tokio::task::JoinSet::new();
    tokio::pin!(shutdown);
    'serving: loop {
        let pending = accept_with_retry(&mut accept);
        tokio::pin!(pending);
        let (stream, peer) = loop {
            tokio::select! {
                () = &mut shutdown => break 'serving,
                accepted = &mut pending => break accepted?,
                _ = connections.join_next(), if !connections.is_empty() => {}
            }
        };
        let app = app.clone().layer(axum::Extension(ConnectInfo(peer)));
        let mut draining = draining.clone();
        connections.spawn(async move {
            let service = hyper_util::service::TowerToHyperService::new(app);
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(BODY_DEADLINE);
            let connection =
                builder.serve_connection(hyper_util::rt::TokioIo::new(stream), service);
            tokio::pin!(connection);
            tokio::select! {
                _ = &mut connection => {},
                _ = draining.changed() => {
                    connection.as_mut().graceful_shutdown();
                    let _ = connection.await;
                }
            }
        });
    }
    drop(accept);
    let _ = drain.send(true);
    if tokio::time::timeout(SHUTDOWN_DEADLINE, async {
        while connections.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }
    Ok(())
}

async fn ready(State(s): State<Arc<StateData>>) -> Response {
    // Disabled gateways retain the existing uncredentialed liveness contract.
    let available = if s.enabled {
        s.issuer.release_ready(s.protocol3).await
    } else {
        s.issuer.ready().await
    };
    if available {
        json(200, &serde_json::json!({"status":"ready"}))
    } else {
        json(503, &serde_json::json!({"status":"not_ready"}))
    }
}
async fn version_info(State(s): State<Arc<StateData>>) -> Response {
    json(
        200,
        &serde_json::json!({"service":"oteryn-game-gateway", "version":s.version}),
    )
}

/// Rate-limit identity: the socket peer unless it is an explicitly trusted proxy
/// (the gateway list or the shared `TRUSTED_PROXIES`). A trusted proxy (Caddy
/// overwrites the header) may name exactly one client address; a chain keeps the
/// peer budget, and malformed forwarding is refused rather than guessed.
fn source_of(req: &Request, trusted: &[IpAddr]) -> Result<String, ()> {
    let Some(peer) = req.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return Ok(String::new());
    };
    let peer = peer.0.ip();
    let shared =
        oteryn_internal_api::proxy::TrustedProxies::configured_forwarded().map_err(|_| ())?;
    if !trusted.contains(&peer) && !shared.trusts_forwarded_peer(peer) {
        return Ok(peer.to_string());
    }
    let mut chain = Vec::new();
    for value in req.headers().get_all("x-forwarded-for") {
        let value = value.to_str().map_err(|_| ())?;
        if value.len() > 4096 {
            return Err(());
        }
        for ip in value.split(',') {
            if chain.len() >= 32 {
                return Err(());
            }
            chain.push(ip.trim().parse::<IpAddr>().map_err(|_| ())?);
        }
    }
    match chain.as_slice() {
        [client] => Ok(client.to_string()),
        _ => Ok(peer.to_string()),
    }
}
fn json_content_type(headers: &axum::http::HeaderMap) -> bool {
    let mut types = headers.get_all("content-type").iter();
    types.next().and_then(|v| v.to_str().ok()).is_some_and(|v| {
        v.split(';')
            .next()
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
    }) && types.next().is_none()
}
async fn login(State(s): State<Arc<StateData>>, req: Request) -> Response {
    let Ok(source) = source_of(&req, &s.trusted_proxies) else {
        let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
        no_store(&mut response);
        return response;
    };
    let query = req.uri().query().is_some_and(|q| !q.is_empty());
    let json = json_content_type(req.headers());
    let mut response = if query {
        invalid()
    } else {
        let body =
            match tokio::time::timeout(BODY_DEADLINE, to_bytes(req.into_body(), 16 * 1024)).await {
                Ok(body) => body,
                Err(_) if s.enabled => {
                    // The partial body cannot establish a version or attempt reference.
                    return close_after_timeout(refuse(Code::Unavailable.into(), None));
                }
                Err(_) => return request_timeout(),
            };
        match body {
            Ok(b) if s.enabled => match wire::login_version(&b) {
                Some(2) if json => native(&s, &source, &b).await,
                Some(2) => refuse(
                    Code::RequestMalformed.into(),
                    wire::attempt_echo(&b).as_deref(),
                ),
                Some(3) if s.protocol3 && json => native3(&s, &source, &b).await,
                Some(3) if s.protocol3 => refuse3(
                    &Code::RequestMalformed.into(),
                    wire::attempt_echo(&b).as_deref(),
                ),
                None | Some(1) => invalid(),
                Some(_) => refuse(
                    Code::UnsupportedVersion.into(),
                    wire::attempt_echo(&b).as_deref(),
                ),
            },
            _ => invalid(),
        }
    };
    no_store(&mut response);
    response
}
fn no_store(response: &mut Response) {
    for (k, v) in [
        (
            "cache-control",
            "no-store, no-cache, must-revalidate, private",
        ),
        ("pragma", "no-cache"),
        ("expires", "0"),
    ] {
        response
            .headers_mut()
            .insert(k, HeaderValue::from_static(v));
    }
}
/// The recovery routes exist only while native login is on; with protocol 3
/// off every request is `NATIVE_LOGIN_UNSUPPORTED_VERSION` in the protocol 2
/// body (§19.1). Bodies are read up to the login bound and then held to the
/// §19.9 request limit by the parser.
async fn recovery_front(
    s: &StateData,
    req: Request,
    sources: &Mutex<WindowLimiter>,
    echo_of: fn(&[u8]) -> Option<String>,
    now: Duration,
) -> Result<Vec<u8>, Box<Response>> {
    if !s.enabled {
        return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
    }
    let Ok(source) = source_of(&req, &s.trusted_proxies) else {
        return Err(Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response()));
    };
    let source_budget = if s.protocol3 {
        allow(sources, source.as_bytes(), now).map_err(recover_limit)
    } else {
        Ok(())
    };
    // Keep the bounded body read so a rate-limit refusal can echo the attempt.
    let query = req.uri().query().is_some_and(|q| !q.is_empty());
    let malformed_media_type = !json_content_type(req.headers());
    let body = tokio::time::timeout(BODY_DEADLINE, to_bytes(req.into_body(), 16 * 1024))
        .await
        .map_err(|_| match source_budget {
            Err(refused) => close_after_timeout(refuse_recovery(refused, None)),
            _ => request_timeout(),
        })?
        .map(|b| b.to_vec())
        .unwrap_or_default();
    let echo = echo_of(&body);
    if !s.protocol3 {
        return Err(Box::new(refuse(
            Code::UnsupportedVersion.into(),
            echo.as_deref(),
        )));
    }
    if let Err(refused) = source_budget {
        return Err(Box::new(refuse_recovery(refused, echo.as_deref())));
    }
    if query || malformed_media_type {
        return Err(Box::new(refuse_recovery(
            RecoverCode::Malformed.into(),
            echo.as_deref(),
        )));
    }
    Ok(body)
}
async fn recover_route(State(s): State<Arc<StateData>>, req: Request) -> Response {
    let mut response = match recovery_front(
        &s,
        req,
        &s.recovery.sources,
        wire::attempt_echo,
        s.start.elapsed(),
    )
    .await
    {
        Ok(body) => recovery_at(&s, &body, s.start.elapsed()).await,
        Err(refused) => *refused,
    };
    no_store(&mut response);
    response
}
async fn recovery_at(s: &StateData, body: &[u8], now: Duration) -> Response {
    let echo = wire::attempt_echo(body);
    let result = match prepare_recovery(s, body, now) {
        Ok((request, mut reservation)) => {
            let result = s.issuer.recover(&request).await;
            if let Ok(mut limits) = s.recovery.attempts.lock() {
                let outcome = match result.as_ref().err().map(|r| r.code) {
                    Some(RecoverCode::RateLimited | RecoverCode::Unavailable) => {
                        AttemptOutcome::Transient
                    }
                    Some(RecoverCode::AuthenticationRequired) => AttemptOutcome::Rejected,
                    _ => AttemptOutcome::Counted,
                };
                limits.finish(&mut reservation, outcome);
            }
            result
        }
        Err(refused) => Err(refused),
    };
    match result {
        Ok(success) => {
            tracing::info!(
                attempt_ref = success.attempt_ref,
                code = "OK",
                protocol_version = 3,
                "native_recovery_result"
            );
            json(200, &success)
        }
        Err(refused) => refuse_recovery(refused, echo.as_deref()),
    }
}
/// After the source budget is charged, parse and reserve the
/// (`attempt_ref`, handle hash) budget. Only the handle's hash is kept.
fn prepare_recovery(
    s: &StateData,
    body: &[u8],
    now: Duration,
) -> Result<(recover::RecoverRequest, Reservation), RecoverRefusal> {
    let request = recover::parse_request(body)?;
    let key = attempt_key(
        &request.attempt_ref,
        &Sha256::digest(request.recovery_handle.as_bytes()),
    );
    let reservation = reserve(&s.recovery.attempts, key, now).map_err(recover_limit)?;
    Ok((request, reservation))
}
fn recover_limit(r: Refusal) -> RecoverRefusal {
    RecoverRefusal {
        code: r.code.into(),
        retry_after: r.retry_after,
    }
}
async fn revoke_route(State(s): State<Arc<StateData>>, req: Request) -> Response {
    let mut response = match recovery_front(
        &s,
        req,
        &s.recovery.revoke_sources,
        |_| None,
        s.start.elapsed(),
    )
    .await
    {
        Ok(body) => revocation(&s, &body).await,
        Err(refused) => *refused,
    };
    no_store(&mut response);
    response
}
async fn revocation(s: &StateData, body: &[u8]) -> Response {
    let result = match recover::parse_revoke(body) {
        Ok(request) => s.issuer.revoke(&request).await,
        Err(code) => Err(code.into()),
    };
    match result {
        Ok(()) => {
            tracing::info!(code = "OK", "native_recovery_revoke_result");
            json(200, &recover::REVOKED)
        }
        Err(refused) => refuse_recovery(refused, None),
    }
}
/// §19.10: only the attempt and the code are logged, never the handle, its
/// hash or the grant.
fn refuse_recovery(r: RecoverRefusal, echo: Option<&str>) -> Response {
    tracing::info!(
        attempt_ref = echo.unwrap_or(""),
        code = r.code.name(),
        protocol_version = 3,
        "native_recovery_result"
    );
    let mut response = json(r.code.status(), &recover::body(r.code, echo));
    let seconds = match r.code {
        RecoverCode::RateLimited => Some(r.retry_after.clamp(1, 30)),
        RecoverCode::AttemptPending => Some(r.retry_after.max(1)),
        _ => None,
    };
    if let Some(value) = seconds.and_then(|v| HeaderValue::from_str(&v.to_string()).ok()) {
        response.headers_mut().insert("retry-after", value);
    }
    response
}
fn invalid() -> Response {
    json(400, &serde_json::json!({"error":"invalid_request"}))
}
fn allow(l: &Mutex<WindowLimiter>, key: &[u8], now: Duration) -> Result<(), Refusal> {
    l.lock()
        .map_err(|_| Refusal::from(Code::Unavailable))?
        .allow(key, now)
        .map_err(|retry_after| Refusal {
            code: Code::RateLimited,
            retry_after,
        })
}
async fn native(s: &StateData, source: &str, body: &[u8]) -> Response {
    native_at(s, source, body, s.start.elapsed()).await
}
async fn native_at(s: &StateData, source: &str, body: &[u8], now: Duration) -> Response {
    let echo = wire::attempt_echo(body);
    let (request, mut reservation) = match prepare(s, source, body, now) {
        Ok(prepared) => prepared,
        Err(r) => return refuse(r, echo.as_deref()),
    };
    let result = s.issuer.admit(&request).await;
    finish(
        &s.attempts,
        &mut reservation,
        result.as_ref().err().map(|r| r.code),
    );
    match result {
        Ok(success) => {
            tracing::info!(
                attempt_ref = request.attempt_ref,
                code = "OK",
                "native_login_result"
            );
            json(200, &success)
        }
        Err(r) => refuse(r, echo.as_deref()),
    }
}
async fn native3(s: &StateData, source: &str, body: &[u8]) -> Response {
    native3_at(s, source, body, s.start.elapsed()).await
}
async fn native3_at(s: &StateData, source: &str, body: &[u8], now: Duration) -> Response {
    let echo = wire::attempt_echo(body);
    let result = match prepare_with(s, source, body, now, v3::parse_request) {
        Ok((request, mut reservation)) => {
            let result = s.issuer.admit3(&request).await;
            finish(
                &s.attempts,
                &mut reservation,
                result.as_ref().err().map(|r| r.refusal.code),
            );
            result.map(|ok| (request, ok))
        }
        Err(r) => Err(r.into()),
    };
    match result {
        Ok((request, success)) => {
            tracing::info!(
                attempt_ref = request.attempt_ref,
                code = "OK",
                protocol_version = 3,
                "native_login_result"
            );
            json(200, &success)
        }
        Err(refused) => refuse3(&refused, echo.as_deref()),
    }
}
fn refuse3(refused: &v3::Refusal3, echo: Option<&str>) -> Response {
    let r = refused.refusal;
    tracing::info!(
        attempt_ref = echo.unwrap_or(""),
        code = r.code.name(),
        protocol_version = 3,
        "native_login_result"
    );
    let mut response = json(r.code.status(), &v3::body(refused, echo));
    if r.code == Code::RateLimited
        && let Ok(value) = HeaderValue::from_str(&r.retry_after.clamp(1, 30).to_string())
    {
        response.headers_mut().insert("retry-after", value);
    }
    response
}
fn prepare(
    s: &StateData,
    source: &str,
    body: &[u8],
    now: Duration,
) -> Result<(wire::Request, Reservation), Refusal> {
    prepare_with(s, source, body, now, wire::parse_request)
}
fn prepare_with(
    s: &StateData,
    source: &str,
    body: &[u8],
    now: Duration,
    parse: fn(&[u8]) -> Result<wire::Request, Code>,
) -> Result<(wire::Request, Reservation), Refusal> {
    allow(&s.sources, source.as_bytes(), now)?;
    let request = parse(body).map_err(Refusal::from)?;
    let reservation = reserve(
        &s.attempts,
        attempt_key(&request.attempt_ref, request.game_login_ticket.as_bytes()),
        now,
    )?;
    Ok((request, reservation))
}

fn refuse(r: Refusal, echo: Option<&str>) -> Response {
    tracing::info!(
        attempt_ref = echo.unwrap_or(""),
        code = r.code.name(),
        "native_login_result"
    );
    let mut response = json(r.code.status(), &r.code.body(echo));
    if r.code == Code::RateLimited
        && let Ok(value) = HeaderValue::from_str(&r.retry_after.clamp(1, 30).to_string())
    {
        response.headers_mut().insert("retry-after", value);
    }
    response
}
fn json(status: u16, value: &impl Serialize) -> Response {
    match wire::encode(value) {
        Ok(b) => {
            // Public protocol 2 values are ASCII identifiers; version is operator supplied.
            // Match the outer Go encoder's HTML escaping for that diagnostic string.
            let mut b = String::from_utf8_lossy(&b)
                .replace('&', "\\u0026")
                .replace('<', "\\u003c")
                .replace('>', "\\u003e")
                .into_bytes();
            b.push(b'\n');
            (
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                [("content-type", "application/json")],
                Body::from(b),
            )
                .into_response()
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "").into_response(),
    }
}
async fn request_log(req: Request, next: Next) -> Response {
    let candidate = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let id = if !candidate.is_empty()
        && candidate.len() <= 64
        && candidate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        candidate.to_owned()
    } else {
        uuid::Uuid::new_v4().simple().to_string()
    };
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let start = Instant::now();
    let mut response = next.run(req).await;
    if let Ok(value) = HeaderValue::from_str(&id) {
        response.headers_mut().insert("x-request-id", value);
    }
    tracing::info!(request_id = id, %method, %path, status = response.status().as_u16(), duration_ms = start.elapsed().as_millis(), "http_request");
    response
}

#[cfg(test)]
mod golden;

// Recovery handles have a maximum lifetime of 12 hours (§19.3 U20).
// Starting retention at first use conservatively covers the remaining lifetime;
// login tickets expire sooner. Never evict a live total budget for capacity.
#[derive(Debug)]
struct PendingAttempt {
    start: Duration,
    count: usize,
    in_flight: usize,
}
// A successful admission owns one completion. Taking the key makes finishing
// the same reservation again a no-op, even after the window was promoted.
struct Reservation {
    key: Option<Vec<u8>>,
    now: Duration,
}

enum AttemptOutcome {
    Counted,
    Rejected,
    Transient,
}

#[derive(Debug)]
struct AttemptLimits {
    confirmed: WindowLimiter,
    // Reusable charges in live confirmed windows after a transient issuer refusal.
    refunds: std::collections::HashMap<Vec<u8>, usize>,
    unverified: std::collections::HashMap<Vec<u8>, PendingAttempt>,
    reservation_window: Duration,
}
impl AttemptLimits {
    fn reserve(&mut self, key: Vec<u8>, now: Duration) -> Result<Reservation, u64> {
        self.allow(&key, now)?;
        Ok(Reservation {
            key: Some(key),
            now,
        })
    }

    fn allow(&mut self, key: &[u8], now: Duration) -> Result<(), u64> {
        if self.confirmed.contains(key, now) {
            if let Some(credit) = self.refunds.get_mut(key) {
                *credit -= 1;
                if *credit == 0 {
                    self.refunds.remove(key);
                }
                return Ok(());
            }
            return self.confirmed.allow(key, now);
        }
        self.refunds.remove(key);
        if let Some(pending) = self.unverified.get_mut(key)
            && now.saturating_sub(pending.start) < self.reservation_window
        {
            if pending.count >= 6 {
                return Err(self
                    .reservation_window
                    .saturating_sub(now.saturating_sub(pending.start))
                    .as_secs()
                    .max(1));
            }
            pending.count += 1;
            pending.in_flight += 1;
            return Ok(());
        }
        // Source admission happens first. In-flight reservations retain a lifetime
        // budget even if a caller is cancelled before finish. Include both tables in
        // the memory bound so promotion always has a reserved slot.
        if self.confirmed.len() + self.unverified.len() >= 100_000 {
            self.confirmed.prune(now);
            self.refunds
                .retain(|key, _| self.confirmed.contains(key, now));
            self.unverified
                .retain(|_, pending| now.saturating_sub(pending.start) < self.reservation_window);
            if self.confirmed.len() + self.unverified.len() >= 100_000 {
                return Err(60);
            }
        }
        self.unverified.insert(
            key.to_vec(),
            PendingAttempt {
                start: now,
                count: 1,
                in_flight: 1,
            },
        );
        Ok(())
    }
    fn refund(&mut self, key: &[u8], now: Duration) {
        if self.confirmed.contains(key, now) {
            // The request's timestamp predates this window if the window will
            // still be live a full reservation lifetime after dispatch.
            if self
                .confirmed
                .contains(key, now.saturating_add(self.reservation_window))
            {
                return;
            }
            *self.refunds.entry(key.to_vec()).or_default() += 1;
        } else if let Some(pending) = self.unverified.get_mut(key)
            && now >= pending.start
        {
            pending.count -= 1;
            pending.in_flight -= 1;
            if pending.in_flight == 0 {
                self.unverified.remove(key);
            }
        }
    }
    fn finish(&mut self, reservation: &mut Reservation, outcome: AttemptOutcome) {
        let Some(key) = reservation.key.take() else {
            return;
        };
        let key = key.as_slice();
        let now = reservation.now;
        if matches!(outcome, AttemptOutcome::Transient) {
            self.refund(key, now);
            return;
        }
        if self
            .unverified
            .get(key)
            .is_some_and(|pending| now < pending.start)
        {
            return;
        }
        if matches!(outcome, AttemptOutcome::Counted) {
            if let Some(pending) = self.unverified.remove(key)
                && !self.confirmed.contains(key, now)
            {
                // Count all concurrent reservations conservatively. A rejected
                // exchange cannot erase another exchange's pending reservation.
                self.refunds.remove(key);
                self.confirmed.insert(key, pending.start, pending.count);
            }
        } else if let Some(pending) = self.unverified.get_mut(key) {
            pending.in_flight = pending.in_flight.saturating_sub(1);
            if pending.in_flight == 0 {
                self.unverified.remove(key);
            }
        }
    }
}
fn attempt_limiter() -> AttemptLimits {
    AttemptLimits {
        refunds: Default::default(),
        confirmed: WindowLimiter::new(6, Duration::from_secs(12 * 60 * 60), 100_000),
        unverified: std::collections::HashMap::new(),
        reservation_window: Duration::from_secs(12 * 60 * 60),
    }
}
fn attempt_key(attempt: &str, credential: &[u8]) -> Vec<u8> {
    let mut digest = Sha256::new();
    digest.update(attempt.as_bytes());
    digest.update([0]);
    digest.update(credential);
    digest.finalize().to_vec()
}
fn reserve(l: &Mutex<AttemptLimits>, key: Vec<u8>, now: Duration) -> Result<Reservation, Refusal> {
    l.lock()
        .map_err(|_| Refusal::from(Code::Unavailable))?
        .reserve(key, now)
        .map_err(|retry_after| Refusal {
            code: Code::RateLimited,
            retry_after,
        })
}
fn finish(l: &Mutex<AttemptLimits>, reservation: &mut Reservation, code: Option<Code>) {
    if let Ok(mut limits) = l.lock() {
        let outcome = match code {
            Some(Code::RateLimited | Code::Unavailable) => AttemptOutcome::Transient,
            Some(Code::AuthenticationRequired) => AttemptOutcome::Rejected,
            _ => AttemptOutcome::Counted,
        };
        limits.finish(reservation, outcome);
    }
}

#[cfg(test)]
mod attempt_budget_tests {
    use super::*;

    #[test]
    fn refund_cannot_credit_the_same_reservation_twice() -> Result<(), &'static str> {
        let mut limits = attempt_limiter();
        let key = b"credential";
        let mut counted = admit(&mut limits, key, Duration::ZERO)?;
        limits.finish(&mut counted, AttemptOutcome::Counted);
        let mut transient = admit(&mut limits, key, Duration::ZERO)?;
        limits.finish(&mut transient, AttemptOutcome::Transient);
        limits.finish(&mut transient, AttemptOutcome::Transient);
        for _ in 0..5 {
            assert!(limits.allow(key, Duration::ZERO).is_ok());
        }
        assert!(
            limits.allow(key, Duration::ZERO).is_err(),
            "duplicate completion credited an extra attempt"
        );
        Ok(())
    }

    #[test]
    fn refund_cannot_credit_a_non_counted_attempt() -> Result<(), &'static str> {
        let mut limits = attempt_limiter();
        let key = b"credential";
        let mut rejected = admit(&mut limits, key, Duration::ZERO)?;
        limits.finish(&mut rejected, AttemptOutcome::Rejected);
        let mut counted = admit(&mut limits, key, Duration::ZERO)?;
        limits.finish(&mut counted, AttemptOutcome::Counted);
        limits.finish(&mut rejected, AttemptOutcome::Transient);
        for _ in 0..5 {
            assert!(limits.allow(key, Duration::ZERO).is_ok());
        }
        assert!(
            limits.allow(key, Duration::ZERO).is_err(),
            "non-counted attempt credited a confirmed window"
        );
        Ok(())
    }

    fn admit(
        limits: &mut AttemptLimits,
        key: &[u8],
        now: Duration,
    ) -> Result<Reservation, &'static str> {
        limits
            .reserve(key.to_vec(), now)
            .map_err(|_| "attempt refused")
    }

    #[test]
    fn transient_issuer_errors_release_attempt_budget() -> Result<(), &'static str> {
        for code in [Code::RateLimited, Code::Unavailable] {
            let limiter = Mutex::new(attempt_limiter());
            let key = b"credential";
            let mut request =
                reserve(&limiter, key.to_vec(), Duration::ZERO).map_err(|_| "attempt refused")?;
            finish(&limiter, &mut request, Some(code));
            assert!(
                limiter
                    .lock()
                    .is_ok_and(|l| l.confirmed.is_empty() && l.unverified.is_empty()),
                "transient refusal retained a slot"
            );
            // A successful overlapping exchange can promote the pending reservation.
            let mut counted =
                reserve(&limiter, key.to_vec(), Duration::ZERO).map_err(|_| "attempt refused")?;
            let mut transient =
                reserve(&limiter, key.to_vec(), Duration::ZERO).map_err(|_| "attempt refused")?;
            finish(&limiter, &mut counted, None);
            finish(&limiter, &mut transient, Some(code));
            for _ in 0..5 {
                assert!(reserve(&limiter, key.to_vec(), Duration::ZERO).is_ok());
            }
            assert!(reserve(&limiter, key.to_vec(), Duration::ZERO).is_err());
        }
        Ok(())
    }

    #[test]
    fn login_total_budget_survives_old_window() -> Result<(), &'static str> {
        check_total_budget(attempt_limiter())
    }

    #[test]
    fn recovery_total_budget_survives_old_window() -> Result<(), Box<dyn std::error::Error>> {
        check_total_budget(
            RecoveryLimits::default()
                .attempts
                .into_inner()
                .map_err(|_| "poisoned limiter")?,
        )?;
        Ok(())
    }

    #[test]
    fn recovery_refuses_after_120_seconds_before_issuer_dispatch()
    -> Result<(), Box<dyn std::error::Error>> {
        let state = StateData {
            trusted_proxies: Vec::new(),
            issuer: IssuerClient::new(
                "http://127.0.0.1:1",
                "synthetic".into(),
                Duration::from_secs(1),
                Duration::from_secs(1),
            )?,
            enabled: true,
            protocol3: true,
            version: "test".into(),
            start: Instant::now(),
            sources: Mutex::new(WindowLimiter::new(30, Duration::from_secs(60), 100_000)),
            attempts: Mutex::new(attempt_limiter()),
            recovery: RecoveryLimits::default(),
        };
        let body = include_bytes!(
            "../../../../docs/contracts/fixtures/native-gateway-protocol3-v1/recover-request.json"
        );
        let mut issuer_dispatches = 0;
        let mut reservation = None;
        for _ in 0..6 {
            if let Ok((_, admitted)) = prepare_recovery(&state, body, Duration::ZERO) {
                issuer_dispatches += 1;
                reservation = Some(admitted);
            }
        }
        state
            .recovery
            .attempts
            .lock()
            .map_err(|_| "poisoned")?
            .finish(
                &mut reservation.ok_or("recovery admission")?,
                AttemptOutcome::Counted,
            );
        let result = prepare_recovery(&state, body, Duration::from_secs(121));
        assert!(result.is_err());
        let refusal = result.err().ok_or("exhausted total budget")?;
        assert_eq!(
            refuse_recovery(refusal, None).status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(issuer_dispatches, 6);
        Ok(())
    }

    #[test]
    fn reconciliation_totals_refuse_before_login_and_recovery_dispatch()
    -> Result<(), Box<dyn std::error::Error>> {
        let state = StateData {
            trusted_proxies: Vec::new(),
            issuer: IssuerClient::new(
                "http://127.0.0.1:1",
                "synthetic".into(),
                Duration::from_secs(1),
                Duration::from_secs(1),
            )?,
            enabled: true,
            protocol3: true,
            version: "test".into(),
            start: Instant::now(),
            sources: Mutex::new(WindowLimiter::new(30, Duration::from_secs(60), 100_000)),
            attempts: Mutex::new(attempt_limiter()),
            recovery: RecoveryLimits::default(),
        };
        let login = include_bytes!("../tests/fixtures/game_client_native_login/request.json");
        let recovery = include_bytes!(
            "../../../../docs/contracts/fixtures/native-gateway-protocol3-v1/recover-request.json"
        );
        let mut dispatches = [0, 0];
        for _ in 0..6 {
            let (_, mut reservation) =
                prepare(&state, "client", login, Duration::ZERO).map_err(|_| "login admission")?;
            dispatches[0] += 1;
            finish(
                &state.attempts,
                &mut reservation,
                Some(Code::ReconciliationRequired),
            );
            let (_, mut reservation) = prepare_recovery(&state, recovery, Duration::ZERO)
                .map_err(|_| "recovery admission")?;
            dispatches[1] += 1;
            state
                .recovery
                .attempts
                .lock()
                .map_err(|_| "poisoned")?
                .finish(&mut reservation, AttemptOutcome::Counted);
        }
        let login = prepare(&state, "client", login, Duration::from_secs(61))
            .err()
            .ok_or("seventh dispatched")?;
        assert_eq!(login.code, Code::RateLimited);
        let recovery = prepare_recovery(&state, recovery, Duration::from_secs(61))
            .err()
            .ok_or("seventh dispatched")?;
        assert_eq!(recovery.code, RecoverCode::RateLimited);
        assert_eq!(dispatches, [6, 6]);
        Ok(())
    }

    #[test]
    fn rejected_exchange_cannot_erase_concurrent_confirmation() -> Result<(), &'static str> {
        let mut limits = attempt_limiter();
        let mut rejected = admit(&mut limits, b"same-credential", Duration::ZERO)?;
        let mut counted = admit(&mut limits, b"same-credential", Duration::ZERO)?;
        limits.finish(&mut rejected, AttemptOutcome::Rejected);
        limits.finish(&mut counted, AttemptOutcome::Counted);
        for _ in 0..4 {
            assert!(
                limits
                    .allow(b"same-credential", Duration::from_secs(121))
                    .is_ok()
            );
        }
        assert!(
            limits
                .allow(b"same-credential", Duration::from_secs(121))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn uncertain_capacity_flood_never_evicts_a_live_budget() -> Result<(), &'static str> {
        let mut limits = attempt_limiter();
        for _ in 0..5 {
            assert!(limits.allow(b"confirmed", Duration::ZERO).is_ok());
        }
        let mut confirmed = admit(&mut limits, b"confirmed", Duration::ZERO)?;
        limits.finish(&mut confirmed, AttemptOutcome::Counted);
        for i in 0u64..99_999 {
            let now = Duration::from_secs(i / 150 * 60);
            let key = i.to_be_bytes();
            let mut uncertain = admit(&mut limits, &key, now)?;
            limits.finish(&mut uncertain, AttemptOutcome::Counted);
        }
        assert_eq!(limits.confirmed.len(), 100_000);
        assert!(
            limits
                .allow(b"confirmed", Duration::from_secs(40020))
                .is_err()
        );
        assert!(limits.allow(b"fresh", Duration::from_secs(40020)).is_err());
        assert!(limits.allow(b"fresh", Duration::from_secs(43200)).is_ok());
        Ok(())
    }

    #[test]
    fn uncertain_credentials_reserve_lifetime_capacity() -> Result<(), &'static str> {
        let mut limits = attempt_limiter();
        for _ in 0..6 {
            let mut uncertain = admit(&mut limits, b"uncertain", Duration::ZERO)?;
            limits.finish(&mut uncertain, AttemptOutcome::Counted);
        }
        for seconds in [61, 121, 3600, 43199] {
            assert!(
                limits
                    .allow(b"uncertain", Duration::from_secs(seconds))
                    .is_err()
            );
        }
        assert!(
            limits
                .allow(b"uncertain", Duration::from_secs(43200))
                .is_ok()
        );
        Ok(())
    }

    fn check_total_budget(mut limiter: AttemptLimits) -> Result<(), &'static str> {
        for _ in 0..5 {
            assert!(limiter.allow(b"attempt-and-handle", Duration::ZERO).is_ok());
        }
        let mut counted = admit(&mut limiter, b"attempt-and-handle", Duration::ZERO)?;
        limiter.finish(&mut counted, AttemptOutcome::Counted);
        for seconds in [121, 3600, 43199] {
            assert!(
                limiter
                    .allow(b"attempt-and-handle", Duration::from_secs(seconds))
                    .is_err()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod capacity_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[tokio::test]
    async fn rejected_credentials_cannot_exhaust_lifetime_capacity()
    -> Result<(), Box<dyn std::error::Error>> {
        let calls = Arc::new(AtomicUsize::new(0));
        let confirmed = Arc::new(AtomicBool::new(false));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let count = calls.clone();
        let authenticated = confirmed.clone();
        let app = Router::new().fallback(post(move |req: Request| {
            let count = count.clone();
            let authenticated = authenticated.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                let recovery = req.uri().path() == recover::RECOVER_PATH;
                let b = to_bytes(req.into_body(), 4096).await.map_err(|_| StatusCode::BAD_REQUEST)?;
                let v: serde_json::Value = serde_json::from_slice(&b).map_err(|_| StatusCode::BAD_REQUEST)?;
                let code = if authenticated.load(Ordering::SeqCst) {
                    if recovery { "NATIVE_RECOVERY_CHARACTER_CONFLICT" } else { "NATIVE_LOGIN_CHARACTER_CONFLICT" }
                } else { "NATIVE_LOGIN_AUTHENTICATION_REQUIRED" };
                Ok::<_, StatusCode>(json(if authenticated.load(Ordering::SeqCst) {409} else {401}, &serde_json::json!({
                    "protocol_version": v["protocol_version"],
                    "attempt_ref": v["attempt_ref"],
                    "error": { "code": code, "public_class": if authenticated.load(Ordering::SeqCst) {"SESSION_UNAVAILABLE"} else {"AUTHENTICATION_REQUIRED"} }
                })))
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let login2: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/game_client_native_login/request.json"
        ))?;
        let login3: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../docs/contracts/fixtures/native-gateway-protocol3-v1/login-request.json"
        ))?;
        let recovery: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../docs/contracts/fixtures/native-gateway-protocol3-v1/recover-request.json"
        ))?;
        async fn recovery_with_source(
            state: &StateData,
            source: &str,
            body: &[u8],
            now: Duration,
        ) -> Result<Response, Box<dyn std::error::Error>> {
            let mut request = Request::builder()
                .method("POST")
                .uri("/v1/recover")
                .header("content-type", "application/json")
                .body(Body::from(body.to_vec()))?;
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::new(source.parse()?, 40000)));
            Ok(
                match recovery_front(
                    state,
                    request,
                    &state.recovery.sources,
                    wire::attempt_echo,
                    now,
                )
                .await
                {
                    Ok(body) => recovery_at(state, &body, now).await,
                    Err(response) => *response,
                },
            )
        }
        // Each surface gets the entire 100,000-key attack within five sources'
        // 30/minute budgets, using an injected clock over less than 12 hours.
        for (surface, template) in [login2, login3, recovery].into_iter().enumerate() {
            let state = StateData {
                trusted_proxies: Vec::new(),
                issuer: IssuerClient::new(
                    &url,
                    "synthetic".into(),
                    Duration::from_secs(2),
                    Duration::from_secs(2),
                )?,
                enabled: true,
                protocol3: true,
                version: "test".into(),
                start: Instant::now(),
                sources: Mutex::new(WindowLimiter::new(30, Duration::from_secs(60), 100_000)),
                attempts: Mutex::new(attempt_limiter()),
                recovery: RecoveryLimits::default(),
            };
            for i in 0..100_000 {
                if i % 50_000 == 0 {
                    eprintln!("gateway capacity regression surface={surface} rejected={i}");
                }
                let now = Duration::from_secs((i / 150) * 60);
                let mut request = template.clone();
                request["attempt_ref"] =
                    serde_json::json!(format!("0192b3c4-5d6e-7f80-9a1b-{i:012x}"));
                if surface < 2 {
                    request["game_login_ticket"] =
                        serde_json::json!(format!("invented-ticket-{i}"));
                } else {
                    request["recovery_handle"] = serde_json::json!(format!("otr1.{i:042x}A"));
                }
                let body = serde_json::to_vec(&request)?;
                let source = format!("192.0.2.{}", i % 5);
                let response = match surface {
                    0 => native_at(&state, &source, &body, now).await,
                    1 => native3_at(&state, &source, &body, now).await,
                    _ => recovery_with_source(&state, &source, &body, now).await?,
                };
                assert_eq!(
                    response.status(),
                    StatusCode::UNAUTHORIZED,
                    "surface {surface}, request {i}"
                );
            }
            confirmed.store(true, Ordering::SeqCst);
            let body = serde_json::to_vec(&template)?;
            for n in 0..7 {
                let now = Duration::from_secs(40020 + n * 121);
                let response = match surface {
                    0 => native_at(&state, "198.51.100.1", &body, now).await,
                    1 => native3_at(&state, "198.51.100.1", &body, now).await,
                    _ => recovery_with_source(&state, "198.51.100.1", &body, now).await?,
                };
                assert_eq!(
                    response.status(),
                    if n < 6 {
                        StatusCode::CONFLICT
                    } else {
                        StatusCode::TOO_MANY_REQUESTS
                    }
                );
            }
            confirmed.store(false, Ordering::SeqCst);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 300_018);
        server.abort();
        Ok(())
    }
}

#[cfg(test)]
mod proxy_tests {
    use super::*;
    #[test]
    fn trusted_proxy_separates_clients_and_untrusted_peer_cannot_spoof()
    -> Result<(), Box<dyn std::error::Error>> {
        let proxy: IpAddr = "192.0.2.1".parse()?;
        let mut limiter = WindowLimiter::new(30, Duration::from_secs(60), 100);
        let request = |peer: IpAddr, client: &str| -> Result<Request, axum::http::Error> {
            axum::http::Request::builder()
                .header("x-forwarded-for", client)
                .extension(ConnectInfo(SocketAddr::new(peer, 1234)))
                .body(Body::empty())
        };
        let a = source_of(&request(proxy, "198.51.100.1")?, &[proxy]).map_err(|_| "source")?;
        let b = source_of(&request(proxy, "198.51.100.2")?, &[proxy]).map_err(|_| "source")?;
        for _ in 0..30 {
            assert!(limiter.allow(a.as_bytes(), Duration::ZERO).is_ok());
        }
        assert!(limiter.allow(a.as_bytes(), Duration::ZERO).is_err());
        assert!(limiter.allow(b.as_bytes(), Duration::ZERO).is_ok());
        let peer: IpAddr = "203.0.113.9".parse()?;
        for forwarded in [
            "198.51.100.1",
            "198.51.100.2",
            "false",
            "198.51.100.1, 198.51.100.2",
        ] {
            assert_eq!(
                source_of(&request(peer, forwarded)?, &[proxy]).map_err(|_| "source")?,
                peer.to_string()
            );
        }
        assert_eq!(
            source_of(&request(proxy, "198.51.100.1, 198.51.100.2")?, &[proxy])
                .map_err(|_| "source")?,
            proxy.to_string()
        );
        Ok(())
    }
}

#[cfg(test)]
mod proxy_budget_tests {
    use super::*;
    #[tokio::test]
    async fn trusted_proxy_keeps_native_callers_independent()
    -> Result<(), Box<dyn std::error::Error>> {
        if std::env::var("L9_GATEWAY_CHILD").is_err() {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "proxy_budget_tests::trusted_proxy_keeps_native_callers_independent",
                    "--nocapture",
                ])
                .env("L9_GATEWAY_CHILD", "1")
                .env("TRUSTED_PROXIES", "10.0.0.1")
                .output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let request =
            |peer: &str, forwarded: &str| -> Result<Request, Box<dyn std::error::Error>> {
                Ok(Request::builder()
                    .extension(ConnectInfo(peer.parse::<SocketAddr>()?))
                    .header("content-type", "application/json")
                    .header("x-forwarded-for", forwarded)
                    .body(Body::empty())?)
            };
        let a = source_of(&request("10.0.0.1:40000", "192.0.2.1")?, &[]).map_err(|_| "source A")?;
        let b = source_of(&request("10.0.0.1:40000", "192.0.2.2")?, &[]).map_err(|_| "source B")?;
        use tower::ServiceExt;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        let issuer_app = Router::new().route(
            issuer::ISSUER_PATH,
            post(move || {
                let observed = observed.clone();
                async move {
                    observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let task = tokio::spawn(async move { axum::serve(listener, issuer_app).await });
        let app = router_with(
            IssuerClient::new(
                &format!("http://{address}"),
                "fixture".into(),
                Duration::from_secs(1),
                Duration::from_secs(1),
            )?,
            Options {
                enabled: true,
                protocol3: true,
                version: "test".into(),
            },
        );
        for _ in 0..30 {
            let mut req = request("10.0.0.1:40000", &a)?;
            *req.method_mut() = axum::http::Method::POST;
            *req.uri_mut() = "/v1/login".parse()?;
            *req.body_mut() = Body::from(r#"{"protocol_version":3}"#);
            assert_eq!(
                app.clone().oneshot(req).await?.status(),
                StatusCode::BAD_REQUEST
            );
        }
        for (source, expected) in [
            (&a, StatusCode::TOO_MANY_REQUESTS),
            (&b, StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let mut req = request("10.0.0.1:40000", source)?;
            *req.method_mut() = axum::http::Method::POST;
            *req.uri_mut() = "/v1/login".parse()?;
            *req.body_mut() = Body::from(include_str!(
                "../../../../docs/contracts/fixtures/native-gateway-protocol3-v1/login-request.json"
            ));
            assert_eq!(app.clone().oneshot(req).await?.status(), expected);
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        task.abort();
        assert_eq!(
            source_of(&request("198.51.100.1:40000", "192.0.2.2")?, &[]).map_err(|_| "source")?,
            "198.51.100.1"
        );
        assert!(source_of(&request("10.0.0.1:40000", "spoofed")?, &[]).is_err());
        Ok(())
    }
}

#[tokio::test]
async fn serves_after_transient_accept_error() -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mut fail_once = true;
    let accept = async move || {
        if std::mem::take(&mut fail_once) {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        listener.accept().await
    };
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let app = Router::new().route("/", get(|| async { "served" }));
    let server = serve_with_accept(accept, app, async {
        let _ = stopped.await;
    });
    let client = async {
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await?;
        assert!(response.ends_with("served"));
        let _ = stop.send(());
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(server, client)
    })
    .await??;
    Ok(())
}
