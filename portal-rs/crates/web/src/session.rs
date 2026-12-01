//! Server-side browser sessions. Raw identifiers are never persisted or logged.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use sqlx::{
    PgExecutor, PgPool,
    types::{Uuid, time::OffsetDateTime},
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use tokio::sync::Mutex;

pub const COOKIE_NAME: &str = "__Host-oteryn_session";

fn referral_activity_enabled() -> bool {
    std::env::var("PORTAL_REFERRALS_ENABLED").as_deref() == Ok("true")
}

/// Use the same deployment flag for session activity and referral callbacks
/// reached through shared database connections.
pub fn configured_pool(database_url: &str) -> Result<PgPool, sqlx::Error> {
    let pool = oteryn_db::lazy_pool(database_url)?;
    let options = (*pool.connect_options()).clone().options([(
        "oteryn.referrals_enabled",
        if referral_activity_enabled() {
            "true"
        } else {
            "false"
        },
    )]);
    Ok(pool.options().clone().connect_lazy_with(options))
}

/// Durations in seconds; absolute lifetime is never extended by activity or rotation.
#[derive(Clone, Copy, Debug)]
pub struct SessionConfig {
    pub idle_seconds: i32,
    pub absolute_seconds: i32,
}
impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            idle_seconds: 2700,
            absolute_seconds: 86400,
        }
    }
}
impl SessionConfig {
    fn from_env() -> Self {
        let mut config = Self::default();
        let Some(value) = std::env::var_os("OTERYN_SESSION_IDLE_SECONDS") else {
            return config;
        };
        match value.to_str().and_then(|value| value.parse::<i32>().ok()) {
            Some(seconds) if (1..=config.absolute_seconds).contains(&seconds) => {
                config.idle_seconds = seconds;
            }
            _ => tracing::warn!(
                max_seconds = config.absolute_seconds,
                "OTERYN_SESSION_IDLE_SECONDS must be a positive integer within the absolute session lifetime"
            ),
        }
        config
    }

    pub fn validate(self) -> Result<Self, sqlx::Error> {
        if self.idle_seconds <= 0 || self.absolute_seconds <= 0 {
            return Err(sqlx::Error::Protocol(
                "session lifetimes must be positive".into(),
            ));
        }
        Ok(self)
    }
}

pub(crate) fn random_token() -> Result<String, sqlx::Error> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| sqlx::Error::Protocol("secure randomness unavailable".into()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
fn hash(id: &str) -> Vec<u8> {
    Sha256::digest(id.as_bytes()).to_vec()
}
fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Typed keys keep flash messages and pending state separate from authentication metadata.
#[derive(Clone, Copy, Debug)]
pub struct SessionKey<T> {
    name: &'static str,
    marker: std::marker::PhantomData<T>,
}
impl<T> SessionKey<T> {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            marker: std::marker::PhantomData,
        }
    }

    pub const fn name(&self) -> &'static str {
        self.name
    }
}

