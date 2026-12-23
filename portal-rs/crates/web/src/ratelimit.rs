//! PostgreSQL fixed-window limiter. Routes opt in with `RateLimit<Policy>` and
//! an `Extension<RateLimiter>`. Identity routes supply `Keys` from verified state.
//! Login reserves work against the email-only and email/IP budgets before hashing.
//! A verified password releases the email/IP reservation. The email-only and
//! source budgets still count all admitted work.
use crate::Language;
use axum::{
    extract::{ConnectInfo, FromRequestParts, Request},
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use sqlx::{Acquire, PgPool};
use std::{
    marker::PhantomData,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug)]
enum Scope {
    Source,
    EmailSource,
    Email,
    AccountSource,
    Account,
    TokenSource,
    PendingSource,
    Pending,
    CredentialSource,
    Credential,
    LocaleSource,
}
/// Implemented by each named route policy below.
pub trait Policy: Send + Sync + 'static {
    const POLICY: NamedPolicy;
}
macro_rules! policies {
    ($( $variant:ident, $name:literal, $limit:literal, $seconds:literal, $scope:ident; )+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum NamedPolicy { $( $variant, )+ }
        impl NamedPolicy {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];
            pub fn name(self) -> &'static str { match self { $(Self::$variant => $name,)+ } }
            pub fn limit(self) -> i64 { match self { $(Self::$variant => $limit,)+ } }
            pub fn window_seconds(self) -> i64 { match self { $(Self::$variant => $seconds,)+ } }
            fn scope(self) -> Scope { match self { $(Self::$variant => Scope::$scope,)+ } }
        }
        $(#[derive(Debug)] pub struct $variant;
        impl Policy for $variant { const POLICY: NamedPolicy = NamedPolicy::$variant; })+
    };
}
policies! {
    PublicGameData, "public-game-data", 120, 60, Source;
    StaffInviteManageAccount, "staff-invite-manage-account", 12, 60, Account;
    StaffInviteAcceptAccount, "staff-invite-accept-account", 12, 60, Account;
    StaffInviteManage, "staff-invite-manage", 12, 60, AccountSource;
    StaffInviteLink, "staff-invite-link", 60, 60, Source;
    StaffInviteAccept, "staff-invite-accept", 12, 60, AccountSource;
    IdentityRegistration, "identity-registration", 5, 60, Source;
    IdentityLogin, "identity-login", 5, 60, EmailSource;
    IdentityLoginIdentity, "identity-login-identity", 10, 60, Email;
    IdentityLoginSource, "identity-login-source", 20, 60, Source;
    IdentityPasswordRecovery, "identity-password-recovery", 3, 60, EmailSource;
    IdentityPasswordRecoverySource, "identity-password-recovery-source", 10, 60, Source;
    IdentityPasswordReset, "identity-password-reset", 5, 60, EmailSource;
    IdentityPasswordChange, "identity-password-change", 5, 60, AccountSource;
    IdentityEmailChange, "identity-email-change", 3, 3600, AccountSource;
    IdentityAnonymousSource, "identity-anonymous-source", 10, 60, Source;
    IdentityVerificationSource, "identity-verification-source", 10, 60, Source;
    IdentityVerificationPassword, "identity-verification-password", 10, 60, Credential;
    IdentityEmailToken, "identity-email-token", 10, 60, TokenSource;
    IdentitySessionRevoke, "identity-session-revoke", 10, 60, AccountSource;
    IdentitySecurityMutation, "identity-security-mutation", 10, 60, AccountSource;
    IdentityRecoveryKeyManage, "identity-recovery-key-manage", 5, 3600, AccountSource;
    IdentityRecoveryKeyUse, "identity-recovery-key-use", 5, 3600, EmailSource;
    IdentityDataExport, "identity-data-export", 3, 900, Account;
    IdentityDataExportSource, "identity-data-export-source", 12, 900, Source;
    IdentityTermination, "identity-termination", 3, 3600, AccountSource;
    IdentityMfaChallenge, "identity-mfa-challenge", 5, 60, PendingSource;
    IdentityMfaChallengeIdentity, "identity-mfa-challenge-identity", 10, 60, Pending;
    IdentityMfaChallengeSource, "identity-mfa-challenge-source", 20, 60, Source;
    IdentityMfaEnrollment, "identity-mfa-enrollment", 5, 60, AccountSource;
    IdentityMfaDisable, "identity-mfa-disable", 5, 60, AccountSource;
    CharacterCreate, "character-create", 5, 60, AccountSource;
    CharacterProfileUpdate, "character-profile-update", 10, 60, Account;
    CharacterProfileUpdateSource, "character-profile-update-source", 30, 60, Source;
    CharacterCreateStatus, "character-create-status", 60, 60, AccountSource;
    MarketplaceListing, "marketplace-listing", 3, 60, AccountSource;
    MarketplaceBid, "marketplace-bid", 20, 60, AccountSource;
    MarketplaceWatch, "marketplace-watch", 30, 60, AccountSource;
    SupportTicketCreate, "support-ticket-create", 6, 60, AccountSource;
    SupportTicketReply, "support-ticket-reply", 12, 60, AccountSource;
    SupportTicketStatus, "support-ticket-status", 12, 60, AccountSource;
    SupportReportSubmit, "support-report-submit", 3, 60, AccountSource;
    SupportEnforcementAcknowledge, "support-enforcement-acknowledge", 12, 60, AccountSource;
    SupportEnforcementAppeal, "support-enforcement-appeal", 3, 60, AccountSource;
    GameAuthTicketIssue, "game-auth-ticket-issue", 5, 60, CredentialSource;
    GameAuthNativeCharacters, "game-auth-native-characters", 10, 60, Credential;
    StoreCodeRedeem, "store-code-redeem", 5, 60, Pending;
    OAuthChallengeSource, "oauth-challenge-source", 40, 60, Source;
    WikiSearch, "wiki-search", 30, 60, LocaleSource;
}
/// Sensitive material is deliberately omitted from Debug, logs and SQL.
/// Account and pending IDs must come from verified authentication/session state.
#[derive(Clone)]
pub struct Keys {
    pub source: IpAddr,
    pub email: Option<String>,
    pub account: Option<String>,
    pub pending_account: Option<String>,
    pub token: Option<String>,
    pub credential: Option<String>,
    pub locale: Option<Language>,
}

