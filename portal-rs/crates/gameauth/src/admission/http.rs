use super::{
    AccountStateLookup, AdmissionAuthority, AdmissionRequest, Error, GrantSigner,
    protocol3::{Handles, Protocol3},
    recovery::{self, RecoveryError, RecoveryIssuer, RecoveryRequest},
    store, wire,
};
use axum::{
    Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    io::{self, Read},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use subtle::{Choice, ConstantTimeEq};

const CURRENT_HASH_FILE: &str = "PORTAL_GATEWAY_TOKEN_SHA256_FILE";
const PREVIOUS_HASH_FILE: &str = "PORTAL_GATEWAY_PREVIOUS_TOKEN_SHA256_FILE";

#[derive(Clone)]
pub struct ServiceTokens {
    current: [u8; 32],
    previous: Option<[u8; 32]>,
}
impl std::fmt::Debug for ServiceTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ServiceTokens{redacted}")
    }
}
impl ServiceTokens {
    /// Files contain a hexadecimal SHA-256 digest, optionally with a final newline.
    /// No plaintext credential configuration is accepted.
    pub fn from_files(current: &Path, previous: Option<&Path>) -> io::Result<Self> {
        fn read(key: &'static str, path: &Path) -> io::Result<[u8; 32]> {
            let invalid = || io::Error::new(io::ErrorKind::InvalidData, key);
            let mut data = Vec::new();
            oteryn_core::secret_file::open(key, path)
                .map_err(|error| io::Error::new(error.kind(), error))?
                .take(66)
                .read_to_end(&mut data)
                .map_err(|error| io::Error::new(error.kind(), key))?;
            let raw = data.strip_suffix(b"\n").unwrap_or(&data);
            if raw.len() != 64 || !raw.iter().all(u8::is_ascii_hexdigit) {
                return Err(invalid());
            }
            let mut hash = [0; 32];
            for (index, pair) in raw.as_chunks::<2>().0.iter().enumerate() {
                let text = std::str::from_utf8(pair).map_err(|_| invalid())?;
                hash[index] = u8::from_str_radix(text, 16).map_err(|_| invalid())?;
            }
            Ok(hash)
        }
        Ok(Self {
            current: read(CURRENT_HASH_FILE, current)?,
            previous: previous
                .map(|path| read(PREVIOUS_HASH_FILE, path))
                .transpose()?,
        })
    }
    pub fn configured(
        lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> io::Result<Option<Self>> {
        match (lookup(CURRENT_HASH_FILE), lookup(PREVIOUS_HASH_FILE)) {
            (Some(current), previous) => {
                Self::from_files(Path::new(&current), previous.as_deref().map(Path::new)).map(Some)
            }
            (None, Some(_)) => Err(io::Error::new(io::ErrorKind::NotFound, CURRENT_HASH_FILE)),
            (None, None) => Ok(None),
        }
    }

    /// Verify the exact same header and credential rotation policy on every private route.
    pub fn authenticates(&self, headers: &HeaderMap) -> bool {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let credential = values
            .next()
            .and_then(|h| h.to_str().ok())
            .and_then(|h| {
                h.get(..7)
                    .filter(|prefix| prefix.eq_ignore_ascii_case("Bearer "))
                    .map(|_| &h[7..])
            })
            .filter(|v| !v.is_empty());
        let hash: [u8; 32] = Sha256::digest(credential.unwrap_or("").as_bytes()).into();
        values.next().is_none() && credential.is_some() && self.matches_hash(&hash)
    }

    fn matches_hash(&self, hash: &[u8; 32]) -> bool {
        let current = self.current.ct_eq(hash);
        let previous = self.previous.unwrap_or([0; 32]).ct_eq(hash)
            & Choice::from(u8::from(self.previous.is_some()));
        bool::from(current | previous)
    }
}
#[derive(Debug, Clone)]
pub struct AdmissionConfig {
    pub enabled: bool,
    pub tokens: Option<ServiceTokens>,
    /// Authenticated service requests per minute, from 1 to
    /// [`AdmissionConfig::MAX_REQUESTS_PER_MINUTE`]. Every other value refuses all requests.
    pub requests_per_minute: u32,
    /// The grant signer the authority signs with, for replay re-signing (§6.2).
    /// When set, attempt records keep the signing input, never the token.
    pub signer: Option<Arc<dyn GrantSigner>>,
    /// Protocol 3 (§19); `None` keeps every protocol 3 request unsupported.
    pub protocol3: Option<Protocol3>,
    /// §19.4 recovery issuance; `None` keeps `native-recoveries` unavailable.
    pub recovery: Option<RecoveryIssuer>,
}
static BUDGET_REFUSALS: AtomicU64 = AtomicU64::new(0);

impl AdmissionConfig {
    /// Login contract §10. All players share this budget: they reach the issuer
    /// through one Gateway credential.
    pub const DEFAULT_REQUESTS_PER_MINUTE: u32 = 600;
    /// The highest budget a deployment may set (login contract §10).
    pub const MAX_REQUESTS_PER_MINUTE: u32 = 2000;