struct Record {
    session_id: Uuid,
    id: String,
    csrf: String,
    account_id: Option<Uuid>,
    resolved_guest_expiry: Option<(OffsetDateTime, OffsetDateTime)>,
}
struct Inner {
    record: Option<Record>,
    cookie: Option<String>,
}
/// Request extension shared with the response middleware. Debug omits all bearer material.
#[derive(Clone)]
pub struct BrowserSession {
    pool: PgPool,
    config: SessionConfig,
    ip: Option<IpAddr>,
    agent: String,
    inner: Arc<Mutex<Inner>>,
}
impl std::fmt::Debug for BrowserSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserSession").finish_non_exhaustive()
    }
}
impl BrowserSession {
    fn new(pool: PgPool, config: SessionConfig, ip: Option<IpAddr>, agent: &str) -> Self {
        Self {
            pool,
            config,
            ip,
            agent: agent
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect(),
            inner: Arc::new(Mutex::new(Inner {
                record: None,
                cookie: None,
            })),
        }
    }
    async fn ensure(&self, inner: &mut Inner) -> Result<(), sqlx::Error> {
        if inner.record.is_some() {
            return Ok(());
        }
        let id = random_token()?;
        let csrf = random_token()?;
        let session_id = self.insert_anonymous(&self.pool, &id, &csrf, None).await?;
        inner.cookie = Some(cookie(&id));
        inner.record = Some(Record {
            session_id,
            id,
            csrf,
            account_id: None,
            resolved_guest_expiry: None,
        });
        Ok(())
    }
    async fn insert_anonymous<'e>(
        &self,
        executor: impl PgExecutor<'e>,
        id: &str,
        csrf: &str,
        previous_session_id: Option<Uuid>,
    ) -> Result<Uuid, sqlx::Error> {
        sqlx::query_scalar(
            "INSERT INTO web_sessions
                 (id_hash, csrf_token, ip, user_agent_summary, idle_expires_at, absolute_expires_at)
             SELECT $1,$2,$3::text::inet,$4,now()+make_interval(secs=>$5),now()+make_interval(secs=>$6)
             WHERE NOT EXISTS (SELECT 1 FROM web_sessions WHERE session_id=$7)
             RETURNING session_id",
        )
        .bind(hash(id))
        .bind(csrf)
        .bind(self.ip.map(|ip| ip.to_string()))
        .bind(&self.agent)
        .bind(f64::from(self.config.idle_seconds))
        .bind(f64::from(self.config.absolute_seconds))
        .bind(previous_session_id)
        .fetch_one(executor)
        .await
    }
    /// Creates an anonymous session only when a form or pending state needs one.
    pub async fn csrf_token(&self) -> Result<String, sqlx::Error> {
        let mut inner = self.inner.lock().await;
        self.ensure(&mut inner).await?;
        inner
            .record
            .as_ref()
            .map(|r| r.csrf.clone())
            .ok_or(sqlx::Error::RowNotFound)
    }
    pub(crate) async fn existing_csrf_token(&self) -> Option<String> {
        self.inner
            .lock()
            .await
            .record
            .as_ref()
            .map(|r| r.csrf.clone())
    }
    pub async fn account_id(&self) -> Option<Uuid> {
        self.inner
            .lock()
            .await
            .record
            .as_ref()
            .and_then(|r| r.account_id)
    }
    /// Revalidate an authenticated browser on the mutation's transaction.
    /// Retain the account and session locks until that transaction ends.
    pub async fn live_in(&self, connection: &mut sqlx::PgConnection) -> Result<bool, sqlx::Error> {
        let (hash, account) = {
            let inner = self.inner.lock().await;
            let Some(record) = &inner.record else {
                return Ok(false);
            };
            let Some(account) = record.account_id else {
                return Ok(false);
            };
            (hash(&record.id), account)
        };
        let generation: Option<i64> = sqlx::query_scalar(
            "SELECT native_security_generation FROM accounts WHERE id=$1 FOR SHARE",
        )
        .bind(account)
        .fetch_optional(&mut *connection)
        .await?;
        let Some(generation) = generation else {
            return Ok(false);
        };
        // Evaluate the expiry against the locked row, including any time spent waiting.
        sqlx::query_scalar(
            "WITH locked AS MATERIALIZED (
                 SELECT account_id, authorization_generation, idle_expires_at, absolute_expires_at
                 FROM web_sessions WHERE id_hash=$1 FOR SHARE
             )
             SELECT EXISTS(SELECT 1 FROM locked WHERE account_id=$2
                 AND authorization_generation=$3
                 AND idle_expires_at>clock_timestamp()
                 AND absolute_expires_at>clock_timestamp())",
        )
        .bind(hash)
        .bind(account)
        .bind(generation)
        .fetch_one(connection)
        .await
    }
    pub async fn get<T: DeserializeOwned>(
        &self,
        key: SessionKey<T>,
    ) -> Result<Option<T>, sqlx::Error> {
        let inner = self.inner.lock().await;
        let Some(record) = &inner.record else {
            return Ok(None);
        };
        let value: Option<Option<String>> = sqlx::query_scalar("SELECT (data -> $2)::text FROM web_sessions WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()")
            .bind(hash(&record.id)).bind(key.name).fetch_optional(&self.pool).await?;
        value
            .flatten()
            .map(|v| serde_json::from_str(&v).map_err(|e| sqlx::Error::Decode(Box::new(e))))
            .transpose()
    }
    /// Read live session state without acquiring a second pool connection.
    pub async fn get_in<T: DeserializeOwned>(
        &self,
        connection: &mut sqlx::PgConnection,
        key: SessionKey<T>,
    ) -> Result<Option<T>, sqlx::Error> {
        let inner = self.inner.lock().await;
        let Some(record) = &inner.record else {
            return Ok(None);
        };
        let value: Option<Option<String>> = sqlx::query_scalar("SELECT (data -> $2)::text FROM web_sessions WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()")
            .bind(hash(&record.id)).bind(key.name).fetch_optional(connection).await?;
        value
            .flatten()
            .map(|v| serde_json::from_str(&v).map_err(|e| sqlx::Error::Decode(Box::new(e))))
            .transpose()
    }
    pub async fn set<T: Serialize>(
        &self,
        key: SessionKey<T>,
        value: &T,
    ) -> Result<(), sqlx::Error> {
        if key.name.is_empty() || key.name.len() > 128 {
            return Err(sqlx::Error::Protocol("invalid session key".into()));
        }
        let value = serde_json::to_string(value).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
        if value.len() > 16384 {
            return Err(sqlx::Error::Protocol("session value too large".into()));
        }
        let mut inner = self.inner.lock().await;
        self.ensure(&mut inner).await?;
        let record = inner.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
        let result = sqlx::query("UPDATE web_sessions SET data=jsonb_set(data,ARRAY[$2],$3::text::jsonb), updated_at=now() WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()")
            .bind(hash(&record.id)).bind(key.name).bind(value).execute(&self.pool).await?;
        if result.rows_affected() != 1 {
            return Err(sqlx::Error::RowNotFound);
        }
        Ok(())
    }
}