/// A single admitted email/IP charge, tied to its original database window.
pub struct LoginCharge {
    hash: Vec<u8>,
    epoch: f64,
}

impl std::fmt::Debug for LoginCharge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginCharge").finish_non_exhaustive()
    }
}
impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Keys([redacted])")
    }
}
impl Keys {
    pub fn source(source: IpAddr) -> Self {
        Self {
            source,
            email: None,
            account: None,
            pending_account: None,
            token: None,
            credential: None,
            locale: None,
        }
    }
    fn hash(&self, policy: NamedPolicy) -> Result<Vec<u8>, Denial> {
        let mut digest = Sha256::new();
        // Length framing makes composite keys unambiguous.
        fn part(digest: &mut Sha256, value: &str) {
            digest.update((value.len() as u64).to_be_bytes());
            digest.update(value.as_bytes());
        }
        fn required(value: &Option<String>) -> Result<&str, Denial> {
            value
                .as_deref()
                .filter(|v| !v.trim().is_empty() && v.len() <= 8192)
                .ok_or(Denial::BadInput)
        }
        part(&mut digest, policy.name());
        match policy.scope() {
            Scope::Email | Scope::EmailSource => {
                part(&mut digest, &required(&self.email)?.trim().to_lowercase())
            }
            Scope::Account | Scope::AccountSource => part(&mut digest, required(&self.account)?),
            Scope::TokenSource => part(&mut digest, required(&self.token)?),
            Scope::Pending | Scope::PendingSource => {
                part(&mut digest, required(&self.pending_account)?)
            }
            Scope::Credential | Scope::CredentialSource => {
                part(&mut digest, required(&self.credential)?)
            }
            Scope::LocaleSource => part(&mut digest, self.locale.ok_or(Denial::BadInput)?.code()),
            Scope::Source => {}
        }
        if !matches!(
            policy.scope(),
            Scope::Email | Scope::Account | Scope::Pending | Scope::Credential
        ) {
            part(&mut digest, &self.source.to_string());
        }
        Ok(digest.finalize().to_vec())
    }
}
/// Deployment-configured client address policy shared with the OAuth resolver.
#[derive(Clone, Debug, Default)]
pub struct TrustedProxies(oteryn_internal_api::proxy::TrustedProxies);
impl TrustedProxies {
    pub fn parse(value: &str) -> Result<Self, Denial> {
        Ok(Self(oteryn_internal_api::proxy::TrustedProxies::parse(
            value,
        )?))
    }
    pub fn configured() -> Result<Self, Denial> {
        Ok(Self(
            oteryn_internal_api::proxy::TrustedProxies::configured()?,
        ))
    }
    pub fn client_ip(&self, peer: SocketAddr, headers: &HeaderMap) -> Result<IpAddr, Denial> {
        Ok(self.0.client_ip(peer, headers)?)
    }
}
impl From<oteryn_internal_api::proxy::ProxyError> for Denial {
    fn from(_: oteryn_internal_api::proxy::ProxyError) -> Self {
        Self::BadInput
    }
}
/// Resolve using the same policy for every browser adapter, including merged routers.
pub fn client_source(peer: SocketAddr, headers: &HeaderMap) -> Result<IpAddr, Denial> {
    TrustedProxies::configured()?.client_ip(peer, headers)
}
/// Client source for account/source budgets; never trusts headers from arbitrary peers.
#[derive(Debug, Clone, Copy)]
pub struct ClientSource(pub IpAddr);
impl<S: Send + Sync> FromRequestParts<S> for ClientSource {
    type Rejection = StatusCode;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        parts
            .extensions
            .get::<RateLimiter>()
            .map(|limiter| limiter.trusted_proxies.clone())
            .map(Ok)
            .unwrap_or_else(TrustedProxies::configured)
            .and_then(|proxies| proxies.client_ip(peer.0, &parts.headers))
            .map(Self)
            .map_err(|e| e.status())
    }
}
impl<S: Send + Sync> axum::extract::OptionalFromRequestParts<S> for ClientSource {
    type Rejection = StatusCode;
    async fn from_request_parts(
        parts: &mut Parts,
        state: &S,
    ) -> Result<Option<Self>, Self::Rejection> {
        if parts.extensions.get::<ConnectInfo<SocketAddr>>().is_none() {
            return Ok(None);
        }
        <Self as FromRequestParts<S>>::from_request_parts(parts, state)
            .await
            .map(Some)
    }
}
/// Share clones across route extensions. Database failures log once per policy window
/// per instance/process, without request details or keys.
#[derive(Clone, Debug)]
pub struct RateLimiter {
    pool: PgPool,
    pub trusted_proxies: TrustedProxies,
    configuration_valid: bool,
    last_error_windows: Arc<Vec<AtomicU64>>,
}
impl RateLimiter {
    pub fn new(pool: PgPool) -> Self {
        let proxies = TrustedProxies::configured();
        Self {
            pool,
            configuration_valid: proxies.is_ok(),
            trusted_proxies: proxies.unwrap_or_default(),
            last_error_windows: Arc::new(
                NamedPolicy::ALL.iter().map(|_| AtomicU64::new(0)).collect(),
            ),
        }
    }
    /// Charge an appeal against the budget started before refreshing its browser session.
    pub async fn check_appeal(
        &self,
        keys: &Keys,
        deadline: &crate::session::SessionMutationDeadline,
    ) -> Result<(), Denial> {
        let policy = NamedPolicy::SupportEnforcementAppeal;
        if !self.configuration_valid {
            return Err(Denial::Unavailable);
        }
        let hash = keys.hash(policy)?;
        let mut tx = deadline
            .begin(&self.pool)
            .await
            .map_err(|_| self.unavailable(policy))?;
        let (count, delay, ..) = charge(&mut *tx, policy, &hash, None)
            .await
            .map_err(|_| self.unavailable(policy))?;
        if !oteryn_db::transaction::arm_commit(&mut tx, None)
            .await
            .map_err(|_| self.unavailable(policy))?
        {
            return Err(self.unavailable(policy));
        }
        tx.commit().await.map_err(|_| self.unavailable(policy))?;
        if count > policy.limit() {
            return Err(Denial::Limited { retry_after: delay });
        }
        Ok(())
    }