    /// Whether the budget is inside its range. The routes and the readiness
    /// check share this rule, so a release is not ready when it would refuse logins.
    pub fn budget_in_range(&self) -> bool {
        (1..=Self::MAX_REQUESTS_PER_MINUTE).contains(&self.requests_per_minute)
    }

    /// Shared issuer budget refusals served by this process.
    pub fn budget_refusals() -> u64 {
        BUDGET_REFUSALS.load(Ordering::Relaxed)
    }
}

fn record_budget_refusal(counter: &AtomicU64, error: &Error) {
    if matches!(error, Error::RateLimited) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            tokens: None,
            requests_per_minute: Self::DEFAULT_REQUESTS_PER_MINUTE,
            signer: None,
            protocol3: None,
            recovery: None,
        }
    }
}
#[derive(Debug, Clone)]
struct App {
    db: PgPool,
    config: AdmissionConfig,
    accounts: Arc<dyn AccountStateLookup>,
    authority: Arc<dyn AdmissionAuthority>,
}
/// Mount only on private ingress. The native-admission contract explicitly uses
/// service authentication instead of the internal-api mTLS route-group guard.
/// Its shared bounded JSON codec rejects duplicate members and excessive depth.
pub fn router(
    db: PgPool,
    config: AdmissionConfig,
    accounts: Arc<dyn AccountStateLookup>,
    authority: Arc<dyn AdmissionAuthority>,
) -> Router {
    Router::new()
        .route("/internal/v1/game-auth/native-admissions", post(handle))
        .route("/internal/v1/game-auth/native-recoveries", post(recover))
        .route(
            "/internal/v1/game-auth/native-recoveries/revoke",
            post(revoke),
        )
        .with_state(App {
            db,
            config,
            accounts,
            authority,
        })
}
fn response(status: StatusCode, body: Vec<u8>) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store, private"),
            (header::PRAGMA, "no-cache"),
        ],
        body,
    )
        .into_response()
}
fn refusal(error: Error, attempt: Option<&str>) -> Response {
    refusal_for(error, attempt, 2, &[])
}
fn refusal_for(
    error: Error,
    attempt: Option<&str>,
    protocol: u8,
    channels: &[wire::Channel],
) -> Response {
    let mut result = response(error.status(), error.body_for(attempt, protocol, channels));
    if error == Error::RateLimited {
        result.headers_mut().insert(
            header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("60"),
        );
    }
    result
}
/// Authenticate the gateway using either configured credential.
fn authenticate(tokens: Option<&ServiceTokens>, headers: &HeaderMap) -> Result<(), Box<Response>> {
    let Some(tokens) = tokens else {
        return Err(Box::new(response(
            StatusCode::SERVICE_UNAVAILABLE,
            br#"{"error":"service_unavailable"}"#.to_vec(),
        )));
    };
    if !tokens.authenticates(headers) {
        return Err(Box::new(response(
            StatusCode::UNAUTHORIZED,
            br#"{"error":"unauthorized_service"}"#.to_vec(),
        )));
    }
    Ok(())
}