/// Every authentication boundary uses this single function. Logout deletes the row;
/// login and sudo replace the identifier and CSRF token atomically without extending lifetime.
#[derive(Debug, Clone, Copy)]
pub enum PrivilegeChange {
    Login(Uuid),
    AuthorizedLogin(Uuid, i64),
    Logout,
    /// Clears the browser cookie unless the resolved row now has a replacement token.
    LogoutUnlessRotated,
    Sudo(OffsetDateTime),
    /// Replaces the identifier and CSRF token without changing the account.
    Reissue,
    /// Clears prior anonymous data and rotates the token, or starts fresh if the row was deleted.
    ResetAnonymous,
}
/// Prepared durable rotation. Apply to request memory only after its transaction commits.
pub struct CommittedRotation {
    session_id: Uuid,
    id: String,
    csrf: String,
    account: Option<Uuid>,
}
pub async fn rotate_in_transaction(
    session: &BrowserSession,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    until: OffsetDateTime,
) -> Result<CommittedRotation, sqlx::Error> {
    let inner = session.inner.lock().await;
    let record = inner.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
    let account = record.account_id.ok_or(sqlx::Error::RowNotFound)?;
    let id = random_token()?;
    let csrf = random_token()?;
    let changed = sqlx::query("UPDATE web_sessions SET id_hash=$2,csrf_token=$3,sudo_until=$4,updated_at=clock_timestamp() WHERE id_hash=$1 AND account_id=$5 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()")
        .bind(hash(&record.id)).bind(hash(&id)).bind(&csrf).bind(until).bind(account).execute(&mut **tx).await?;
    if changed.rows_affected() != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(CommittedRotation {
        session_id: record.session_id,
        id,
        csrf,
        account: Some(account),
    })
}
impl CommittedRotation {
    /// Hash of the pending session for security recording in the issuance transaction.
    pub fn identity_hash(&self) -> Vec<u8> {
        hash(&self.id)
    }
}