    pub async fn check(&self, policy: NamedPolicy, keys: &[Keys]) -> Result<(), Denial> {
        if !self.configuration_valid {
            return Err(Denial::Unavailable);
        }
        if matches!(
            policy,
            NamedPolicy::IdentityEmailToken | NamedPolicy::IdentityRecoveryKeyUse
        ) {
            check(self, NamedPolicy::IdentityAnonymousSource, keys).await?;
        }
        let companion = match policy {
            NamedPolicy::IdentityLogin => NamedPolicy::IdentityLoginIdentity,
            NamedPolicy::IdentityDataExport => NamedPolicy::IdentityDataExportSource,
            NamedPolicy::CharacterProfileUpdate => NamedPolicy::CharacterProfileUpdateSource,
            _ => return check(self, policy, keys).await,
        };
        self.check_pair(policy, companion, keys).await.map(|_| ())
    }

    pub async fn reserve_login(&self, keys: &Keys) -> Result<LoginCharge, Denial> {
        if !self.configuration_valid {
            return Err(Denial::Unavailable);
        }
        let policy = NamedPolicy::IdentityLogin;
        let hash = keys.hash(policy)?;
        let epoch = self
            .check_pair(
                policy,
                NamedPolicy::IdentityLoginIdentity,
                std::slice::from_ref(keys),
            )
            .await?;
        Ok(LoginCharge { hash, epoch })
    }