pub fn authenticated_release(routes: Router, tokens: Option<ServiceTokens>) -> Router {
    if !routes.has_routes() {
        return routes;
    }
    routes.route_layer(middleware::from_fn(move |request: Request, next: Next| {
        let authenticated = authenticate(tokens.as_ref(), request.headers());
        async move {
            if let Err(refused) = authenticated {
                return *refused;
            }
            let mut response = next.run(request).await;
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-store, private"),
            );
            response
        }
    }))
}

async fn handle(State(app): State<App>, request: Request) -> Response {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    if let Err(refused) = authenticate(app.config.tokens.as_ref(), request.headers()) {
        log_unauthenticated("admission", app.config.tokens.as_ref());
        return *refused;
    }
    let raw = match tokio::time::timeout_at(deadline, to_bytes(request.into_body(), wire::MAX_BODY))
        .await
    {
        Ok(Ok(raw)) => raw,
        Ok(Err(_)) => {
            log_refused(Error::Malformed);
            return refusal(Error::Malformed, None);
        }
        Err(_) => {
            log_refused(Error::Unavailable);
            return refusal(Error::Unavailable, None);
        }
    };
    let attempt = wire::attempt(&raw);
    // A protocol 3 request answers in protocol 3 only while its switch is on.
    let protocol = if app.config.protocol3.is_some() && wire::version(&raw) == Some(3) {
        3
    } else {
        2
    };
    if !app.config.enabled || !app.config.budget_in_range() {
        crate::refusal_log::warn("admission", "admission_disabled", None);
        return refusal_for(Error::Unavailable, attempt.as_deref(), protocol, &[]);
    }
    let charged = tokio::time::timeout_at(
        deadline,
        store::budget(&app.db, app.config.requests_per_minute),
    )
    .await
    .unwrap_or(Err(Error::Unavailable));
    let decoded = AdmissionRequest::decode_with(&raw, app.config.protocol3.is_some());
    if let Err(error) = charged {
        // A login can commit after its caller stopped waiting. Its repeat still
        // gets the stored answer when the budget is spent. Every other request
        // gets the same refusal, whatever the read found.
        let repeated = match (error, &decoded) {
            (Error::RateLimited, Ok(request)) => matches!(
                tokio::time::timeout_at(deadline, store::is_live_repeat(&app.db, request)).await,
                Ok(Ok(true))
            ),
            _ => false,
        };
        if !repeated {
            record_budget_refusal(&BUDGET_REFUSALS, &error);
            log_refused(error);
            return refusal_for(error, attempt.as_deref(), protocol, &[]);
        }
    }
    let decoded = match decoded {
        Ok(decoded) => decoded,
        Err(error) => {
            log_refused(error);
            return refusal_for(error, attempt.as_deref(), protocol, &[]);
        }
    };
    match store::finish_attempt(
        deadline,
        store::prepare_admission(
            &app.db,
            &decoded,
            app.accounts.as_ref(),
            app.authority.as_ref(),
            app.config.signer.as_deref(),
            app.config.protocol3.as_ref(),
        ),
    )
    .await
    {
        Ok(body) => response(StatusCode::OK, body),
        Err(refused) => {
            log_refused(refused.error);
            refusal_for(
                refused.error,
                attempt.as_deref(),
                decoded.protocol,
                &refused.channels,
            )
        }
    }
}
fn log_unauthenticated(surface: &'static str, tokens: Option<&ServiceTokens>) {
    let reason = if tokens.is_some() {
        "service_unauthorized"
    } else {
        "service_credential_unconfigured"
    };
    crate::refusal_log::warn(surface, reason, None);
}
fn log_refused(error: Error) {
    crate::refusal_log::warn("admission", admission_reason(error), None);
}
/// Log codes; the wire answers a rejected ticket and a security denial alike.
fn admission_reason(error: Error) -> &'static str {
    match error {
        Error::Malformed => "admission_malformed",
        Error::UnsupportedVersion => "admission_unsupported_version",
        Error::OfferUnsupported => "admission_offer_unsupported",
        Error::TicketRejected => "admission_ticket_rejected",
        Error::SecurityDenied => "admission_security_denied",
        Error::AttemptConflict => "admission_attempt_conflict",
        Error::CharacterConflict => "admission_character_conflict",
        Error::RouteUnavailable => "admission_route_unavailable",
        Error::RateLimited => "admission_rate_limited",
        Error::GrantExpired => "admission_grant_expired",
        Error::ReconciliationRequired => "admission_reconciliation_required",
        Error::Unavailable => "admission_unavailable",
        Error::ChannelUnavailable => "admission_channel_unavailable",
    }
}
fn recovery_refusal(
    error: RecoveryError,
    attempt: Option<&str>,
    protocol: u8,
    retry_after: Option<u64>,
) -> Response {
    crate::refusal_log::warn("recovery", recovery_reason(error), None);
    let mut result = response(error.status(), error.body(attempt, protocol));
    let seconds = match error {
        RecoveryError::RateLimited => Some(60),
        RecoveryError::AttemptPending => Some(retry_after.unwrap_or(1).max(1)),
        _ => None,
    };
    if let Some(value) =
        seconds.and_then(|s| axum::http::HeaderValue::from_str(&s.to_string()).ok())
    {
        result.headers_mut().insert(header::RETRY_AFTER, value);
    }
    result
}
fn recovery_reason(error: RecoveryError) -> &'static str {
    match error {
        RecoveryError::Malformed => "recovery_malformed",
        RecoveryError::UnsupportedVersion => "recovery_unsupported_version",
        RecoveryError::OfferUnsupported => "recovery_offer_unsupported",
        RecoveryError::HandleRejected => "recovery_handle_rejected",
        RecoveryError::DeviceProofRejected => "recovery_device_proof_rejected",
        RecoveryError::SecurityDenied => "recovery_security_denied",
        RecoveryError::AttemptConflict => "recovery_attempt_conflict",
        RecoveryError::AttemptPending => "recovery_attempt_pending",
        RecoveryError::CharacterConflict => "recovery_character_conflict",
        RecoveryError::WorldStale => "recovery_world_stale",
        RecoveryError::RouteUnavailable => "recovery_route_unavailable",
        RecoveryError::GrantExpired => "recovery_grant_expired",
        RecoveryError::ReconciliationRequired => "recovery_reconciliation_required",
        RecoveryError::RateLimited => "recovery_rate_limited",
        RecoveryError::Unavailable => "recovery_unavailable",
    }
}
/// The recovery routes' shared front: service authentication, the bounded
/// body, the protocol 3 switch (protocol 2 bodies while it is off, like login)
/// and the shared service budget. `Ok` carries the body and protocol 3 settings.
async fn recovery_front(
    app: &App,
    request: Request,
    attempt_of: fn(&[u8]) -> Option<String>,
    deadline: tokio::time::Instant,
) -> Result<(axum::body::Bytes, &Protocol3, Option<String>), Box<Response>> {
    authenticate(app.config.tokens.as_ref(), request.headers())
        .inspect_err(|_| log_unauthenticated("recovery", app.config.tokens.as_ref()))?;
    let raw = tokio::time::timeout_at(deadline, to_bytes(request.into_body(), wire::MAX_BODY))
        .await
        .map_err(|_| Box::new(recovery_refusal(RecoveryError::Unavailable, None, 3, None)))?
        .map_err(|_| Box::new(recovery_refusal(RecoveryError::Malformed, None, 3, None)))?;
    let attempt = attempt_of(&raw);
    let Some(settings) = app.config.protocol3.as_ref() else {
        return Err(Box::new(recovery_refusal(
            RecoveryError::UnsupportedVersion,
            attempt.as_deref(),
            2,
            None,
        )));
    };
    if !app.config.enabled || !app.config.budget_in_range() {
        return Err(Box::new(recovery_refusal(
            RecoveryError::Unavailable,
            attempt.as_deref(),
            3,
            None,
        )));
    }
    if let Err(error) = tokio::time::timeout_at(
        deadline,
        store::budget(&app.db, app.config.requests_per_minute),
    )
    .await
    .unwrap_or(Err(Error::Unavailable))
    {
        record_budget_refusal(&BUDGET_REFUSALS, &error);
        return Err(Box::new(recovery_refusal(
            error.into(),
            attempt.as_deref(),
            3,
            None,
        )));
    }
    Ok((raw, settings, attempt))
}
/// §19.4. Recovery is served only while handles are on. With §19.15 device
/// binding on the request must carry a `device_proof`; with it off (testing
/// only) the member must be absent. With binding on and the device-session
/// switch off, every well-formed request is refused as for an unknown handle.
async fn recover(State(app): State<App>, request: Request) -> Response {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let (raw, settings, attempt) =
        match recovery_front(&app, request, wire::attempt, deadline).await {
            Ok(front) => front,
            Err(refused) => return *refused,
        };
    let (issuer, binding, devices) = match (&app.config.recovery, settings.handles) {
        (
            Some(issuer),
            Handles::On {
                require_device_binding,
                devices_enabled,
                ..
            },
        ) => (issuer, require_device_binding, devices_enabled),
        _ => return recovery_refusal(RecoveryError::Unavailable, attempt.as_deref(), 3, None),
    };
    let decoded = match RecoveryRequest::decode(&raw, binding) {
        Ok(decoded) => decoded,
        Err(error) => return recovery_refusal(error, attempt.as_deref(), 3, None),
    };
    if binding && !devices {
        return recovery_refusal(RecoveryError::HandleRejected, attempt.as_deref(), 3, None);
    }
    match store::finish_attempt(
        deadline,
        recovery::prepare_recovery(
            &app.db,
            &decoded,
            app.accounts.as_ref(),
            issuer,
            &settings.runtime,
        ),
    )
    .await
    {
        Ok(body) => response(StatusCode::OK, body),
        Err(refused) => recovery_refusal(refused.error, attempt.as_deref(), 3, refused.retry_after),
    }
}
/// §19.7, available whenever protocol 3 is on: a well-formed request always
/// answers `revoked`, whatever the handle's state.
async fn revoke(State(app): State<App>, request: Request) -> Response {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let (raw, _, _) = match recovery_front(&app, request, |_| None, deadline).await {
        Ok(front) => front,
        Err(refused) => return *refused,
    };
    let hash = match recovery::decode_revoke(&raw) {
        Ok(hash) => hash,
        Err(error) => return recovery_refusal(error, None, 3, None),
    };
    match tokio::time::timeout_at(deadline, recovery::revoke(&app.db, &hash, deadline))
        .await
        .unwrap_or(Err(RecoveryError::Unavailable))
    {
        Ok(()) => response(StatusCode::OK, recovery::REVOKED.to_vec()),
        Err(error) => recovery_refusal(error, None, 3, None),
    }
}
/// Separate loopback listener; never merges service-only routes into the public web router.
pub async fn start_private_listener(
    app: Router,
    address: &str,
) -> Result<tokio::task::JoinHandle<std::io::Result<()>>, Box<dyn std::error::Error>> {
    let address: std::net::SocketAddr = address.parse()?;
    if !address.ip().is_loopback() {
        return Err("native admission listener requires loopback private ingress".into());
    }
    let listener = tokio::net::TcpListener::bind(address).await?;
    Ok(tokio::spawn(
        async move { axum::serve(listener, app).await },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, routing::get};
    use tower::ServiceExt;

    #[test]
    fn admission_counter_records_only_budget_refusals() {
        let counter = AtomicU64::new(0);
        record_budget_refusal(&counter, &Error::Unavailable);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        for _ in 0..3 {
            record_budget_refusal(&counter, &Error::RateLimited);
        }
        assert_eq!(counter.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn refusals_have_distinct_stable_reason_codes() {
        for (error, code) in [
            (Error::TicketRejected, "admission_ticket_rejected"),
            (Error::SecurityDenied, "admission_security_denied"),
            (Error::RateLimited, "admission_rate_limited"),
            (Error::RouteUnavailable, "admission_route_unavailable"),
        ] {
            assert_eq!(admission_reason(error), code);
        }
        assert_eq!(
            recovery_reason(RecoveryError::HandleRejected),
            "recovery_handle_rejected"
        );
    }

    #[tokio::test]
    async fn logged_and_suppressed_refusals_answer_alike() -> Result<(), Box<dyn std::error::Error>>
    {
        let db =
            sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
        for (tokens, status, body) in [
            (
                None,
                StatusCode::SERVICE_UNAVAILABLE,
                &br#"{"error":"service_unavailable"}"#[..],
            ),
            (
                Some(ServiceTokens {
                    current: [0; 32],
                    previous: None,
                }),
                StatusCode::UNAUTHORIZED,
                &br#"{"error":"unauthorized_service"}"#[..],
            ),
        ] {
            let app = router(
                db.clone(),
                AdmissionConfig {
                    tokens,
                    ..AdmissionConfig::default()
                },
                Arc::new(super::super::Unavailable),
                Arc::new(super::super::Unavailable),
            );
            let mut first = None;
            // The first refusal is logged, the second only counted.
            for _ in 0..2 {
                let request = axum::http::Request::post("/internal/v1/game-auth/native-admissions")
                    .body(Body::empty())?;
                let Ok(response) = app.clone().oneshot(request).await;
                assert_eq!(response.status(), status);
                let headers = response.headers().clone();
                assert_eq!(to_bytes(response.into_body(), 1024).await?, body);
                assert_eq!(&headers, first.get_or_insert_with(|| headers.clone()));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn release_routes_require_the_admission_credential() -> Result<(), axum::http::Error> {
        let tokens = ServiceTokens {
            current: Sha256::digest(b"current-test-token").into(),
            previous: Some(Sha256::digest(b"previous-test-token").into()),
        };
        let app = authenticated_release(
            Router::new()
                .route("/release/health", get(|| async { StatusCode::OK }))
                .route(
                    "/release-protocol3/health",
                    get(|| async { StatusCode::OK }),
                ),
            Some(tokens),
        );
        for path in ["/release/health", "/release-protocol3/health"] {
            let absent = authenticated_release(Router::new(), None)
                .oneshot(axum::http::Request::get(path).body(Body::empty())?)
                .await;
            let Ok(absent) = absent;
            assert_eq!(absent.status(), StatusCode::NOT_FOUND, "{path}");
            for (credentials, expected) in [
                (&["Bearer current-test-token"][..], StatusCode::OK),
                (&["Bearer previous-test-token"][..], StatusCode::OK),
                (&["Bearer wrong-test-token"][..], StatusCode::UNAUTHORIZED),
                (&["Basic current-test-token"][..], StatusCode::UNAUTHORIZED),
                (&["Bearer "][..], StatusCode::UNAUTHORIZED),
                (&[][..], StatusCode::UNAUTHORIZED),
                (
                    &["Bearer current-test-token", "Bearer previous-test-token"][..],
                    StatusCode::UNAUTHORIZED,
                ),
            ] {
                let mut request = axum::http::Request::builder().uri(path);
                for credential in credentials {
                    request = request.header(header::AUTHORIZATION, *credential);
                }
                let response = app.clone().oneshot(request.body(Body::empty())?).await;
                let Ok(response) = response;
                assert_eq!(response.status(), expected, "{path}");
                assert_eq!(
                    response.headers()[header::CACHE_CONTROL],
                    "no-store, private"
                );
            }
        }
        Ok(())
    }
}