/// Rotate a CSRF-validated guest into an authenticated session. The caller holds
/// the account lock and commits the transaction before applying the rotation.
pub async fn rotate_guest_login_in_transaction(
    session: &BrowserSession,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account: Uuid,
    generation: i64,
    clear_keys: &[&str],
) -> Result<CommittedRotation, sqlx::Error> {
    let inner = session.inner.lock().await;
    let record = inner.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
    let Some((idle_expiry, absolute_expiry)) = record.resolved_guest_expiry else {
        return Err(sqlx::Error::RowNotFound);
    };

    let id = random_token()?;
    let csrf = random_token()?;
    let id_hash = hash(&id);
    let changed = sqlx::query(
        "UPDATE web_sessions SET id_hash=$2,csrf_token=$3,account_id=$4,
             authorization_generation=$5,data=data-$6::text[],sudo_until=NULL,
             updated_at=clock_timestamp()
         WHERE id_hash=$1 AND account_id IS NULL AND csrf_token=$7
             AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
    )
    .bind(hash(&record.id))
    .bind(&id_hash)
    .bind(&csrf)
    .bind(account)
    .bind(generation)
    .bind(clear_keys)
    .bind(&record.csrf)
    .execute(&mut **tx)
    .await?;

    let session_id = if changed.rows_affected() == 1 {
        record.session_id
    } else {
        // Verification can remove the guest after CSRF. A surviving stable ID
        // signals a competing rotation or a row we were unable to authenticate.
        sqlx::query_scalar(
            "INSERT INTO web_sessions
                 (id_hash,csrf_token,account_id,authorization_generation,ip,
                  user_agent_summary,idle_expires_at,absolute_expires_at)
             SELECT $1,$2,$3,$4,$5::text::inet,$6,$7,$8
             WHERE $7>clock_timestamp() AND $8>clock_timestamp()
               AND NOT EXISTS (SELECT 1 FROM web_sessions WHERE session_id=$9)
             RETURNING session_id",
        )
        .bind(&id_hash)
        .bind(&csrf)
        .bind(account)
        .bind(generation)
        .bind(session.ip.map(|ip| ip.to_string()))
        .bind(&session.agent)
        .bind(idle_expiry)
        .bind(absolute_expiry)
        .bind(record.session_id)
        .fetch_one(&mut **tx)
        .await?
    };
    Ok(CommittedRotation {
        session_id,
        id,
        csrf,
        account: Some(account),
    })
}

pub async fn apply_rotation(session: &BrowserSession, rotation: CommittedRotation) {
    let mut inner = session.inner.lock().await;
    inner.cookie = Some(cookie(&rotation.id));
    inner.record = Some(Record {
        session_id: rotation.session_id,
        id: rotation.id,
        csrf: rotation.csrf,
        account_id: rotation.account,
        resolved_guest_expiry: None,
    });
}
impl BrowserSession {
    /// Hash of the current server-issued identity, for transactional security recording.
    pub async fn identity_hash(&self) -> Option<Vec<u8>> {
        self.inner
            .lock()
            .await
            .record
            .as_ref()
            .map(|record| hash(&record.id))
    }
}
/// Reset only the browser token that authorized verification. A concurrent
/// sign-in rotates that token, so its session and response cookie take precedence.
pub(crate) async fn logout_for_verification(
    session: &BrowserSession,
    verified_account: Uuid,
) -> Result<bool, sqlx::Error> {
    let mut inner = session.inner.lock().await;
    let Some(record) = &inner.record else {
        return Ok(false);
    };
    if record.account_id.is_some_and(|id| id != verified_account) {
        return Ok(false);
    }
    let deleted = sqlx::query(
        "DELETE FROM web_sessions WHERE id_hash=$1 AND (account_id IS NULL OR account_id=$2)",
    )
    .bind(hash(&record.id))
    .bind(verified_account)
    .execute(&session.pool)
    .await?;
    // Verification can already have revoked the session when it activated the
    // account. An existing row with the stable ID means the session survived.
    if deleted.rows_affected() == 0
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE session_id=$1)",
        )
        .bind(record.session_id)
        .fetch_one(&session.pool)
        .await?
    {
        return Ok(false);
    }
    inner.record = None;
    Ok(true)
}