    /// Return only this verified password's email/IP slot. A saturated window
    /// retains its denial marker. The cross-source password-work cap is charged
    /// even on success and cannot be reset with a known password.
    ///
    /// The statement does not wait for the disk: a crash can only leave this
    /// success counted until its window ends, the stricter side.
    pub async fn accept_login_password(&self, charge: LoginCharge) -> Result<(), Denial> {
        let policy = NamedPolicy::IdentityLogin;
        // A dead pooled connection must not leave a verified password counted.
        let mut connection = oteryn_db::tested_connection(&self.pool)
            .await
            .map_err(|_| self.unavailable(policy))?;
        sqlx::query(
            "WITH slot AS MATERIALIZED (
                 SELECT limiter_name, key_hash, window_start, count
                 FROM web_rate_limits
                 WHERE limiter_name=$1 AND key_hash=$2
                   AND window_start=to_timestamp(floor($3::double precision / $4) * $4)
                   AND NOT denied
                 FOR UPDATE
             ), removed AS (
                 DELETE FROM web_rate_limits AS limits USING slot
                 WHERE (limits.limiter_name, limits.key_hash, limits.window_start) =
                       (slot.limiter_name, slot.key_hash, slot.window_start)
                   AND slot.count=1
             ), reduced AS (
                 UPDATE web_rate_limits AS limits SET count=slot.count-1 FROM slot
                 WHERE (limits.limiter_name, limits.key_hash, limits.window_start) =
                       (slot.limiter_name, slot.key_hash, slot.window_start)
                   AND slot.count>1
             )
             SELECT set_config('synchronous_commit','off',true)",
        )
        .bind(policy.name())
        .bind(charge.hash)
        .bind(charge.epoch)
        .bind(policy.window_seconds())
        .execute(&mut *connection)
        .await
        .map_err(|_| self.unavailable(policy))?;
        Ok(())
    }

    /// Return the email/IP slot of an attempt that a closed database connection
    /// left unanswered. Every other failure stays counted.
    pub async fn release_unanswered_login(&self, charge: LoginCharge, error: &sqlx::Error) {
        if oteryn_db::connection_lost(error) {
            // The request already fails as unavailable; a failure here is logged.
            self.accept_login_password(charge).await.ok();
        }
    }

    async fn check_pair(
        &self,
        primary: NamedPolicy,
        companion: NamedPolicy,
        keys: &[Keys],
    ) -> Result<f64, Denial> {
        let mut primary_hashes = hashes(primary, keys)?;
        let mut companion_hashes = hashes(companion, keys)?;
        // Lock rows in the same order for concurrent batches.
        primary_hashes.sort_unstable();
        companion_hashes.sort_unstable();
        let failure = |_| self.unavailable(primary);
        let mut connection = self.pool.acquire().await.map_err(failure)?;
        let mut tx = connection.begin().await.map_err(failure)?;
        // Both budgets use the database instant at which the first charge
        // started, including at rollover.
        let mut epoch = None;
        for (policy, hashes) in [(primary, primary_hashes), (companion, companion_hashes)] {
            let mut login_retry_after = 0;
            for hash in hashes {
                let (count, retry_after, window_start_epoch, now) =
                    charge(&mut *tx, policy, &hash, epoch)
                        .await
                        .map_err(|_| self.unavailable(policy))?;
                epoch = Some(now);
                if count > policy.limit() {
                    if policy == NamedPolicy::IdentityLogin {
                        // Record the saturated email/IP bucket without charging
                        // the shared per-email budget for an already denied source.
                        login_retry_after = login_retry_after.max(retry_after);
                        continue;
                    }
                    tx.rollback().await.map_err(failure)?;
                    // Refused pairs leave counters unchanged. Record the refusal
                    // on the existing key window after rolling back the charges,
                    // on the same connection so queued requests cannot take it.
                    sqlx::query(
                        "UPDATE web_rate_limits SET denied = true
                         WHERE limiter_name = $1 AND key_hash = $2
                           AND window_start = to_timestamp($3::bigint) AND NOT denied",
                    )
                    .bind(policy.name())
                    .bind(hash)
                    .bind(window_start_epoch)
                    .execute(&mut *connection)
                    .await
                    .map_err(|_| self.unavailable(policy))?;
                    return Err(Denial::Limited { retry_after });
                }
            }
            if login_retry_after > 0 {
                tx.commit().await.map_err(failure)?;
                return Err(Denial::Limited {
                    retry_after: login_retry_after,
                });
            }
        }
        let epoch = epoch.ok_or_else(|| self.unavailable(primary))?;
        tx.commit().await.map_err(failure)?;
        Ok(epoch)
    }

    pub(crate) async fn check_recovery_submission(&self, keys: Keys) -> Result<(), Denial> {
        let policy = NamedPolicy::IdentityRecoveryKeyUse;
        let mut aggregate = Keys::source(keys.source);
        aggregate.email = Some("aggregate-recovery-source".into());
        // The aggregate check also charges the shared anonymous-source budget.
        self.check(policy, &[aggregate]).await?;
        check(self, policy, &[keys]).await
    }
    fn unavailable(&self, policy: NamedPolicy) -> Denial {
        let window = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_secs() / policy.window_seconds() as u64);
        if self.last_error_windows[policy as usize].fetch_max(window, Ordering::Relaxed) < window {
            tracing::error!(
                policy = policy.name(),
                "rate limiter database unavailable; refusing traffic"
            );
        }
        Denial::Unavailable
    }
}
/// Charge each independent key; return the largest retry delay. Charges remain
/// on refusal. Partial failure never grants admission. Validate before any I/O.
pub async fn check(
    limiter: &RateLimiter,
    policy: NamedPolicy,
    keys: &[Keys],
) -> Result<(), Denial> {
    let mut retry = 0_i64;
    for hash in hashes(policy, keys)? {
        let (count, delay, ..) = charge(&limiter.pool, policy, &hash, None)
            .await
            .map_err(|_| limiter.unavailable(policy))?;
        if count > policy.limit() {
            retry = retry.max(delay);
        }
    }
    if retry > 0 {
        Err(Denial::Limited { retry_after: retry })
    } else {
        Ok(())
    }
}
fn hashes(policy: NamedPolicy, keys: &[Keys]) -> Result<Vec<Vec<u8>>, Denial> {
    if keys.is_empty() || keys.len() > 32 {
        return Err(Denial::BadInput);
    }
    keys.iter().map(|key| key.hash(policy)).collect()
}