pub async fn rotate(session: &BrowserSession, change: PrivilegeChange) -> Result<(), sqlx::Error> {
    let mut inner = session.inner.lock().await;
    if matches!(
        change,
        PrivilegeChange::Logout | PrivilegeChange::LogoutUnlessRotated
    ) {
        // Sign-in preserves the stable row ID. Revoke the token this request resolved.
        let previous = inner.record.take();
        inner.cookie = Some(format!(
            "{COOKIE_NAME}=; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"
        ));
        let Some(previous) = previous else {
            return Ok(());
        };
        let previous_hash = hash(&previous.id);
        let deleted = sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
            .bind(&previous_hash)
            .execute(&session.pool)
            .await?;
        // A fresh snapshot sees a rotation that committed while DELETE waited.
        if matches!(change, PrivilegeChange::LogoutUnlessRotated)
            && deleted.rows_affected() == 0
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE session_id=$1 AND id_hash<>$2)",
            )
            .bind(previous.session_id)
            .bind(previous_hash)
            .fetch_one(&session.pool)
            .await?
        {
            inner.cookie = None;
        }
        return Ok(());
    }
    session.ensure(&mut inner).await?;
    let record = inner.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
    if matches!(change, PrivilegeChange::ResetAnonymous) && record.account_id.is_some() {
        return Err(sqlx::Error::RowNotFound);
    }
    let account = match change {
        PrivilegeChange::Login(id) | PrivilegeChange::AuthorizedLogin(id, _) => Some(id),
        _ => record.account_id,
    };
    let sudo = match change {
        PrivilegeChange::Sudo(until) if account.is_some() => Some(until),
        PrivilegeChange::Sudo(_) => {
            return Err(sqlx::Error::Protocol("sudo requires authentication".into()));
        }
        _ => None,
    };
    let session_id = record.session_id;
    let previous_id = record.id.clone();
    let previous_account = record.account_id;
    // Release request memory before waiting for the account: a caller-owned
    // authentication transaction can already hold that account before rotation.
    drop(inner);
    let mut tx = session.pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let accounts: Vec<Uuid> = previous_account.into_iter().chain(account).collect();
    sqlx::query("SELECT id FROM accounts WHERE id=ANY($1) ORDER BY id FOR UPDATE")
        .bind(&accounts)
        .execute(&mut *tx)
        .await?;
    let mut inner = session.inner.lock().await;
    if !inner
        .record
        .as_ref()
        .is_some_and(|current| current.id == previous_id && current.account_id == previous_account)
    {
        return Err(sqlx::Error::RowNotFound);
    }
    let id = random_token()?;
    let csrf = random_token()?;
    let result = if let PrivilegeChange::AuthorizedLogin(_, generation) = change {
        sqlx::query("UPDATE web_sessions SET id_hash=$2,csrf_token=$3,account_id=$4,sudo_until=$5,authorization_generation=$6,updated_at=clock_timestamp() WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()")
            .bind(hash(&previous_id)).bind(hash(&id)).bind(&csrf).bind(account).bind(sudo).bind(generation).execute(&mut *tx).await?
    } else if matches!(change, PrivilegeChange::ResetAnonymous) {
        sqlx::query(
            "UPDATE web_sessions SET id_hash=$2, csrf_token=$3, data='{}'::jsonb,
                 sudo_until=NULL, authorization_generation=NULL, updated_at=clock_timestamp()
             WHERE id_hash=$1 AND account_id IS NULL
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(hash(&previous_id))
        .bind(hash(&id))
        .bind(&csrf)
        .execute(&mut *tx)
        .await?
    } else {
        sqlx::query("UPDATE web_sessions SET id_hash=$2, csrf_token=$3, account_id=$4, sudo_until=$5, updated_at=now() WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()")
        .bind(hash(&previous_id)).bind(hash(&id)).bind(&csrf).bind(account).bind(sudo).execute(&mut *tx).await?
    };
    let session_id = if result.rows_affected() == 1 {
        session_id
    } else if matches!(change, PrivilegeChange::ResetAnonymous) {
        // Verification can delete the anonymous row after this login passed CSRF.
        // A surviving stable ID means the row still belongs to another token or is expired.
        session
            .insert_anonymous(&mut *tx, &id, &csrf, Some(session_id))
            .await?
    } else {
        return Err(sqlx::Error::RowNotFound);
    };
    tx.commit().await?;
    inner.cookie = Some(cookie(&id));
    inner.record = Some(Record {
        session_id,
        id,
        csrf,
        account_id: account,
        resolved_guest_expiry: None,
    });
    Ok(())
}
fn cookie(id: &str) -> String {
    format!("{COOKIE_NAME}={id}; Secure; HttpOnly; SameSite=Lax; Path=/")
}

#[derive(Clone, Debug)]
pub struct SessionLayer {
    pub pool: PgPool,
    pub config: SessionConfig,
    pub csrf: crate::csrf::CsrfConfig,
}
impl SessionLayer {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            config: SessionConfig::from_env(),
            csrf: crate::csrf::CsrfConfig::default(),
        }
    }
}
/// Attach after route matching. Deployment overrides can be supplied as outer
/// `Extension<SessionConfig>` and `Extension<CsrfConfig>` layers on the public router.
pub async fn middleware(
    State(layer): State<SessionLayer>,
    request: Request,
    next: Next,
) -> Response {
    with_session(layer, request, next, true).await
}

/// Resolve a background GET without extending the lifetime of an existing session.
pub async fn passive_middleware(
    State(layer): State<SessionLayer>,
    request: Request,
    next: Next,
) -> Response {
    with_session(layer, request, next, false).await
}

async fn with_session(
    layer: SessionLayer,
    mut request: Request,
    next: Next,
    refresh: bool,
) -> Response {
    let mut csrf = request
        .extensions()
        .get::<crate::csrf::CsrfConfig>()
        .cloned()
        .unwrap_or_else(|| layer.csrf.clone());
    // The login router knows both deployment origins. Bind logout to the
    // configured origin matching this host, including the dedicated staff host.
    if matches!(
        request.uri().path(),
        "/logout" | "/en/logout" | "/pl/logout"
    ) {
        let mut hosts = request.headers().get_all(header::HOST).iter();
        if let Some(host) = hosts.next().and_then(|value| value.to_str().ok())
            && hosts.next().is_none()
        {
            let https_origin = format!("https://{host}");
            if let Some(origin) = layer
                .csrf
                .trusted_origins
                .iter()
                .find(|origin| origin.eq_ignore_ascii_case(&https_origin))
            {
                csrf.trusted_origins = vec![origin.clone()];
            }
        }
    }
    let layer = SessionLayer {
        config: request
            .extensions()
            .get::<SessionConfig>()
            .copied()
            .unwrap_or(layer.config),
        csrf,
        pool: layer.pool,
    };
    let stale_cookie_must_not_rotate =
        !refresh && matches!(cookie_id(request.headers()), Ok(Some(_)));
    match run(&layer, &mut request, refresh).await {
        Ok(session) => {
            if stale_cookie_must_not_rotate && session.existing_csrf_token().await.is_none() {
                return (
                    StatusCode::NO_CONTENT,
                    [(header::CACHE_CONTROL, "private, no-store")],
                )
                    .into_response();
            }
            request.extensions_mut().insert(session.clone());
            if let Err(status) = crate::csrf::verify(&layer.csrf, &session, &mut request).await {
                return status.into_response();
            }
            let mut response = next.run(request).await;
            if let Some(cookie) = session.inner.lock().await.cookie.take()
                && let Ok(value) = HeaderValue::from_str(&cookie)
            {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
            response
        }
        Err(sqlx::Error::Protocol(message)) if message == "invalid session cookie" => {
            StatusCode::BAD_REQUEST.into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn run(
    layer: &SessionLayer,
    request: &mut Request,
    refresh: bool,
) -> Result<BrowserSession, sqlx::Error> {
    layer.config.validate()?;
    let ip = request
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|v| crate::ratelimit::client_source(v.0, request.headers()))
        .transpose()
        .map_err(|_| sqlx::Error::Protocol("invalid client source".into()))?;
    let agent = request
        .headers()
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let session = BrowserSession::new(layer.pool.clone(), layer.config, ip, agent);
    if let Some(id) = cookie_id(request.headers())? {
        let row: Option<(Uuid, String, Option<Uuid>, OffsetDateTime, OffsetDateTime)> = if refresh {
            sqlx::query_as(
                "UPDATE web_sessions SET last_seen_at=now(), updated_at=now(),
                idle_expires_at=LEAST(absolute_expires_at,now()+make_interval(secs=>$2))
             WHERE id_hash=$1 AND idle_expires_at>clock_timestamp()
                AND absolute_expires_at>clock_timestamp()
             RETURNING session_id,csrf_token,account_id,idle_expires_at,absolute_expires_at",
            )
            .bind(hash(id))
            .bind(f64::from(layer.config.idle_seconds))
            .fetch_optional(&layer.pool)
            .await?
        } else {
            sqlx::query_as(
                "SELECT session_id,csrf_token,account_id,idle_expires_at,absolute_expires_at FROM web_sessions
                 WHERE id_hash=$1 AND idle_expires_at>clock_timestamp()
                 AND absolute_expires_at>clock_timestamp()",
            )
            .bind(hash(id))
            .fetch_optional(&layer.pool)
            .await?
        };
        if let Some((session_id, csrf, account_id, idle, absolute)) = row {
            session.inner.lock().await.record = Some(Record {
                session_id,
                id: id.into(),
                csrf,
                account_id,
                resolved_guest_expiry: account_id.is_none().then_some((idle, absolute)),
            });
        }
    }
    Ok(session)
}

fn cookie_id(headers: &HeaderMap) -> Result<Option<&str>, sqlx::Error> {
    let mut identifiers = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|v| v.trim().split_once('='))
        .filter(|(name, _)| *name == COOKIE_NAME)
        .map(|(_, value)| value);
    let id = identifiers.next();
    if id.is_some_and(|id| !valid_id(id)) || identifiers.next().is_some() {
        return Err(sqlx::Error::Protocol("invalid session cookie".into()));
    }
    Ok(id)
}

/// Existing authenticated session data for a read-only page.
#[derive(Clone)]
pub struct SignedInSession {
    pub account_id: Uuid,
    pub csrf: String,
}
impl std::fmt::Debug for SignedInSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedInSession").finish_non_exhaustive()
    }
}