/// Returns the count, the retry delay, the window start and the instant used.
async fn charge<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    policy: NamedPolicy,
    hash: &[u8],
    epoch: Option<f64>,
) -> Result<(i64, i64, i64, f64), sqlx::Error> {
    // Saturate counters to prevent overflow under sustained abuse.
    sqlx::query_as::<_, (i64, i64, i64, f64)>(
            "WITH clock AS MATERIALIZED (SELECT coalesce(to_timestamp($5), statement_timestamp()) AS now), \
             bucket AS (SELECT to_timestamp((floor(extract(epoch FROM now) / $3::bigint) * $3::bigint)::double precision) AS start, \
             greatest(1, ceil($3::bigint - mod(extract(epoch FROM now), $3::bigint)))::bigint AS retry FROM clock), \
             charged AS (INSERT INTO web_rate_limits (limiter_name, key_hash, window_start, count, limit_threshold) \
             SELECT $1, $2, start, 1, $4 FROM bucket \
             ON CONFLICT (limiter_name, key_hash, window_start) DO UPDATE \
             SET count = least(web_rate_limits.count + 1, $4 + 1), \
                 limit_threshold = coalesce(web_rate_limits.limit_threshold, EXCLUDED.limit_threshold), \
                 denied = web_rate_limits.denied OR web_rate_limits.count >= $4 RETURNING count) \
             SELECT count, retry, extract(epoch FROM start)::bigint, extract(epoch FROM now)::double precision \
             FROM charged CROSS JOIN bucket CROSS JOIN clock"
        ).bind(policy.name()).bind(hash).bind(policy.window_seconds()).bind(policy.limit()).bind(epoch).fetch_one(executor).await
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denial {
    Limited { retry_after: i64 },
    Unavailable,
    BadInput,
}
impl std::fmt::Display for Denial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rate limit refusal: {self:?}")
    }
}
impl std::error::Error for Denial {}
impl Denial {
    pub fn status(self) -> StatusCode {
        match self {
            Self::Limited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::BadInput => StatusCode::BAD_REQUEST,
        }
    }
    /// Reuse the shared Fluent catalogs and accessible page template.
    pub fn response(self, language: Language, api: bool) -> Response {
        let status = self.status();
        let title = language.text(&format!("error-{}-title", status.as_u16()));
        let mut response = if api {
            (
                status,
                axum::Json(serde_json::json!({"status": status.as_u16(), "error": title})),
            )
                .into_response()
        } else {
            let chrome = oteryn_ui::Registry::default().chrome(
                language.code(),
                "/",
                oteryn_ui::Account::Anonymous,
            );
            oteryn_ui::error(&chrome, status)
        };
        let delay = match self {
            Self::Limited { retry_after } => Some(retry_after.max(1)),
            Self::Unavailable => Some(60),
            Self::BadInput => None,
        };
        if let Some(delay) = delay
            && let Ok(value) = HeaderValue::from_str(&delay.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response.headers_mut().insert(
            header::CONTENT_LANGUAGE,
            HeaderValue::from_static(language.code()),
        );
        response
    }
}
/// Place before body extractors. Mount `Extension<RateLimiter>` on opted-in routes.
#[derive(Debug)]
pub struct RateLimit<P: Policy>(PhantomData<P>);
impl<S: Send + Sync, P: Policy> FromRequestParts<S> for RateLimit<P> {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let lang = parts
            .extensions
            .get::<Language>()
            .copied()
            .unwrap_or(Language::Pl);
        let api = parts.uri.path() == "/api" || parts.uri.path().starts_with("/api/");
        let result = async {
            let limiter = parts
                .extensions
                .get::<RateLimiter>()
                .ok_or(Denial::Unavailable)?;
            let peer = parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .ok_or(Denial::Unavailable)?
                .0;
            let ip = limiter.trusted_proxies.client_ip(peer, &parts.headers)?;
            let mut keys = parts
                .extensions
                .get::<Keys>()
                .cloned()
                .unwrap_or_else(|| Keys::source(ip));
            // Identity extensions cannot override the transport source.
            keys.source = ip;
            keys.locale = Some(lang);
            limiter.check(P::POLICY, &[keys]).await
        }
        .await;
        result
            .map(|()| Self(PhantomData))
            .map_err(|e| e.response(lang, api))
    }
}
/// Mount outside the shared response policy to keep API limiter errors JSON
/// regardless of Accept, while preserving protocol and security headers.
pub async fn api_errors(request: Request, next: Next) -> Response {
    let api = request.uri().path() == "/api" || request.uri().path().starts_with("/api/");
    let head = request.method() == axum::http::Method::HEAD;
    let mut response = next.run(request).await;
    if api
        && matches!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
        )
    {
        let lang = if response
            .headers()
            .get(header::CONTENT_LANGUAGE)
            .is_some_and(|v| v == "en")
        {
            Language::En
        } else {
            Language::Pl
        };
        let replacement = if response.status() == StatusCode::TOO_MANY_REQUESTS {
            Denial::Limited { retry_after: 1 }
        } else {
            Denial::Unavailable
        }
        .response(lang, true);
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        response.headers_mut().remove(header::CONTENT_LENGTH);
        *response.body_mut() = if head {
            axum::body::Body::empty()
        } else {
            replacement.into_body()
        };
    }
    response
}
#[derive(Clone, Debug)]
pub struct RateLimitCleanup {
    pub pool: PgPool,
}
impl RateLimitCleanup {
    pub async fn clean(&self) -> Result<u64, sqlx::Error> {
        // All policies have windows <= one hour. Retaining an hour ensures
        // cleanup never deletes an active window, including concurrent checks.
        Ok(sqlx::query(
            "DELETE FROM web_rate_limits WHERE (limiter_name, key_hash, window_start) IN \
            (SELECT limiter_name, key_hash, window_start FROM web_rate_limits \
             WHERE window_start < statement_timestamp() - interval '1 hour' \
             LIMIT 1000 FOR UPDATE SKIP LOCKED)",
        )
        .execute(&self.pool)
        .await?
        .rows_affected())
    }
}
impl oteryn_db::outbox::Cleanup for RateLimitCleanup {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async move { self.clean().await.map(|_| ()).map_err(|e| e.to_string()) })
    }
}