async fn read_signed_in(
    layer: &SessionLayer,
    request: &mut Request,
) -> Result<Option<SignedInSession>, sqlx::Error> {
    request
        .extensions()
        .get::<SessionConfig>()
        .copied()
        .unwrap_or(layer.config)
        .validate()?;
    let Some(id) = cookie_id(request.headers())? else {
        return Ok(None);
    };
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT account_id,csrf_token FROM web_sessions WHERE id_hash=$1
         AND account_id IS NOT NULL AND idle_expires_at>clock_timestamp()
         AND absolute_expires_at>clock_timestamp()",
    )
    .bind(hash(id))
    .fetch_optional(&layer.pool)
    .await?;
    Ok(row.map(|(account_id, csrf)| SignedInSession { account_id, csrf }))
}

/// Attach existing session data to a read-only route without refreshing or creating a session.
pub async fn read_only_middleware(
    State(layer): State<SessionLayer>,
    mut request: Request,
    next: Next,
) -> Response {
    match read_signed_in(&layer, &mut request).await {
        Ok(session) => {
            if let Some(session) = session {
                request.extensions_mut().insert(session);
            }
            next.run(request).await
        }
        Err(sqlx::Error::Protocol(message)) if message == "invalid session cookie" => {
            StatusCode::BAD_REQUEST.into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Read presentation state without refreshing expiry, creating a session or setting cookies.
pub(crate) async fn chrome_account(
    layer: &SessionLayer,
    request: &mut Request,
) -> oteryn_ui::Account {
    let Ok(Some(session)) = read_signed_in(layer, request).await else {
        return oteryn_ui::Account::Anonymous;
    };
    let policy: Result<Option<(String, bool, bool)>, _> = sqlx::query_as(
        "SELECT status, email_verified_at IS NOT NULL, COALESCE(login_mfa_required, true)
         FROM accounts WHERE id=$1",
    )
    .bind(session.account_id)
    .fetch_optional(&layer.pool)
    .await;
    let passkeys_eligible = matches!(
        policy,
        Ok(Some((status, verified, mfa_required)))
            if oteryn_identity::passkeys::account_eligible(&status, verified, mfa_required)
    );
    oteryn_ui::Account::SignedIn {
        csrf: session.csrf,
        passkeys_eligible,
    }
}

/// Drain expired sessions in batches under the enclosing worker deadline.
#[derive(Debug, Clone)]
pub struct SessionCleanup {
    pub pool: PgPool,
}
impl SessionCleanup {
    pub async fn clean(&self) -> Result<(), sqlx::Error> {
        let cutoff: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&self.pool)
            .await?;
        loop {
            let deleted = sqlx::query(
                "DELETE FROM web_sessions WHERE id_hash IN (
                     SELECT id_hash FROM web_sessions
                     WHERE idle_expires_at<=$1 OR absolute_expires_at<=$1
                     LIMIT 1000 FOR UPDATE SKIP LOCKED
                 )",
            )
            .bind(cutoff)
            .execute(&self.pool)
            .await?;
            if deleted.rows_affected() < 1000 {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
pub(crate) mod tests;

impl oteryn_db::outbox::Cleanup for SessionCleanup {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async move {
            SessionCleanup::clean(self)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

impl std::fmt::Debug for CommittedRotation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CommittedRotation([redacted])")
    }
}