/// Apply the portal response policy to separately composed module routers.
/// The main portal router already applies this policy to its mounted modules.
pub fn finish_routes(router: axum::Router) -> axum::Router {
    crate::surface::finish(router).layer(axum::middleware::from_fn(api_errors))
}

/// Supply a standalone default without replacing the composition root's policy.
pub async fn supply(
    axum::extract::State(default): axum::extract::State<RateLimiter>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.extensions().get::<RateLimiter>().is_none() {
        request.extensions_mut().insert(default);
    }
    next.run(request).await
}

impl RateLimiter {
    /// Charge a League browser request within its existing admission deadline.
    pub async fn check_public_game_data(
        &self,
        key: Keys,
        deadline: crate::BoundedBrowserRead,
    ) -> Result<(), Denial> {
        if !self.configuration_valid {
            return Err(Denial::Unavailable);
        }
        let policy = NamedPolicy::PublicGameData;
        let hash = key.hash(policy)?;
        let (count, retry_after, ..) =
            crate::bounded_browser_query(&self.pool, deadline, async |connection| {
                charge(connection, policy, &hash, None).await
            })
            .await
            .map_err(|_| self.unavailable(policy))?;
        if count > policy.limit() {
            Err(Denial::Limited { retry_after })
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod proxy_configuration_tests {
    use super::*;
    #[test]
    fn proxy_configuration_rejects_malformed_allowlists() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.7".parse()?);
        for peer in ["127.0.0.1:80", "[::1]:80"] {
            let peer: SocketAddr = peer.parse()?;
            assert_eq!(
                TrustedProxies::parse("")?.client_ip(peer, &headers)?,
                peer.ip()
            );
            assert_eq!(
                TrustedProxies::parse(" 127.0.0.1, ::1 ")?.client_ip(peer, &headers)?,
                "203.0.113.7".parse::<IpAddr>()?
            );
        }
        for value in ["127.0.0.1,", "192.0.2.0/24", "proxy", "1.2.3.999"] {
            assert!(TrustedProxies::parse(value).is_err());
        }
        Ok(())
    }
}

#[cfg(test)]
mod password_work_budget_tests {
    use super::*;

    #[test]
    fn password_work_budget_key_is_normalized_and_source_independent() -> Result<(), Denial> {
        let mut first = Keys::source(IpAddr::from([192, 0, 2, 1]));
        first.email = Some(" Person@Example.invalid ".into());
        let mut second = Keys::source(IpAddr::from([192, 0, 2, 2]));
        second.email = Some("person@example.invalid".into());

        let policy = NamedPolicy::IdentityLoginIdentity;
        let key = first.hash(policy)?;
        assert_eq!(key, second.hash(policy)?);
        assert_ne!(
            first.hash(NamedPolicy::IdentityLogin)?,
            second.hash(NamedPolicy::IdentityLogin)?
        );

        second.email = Some("other@example.invalid".into());
        assert_ne!(key, second.hash(policy)?);
        Ok(())
    }

    #[test]
    fn password_work_budget_key_refuses_missing_or_blank_identity() {
        let mut keys = Keys::source(IpAddr::from([192, 0, 2, 1]));
        let policy = NamedPolicy::IdentityLoginIdentity;
        assert_eq!(keys.hash(policy), Err(Denial::BadInput));

        keys.email = Some(" ".into());
        assert_eq!(keys.hash(policy), Err(Denial::BadInput));
    }

    #[tokio::test]
    async fn password_work_budget_refuses_when_state_is_unavailable() -> Result<(), sqlx::Error> {
        let pool = PgPool::connect_lazy("postgres://localhost/unused")?;
        pool.close().await;
        let limiter = RateLimiter::new(pool);
        let mut keys = Keys::source(IpAddr::from([192, 0, 2, 1]));
        keys.email = Some("person@example.invalid".into());

        assert_eq!(
            limiter.check(NamedPolicy::IdentityLogin, &[keys]).await,
            Err(Denial::Unavailable)
        );
        Ok(())
    }
}
