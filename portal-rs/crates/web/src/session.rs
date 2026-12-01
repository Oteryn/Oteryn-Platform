//! Server-side browser sessions. Raw identifiers are never persisted or logged.

use axum::{
    extract::{OriginalUri, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware::Next,
    response::{Html, IntoResponse, Response},
};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use sqlx::{
    PgPool,
    types::{Uuid, time::OffsetDateTime},
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use tokio::sync::Mutex;

pub const COOKIE_NAME: &str = "__Host-oteryn_session";

fn native_cookie_name(id: Uuid) -> String {
    format!("__Host-oteryn_native_{id}")
}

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
}

struct Record {
    session_id: Uuid,
    id: String,
    csrf: String,
    account_id: Option<Uuid>,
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
    native_target: Option<(Uuid, String)>,
    retired: bool,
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
            native_target: None,
            retired: false,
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
        let session_id = sqlx::query_scalar("INSERT INTO web_sessions (id_hash, csrf_token, ip, user_agent_summary, idle_expires_at, absolute_expires_at) VALUES ($1,$2,$3::text::inet,$4,now()+make_interval(secs=>$5),now()+make_interval(secs=>$6)) RETURNING session_id")
            .bind(hash(&id)).bind(&csrf).bind(self.ip.map(|ip| ip.to_string())).bind(&self.agent).bind(f64::from(self.config.idle_seconds)).bind(f64::from(self.config.absolute_seconds)).fetch_one(&self.pool).await?;
        inner.cookie = Some(cookie(&id));
        inner.record = Some(Record {
            session_id,
            id,
            csrf,
            account_id: None,
        });
        Ok(())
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
    /// Expiry already refreshed by the request's session middleware.
    pub async fn usable_until(&self) -> Result<Option<OffsetDateTime>, sqlx::Error> {
        let inner = self.inner.lock().await;
        let Some(record) = &inner.record else {
            return Ok(None);
        };
        sqlx::query_scalar(
            "SELECT LEAST(idle_expires_at,absolute_expires_at) FROM web_sessions
             WHERE id_hash=$1 AND idle_expires_at>clock_timestamp()
               AND absolute_expires_at>clock_timestamp()",
        )
        .bind(hash(&record.id))
        .fetch_optional(&self.pool)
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
    /// Append a validated authorize request without losing concurrent attempts.
    pub(crate) async fn store_native_login(
        &self,
        id: Uuid,
        target: &str,
    ) -> Result<(), sqlx::Error> {
        let mut inner = self.inner.lock().await;
        let first_use = inner.record.is_none();
        self.ensure(&mut inner).await?;
        if first_use {
            inner.cookie = None;
        }
        let record = inner.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
        let changed = sqlx::query(
            "UPDATE web_sessions SET data=data || jsonb_build_object(
                'native_login_attempts', jsonb_path_query_array(
                    jsonb_build_array(jsonb_build_object('id',$3::uuid,'target',$2::text))
                    || COALESCE(data->'native_login_attempts', '[]'::jsonb), '$[0 to 7]'
                )
             ), updated_at=clock_timestamp()
             WHERE id_hash=$1 AND account_id IS NULL
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(hash(&record.id))
        .bind(target)
        .bind(id)
        .execute(&self.pool)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(sqlx::Error::RowNotFound);
        }
        if first_use {
            // Each concurrent first authorize response has its own browser proof.
            // A delayed authorize response cannot overwrite the main browser cookie.
            let name = native_cookie_name(id);
            let raw = &record.id;
            inner.cookie = Some(format!(
                "{name}={raw}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=300"
            ));
        }
        Ok(())
    }

    pub(crate) async fn remember_native_signup_in(
        &self,
        connection: &mut sqlx::PgConnection,
        account: Uuid,
        target: &str,
    ) -> Result<(), sqlx::Error> {
        let inner = self.inner.lock().await;
        let record = inner.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
        let changed = sqlx::query(
            "UPDATE web_sessions SET data=jsonb_set(data, '{native_signups}', jsonb_path_query_array(
                 jsonb_build_array(jsonb_build_object('account',$2::uuid,'target',$3::text))
                 || COALESCE(data->'native_signups','[]'::jsonb), '$[0 to 7]'))
             WHERE id_hash=$1 AND account_id IS NULL
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(hash(&record.id))
        .bind(account)
        .bind(target)
        .execute(connection)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(sqlx::Error::RowNotFound);
        }
        Ok(())
    }

    pub(crate) async fn native_signup_target(
        &self,
        account: Uuid,
    ) -> Result<Option<String>, sqlx::Error> {
        let inner = self.inner.lock().await;
        let Some(record) = &inner.record else {
            return Ok(None);
        };
        sqlx::query_scalar(
            "SELECT signup->>'target' FROM web_sessions,
                 jsonb_array_elements(data->'native_signups') AS signup
             WHERE id_hash=$1 AND account_id IS NULL AND signup->>'account'=$2
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
             LIMIT 1",
        )
        .bind(hash(&record.id))
        .bind(account.to_string())
        .fetch_optional(&self.pool)
        .await
    }

    pub async fn native_login_target(&self, id: Uuid) -> Result<Option<String>, sqlx::Error> {
        if let Some((selected, target)) = &self.native_target
            && *selected == id
        {
            return Ok(Some(target.clone()));
        }
        let inner = self.inner.lock().await;
        let Some(record) = &inner.record else {
            return Ok(None);
        };
        sqlx::query_scalar(
            "SELECT attempt->>'target' FROM web_sessions,
                 jsonb_array_elements(data->'native_login_attempts') AS attempt
             WHERE id_hash=$1 AND attempt->>'id'=$2
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(hash(&record.id))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await
    }

    /// Atomically read and remove a continuation so only one request can use it.
    pub async fn take<T: DeserializeOwned>(
        &self,
        key: SessionKey<T>,
    ) -> Result<Option<T>, sqlx::Error> {
        let inner = self.inner.lock().await;
        let Some(record) = &inner.record else {
            return Ok(None);
        };
        let value: Option<String> = sqlx::query_scalar(
            "WITH previous AS (
                 SELECT data->$2 AS value FROM web_sessions WHERE id_hash=$1
                   AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
                   AND jsonb_exists(data,$2) FOR UPDATE
             )
             UPDATE web_sessions SET data=data-$2,updated_at=clock_timestamp()
             FROM previous WHERE id_hash=$1 RETURNING previous.value::text",
        )
        .bind(hash(&record.id))
        .bind(key.name)
        .fetch_optional(&self.pool)
        .await?;
        value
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

/// Replace the anonymous cookie, CSRF token and data together when beginning MFA.
pub async fn rotate_anonymous(
    session: &BrowserSession,
    data: serde_json::Map<String, serde_json::Value>,
) -> Result<(), sqlx::Error> {
    let mut inner = session.inner.lock().await;
    session.ensure(&mut inner).await?;
    let record = inner.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
    if record.account_id.is_some() {
        return Err(sqlx::Error::RowNotFound);
    }
    let id = random_token()?;
    let csrf = random_token()?;
    let changed = sqlx::query(
        "UPDATE web_sessions SET id_hash=$2,csrf_token=$3,
             data=jsonb_strip_nulls(jsonb_build_object(
                 'native_login_attempts', data->'native_login_attempts',
                 'oauth_return', data->'oauth_return',
                 'native_oauth_return', data->'native_oauth_return')) || $4,
             sudo_until=NULL,
             updated_at=clock_timestamp()
         WHERE id_hash=$1 AND account_id IS NULL
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
    )
    .bind(hash(&record.id))
    .bind(hash(&id))
    .bind(&csrf)
    .bind(sqlx::types::Json(data))
    .execute(&session.pool)
    .await?;
    if changed.rows_affected() != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    inner.record = Some(Record {
        session_id: record.session_id,
        id: id.clone(),
        csrf,
        account_id: None,
    });
    inner.cookie = Some(cookie(&id));
    Ok(())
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
}
/// Prepared durable rotation. Apply to request memory only after its transaction commits.
pub struct CommittedRotation {
    session_id: Uuid,
    id: String,
    csrf: String,
    account: Option<Uuid>,
}
impl CommittedRotation {
    pub fn identity_hash(&self) -> Vec<u8> {
        hash(&self.id)
    }

    pub async fn remove_data(
        &self,
        connection: &mut sqlx::PgConnection,
        key: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE web_sessions SET data=data-$2::text WHERE id_hash=$1")
            .bind(self.identity_hash())
            .bind(key)
            .execute(connection)
            .await?;
        Ok(())
    }
}

/// The caller holds the account lock acquired while validating the MFA factor.
/// Install the grant and rotate the exact anonymous challenge on that transaction.
pub async fn finish_mfa_in(
    session: &BrowserSession,
    connection: &mut sqlx::PgConnection,
    account: Uuid,
    challenge: &str,
    grant: &str,
) -> Result<(CommittedRotation, serde_json::Value), sqlx::Error> {
    let inner = session.inner.lock().await;
    let record = inner
        .record
        .as_ref()
        .filter(|record| record.account_id.is_none())
        .ok_or(sqlx::Error::RowNotFound)?;
    let id = random_token()?;
    let csrf = random_token()?;
    let data = sqlx::query_scalar(
        "WITH previous AS (
             SELECT data FROM web_sessions
             WHERE id_hash=$1 AND account_id IS NULL AND data->>'mfa_pending'=$2
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
             FOR UPDATE
         )
         UPDATE web_sessions SET id_hash=$3, csrf_token=$4, account_id=$5,
             authorization_generation=(SELECT native_security_generation FROM accounts WHERE id=$5),
             sudo_until=NULL, data=(previous.data-'mfa_pending'-'identity.staff_return'-'mfa_native_return')
                 || jsonb_build_object('mfa_grant',$6::text),
             updated_at=clock_timestamp(), ip=$7::text::inet, user_agent_summary=$8
         FROM previous WHERE id_hash=$1 RETURNING previous.data",
    )
    .bind(hash(&record.id))
    .bind(challenge)
    .bind(hash(&id))
    .bind(&csrf)
    .bind(account)
    .bind(grant)
    .bind(session.ip.map(|ip| ip.to_string()))
    .bind(&session.agent)
    .fetch_one(connection)
    .await?;
    Ok((
        CommittedRotation {
            session_id: record.session_id,
            id,
            csrf,
            account: Some(account),
        },
        data,
    ))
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
pub async fn apply_rotation(session: &BrowserSession, rotation: CommittedRotation) {
    let mut inner = session.inner.lock().await;
    inner.cookie = Some(cookie(&rotation.id));
    inner.record = Some(Record {
        session_id: rotation.session_id,
        id: rotation.id,
        csrf: rotation.csrf,
        account_id: rotation.account,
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
        // Revoke the token this request resolved. Keep its cookie on a storage
        // error so the browser can retry the same revocation.
        if let Some(previous) = &inner.record {
            let previous_hash = hash(&previous.id);
            let deleted = sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
                .bind(&previous_hash)
                .execute(&session.pool)
                .await?;
            // A fresh snapshot sees a rotation that committed while DELETE waited.
            if matches!(change, PrivilegeChange::LogoutUnlessRotated)
                && deleted.rows_affected() == 0
            {
                let replaced = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE session_id=$1 AND id_hash<>$2)",
                )
                .bind(previous.session_id)
                .bind(previous_hash)
                .fetch_one(&session.pool)
                .await?;
                if replaced {
                    return Err(sqlx::Error::RowNotFound);
                }
            }
        }
        inner.record = None;
        inner.cookie = Some(format!(
            "{COOKIE_NAME}=; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"
        ));
        return Ok(());
    }
    session.ensure(&mut inner).await?;
    let record = inner.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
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
        sqlx::query("UPDATE web_sessions SET id_hash=$2,csrf_token=$3,account_id=$4,sudo_until=$5,authorization_generation=$6,updated_at=clock_timestamp(),ip=$7::text::inet,user_agent_summary=$8 WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()")
            .bind(hash(&previous_id)).bind(hash(&id)).bind(&csrf).bind(account).bind(sudo).bind(generation).bind(session.ip.map(|ip| ip.to_string())).bind(&session.agent).execute(&mut *tx).await?
    } else {
        sqlx::query("UPDATE web_sessions SET id_hash=$2, csrf_token=$3, account_id=$4, sudo_until=$5, updated_at=now() WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()")
        .bind(hash(&previous_id)).bind(hash(&id)).bind(&csrf).bind(account).bind(sudo).execute(&mut *tx).await?
    };
    if result.rows_affected() != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    tx.commit().await?;
    inner.cookie = Some(cookie(&id));
    inner.record = Some(Record {
        session_id,
        id,
        csrf,
        account_id: account,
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
            // The OAuth adapter handles retired authorize GETs after query validation.
            if refresh
                && matches!(*request.method(), Method::GET | Method::HEAD)
                && !(request.method() == Method::GET && request.uri().path() == OAUTH_AUTHORIZE)
            {
                match session
                    .retired_native_restart_link(request.uri(), request.headers())
                    .await
                {
                    Ok(Some(href)) => return restart_conflict(&request, &href),
                    Ok(None) => (),
                    Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                }
                if session.retired
                    && let Some(conflict) = retired_navigation(&request)
                {
                    return conflict;
                }
            }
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
            let mut inner = session.inner.lock().await;
            let failed_authentication = (response.status().is_client_error()
                || response.status().is_server_error())
                && inner
                    .record
                    .as_ref()
                    .is_some_and(|record| record.account_id.is_some());
            if let Some(cookie) = inner.cookie.take()
                && !failed_authentication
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

const RESTART_SESSION_QUERY: &str = "restart_session=1";

fn same_origin_get(request: &Request) -> bool {
    let mut sites = request.headers().get_all("sec-fetch-site").iter();
    request.method() == Method::GET
        && sites.next().is_some_and(|site| site == "same-origin")
        && sites.next().is_none()
}

fn login_navigation(path: &str) -> bool {
    matches!(
        path,
        "/login" | "/pl/login" | "/en/login" | "/mfa/login" | "/pl/mfa/login" | "/en/mfa/login"
    )
}

/// Show a conflict for a retired token without replacing the browser's cookie.
/// An explicit same-origin login GET can continue with an empty session.
fn retired_navigation(request: &Request) -> Option<Response> {
    let path = request.uri().path();
    let cache = [(header::CACHE_CONTROL, "private, no-store")];
    if !login_navigation(path) {
        let message = if path.starts_with("/en/") {
            "Your session changed. Reload this page to continue."
        } else {
            "Sesja się zmieniła. Odśwież stronę, aby kontynuować."
        };
        return Some((StatusCode::CONFLICT, cache, message).into_response());
    }
    if same_origin_get(request) && request.uri().query() == Some(RESTART_SESSION_QUERY) {
        return None;
    }
    Some(restart_conflict(
        request,
        &format!("?{RESTART_SESSION_QUERY}"),
    ))
}

fn restart_conflict(request: &Request, href: &str) -> Response {
    let path = request.uri().path();
    let language = crate::surface::path_language(path)
        .unwrap_or_else(|| crate::surface::negotiate(request.headers()));
    let (message, link) = match language {
        crate::Language::En => ("Your session changed.", "Start a new sign-in"),
        crate::Language::Pl => ("Sesja się zmieniła.", "Rozpocznij logowanie od nowa"),
    };
    let lang = language.code();
    let Ok(href) = askama::filters::escape(href, askama::filters::Html);
    let page = Html(format!(
        "<!doctype html><html lang=\"{lang}\"><head><meta charset=\"utf-8\">\
         <title>{message}</title></head><body><main><h1>{message}</h1>\
         <p><a href=\"{href}\">{link}</a></p></main></body></html>"
    ));
    (
        StatusCode::CONFLICT,
        [
            (header::CACHE_CONTROL, "private, no-store"),
            (header::CONTENT_LANGUAGE, lang),
        ],
        page,
    )
        .into_response()
}

const OAUTH_AUTHORIZE: &str = "/oauth/authorize";
fn oauth_restart_link(target: &str) -> Option<String> {
    let query = target.strip_prefix("/oauth/authorize?")?;
    oteryn_identity::login::authorize_return(target)
        .then(|| format!("{OAUTH_AUTHORIZE}?{RESTART_SESSION_QUERY}&{query}"))
}

/// Strip the browser restart marker before the regular OAuth query validation.
pub(crate) fn prepare_oauth_restart(request: &mut Request) -> bool {
    if request.uri().path() != OAUTH_AUTHORIZE || !same_origin_get(request) {
        return false;
    }
    let Some(query) = request
        .uri()
        .query()
        .and_then(|query| query.strip_prefix(RESTART_SESSION_QUERY)?.strip_prefix('&'))
    else {
        return false;
    };
    let Ok(uri) = format!("{OAUTH_AUTHORIZE}?{query}").parse::<Uri>() else {
        return false;
    };
    *request.uri_mut() = uri.clone();
    request.extensions_mut().insert(OriginalUri(uri));
    true
}

impl BrowserSession {
    pub(crate) fn oauth_restart_conflict(&self, request: &Request) -> Option<Response> {
        if !self.retired
            || request.method() != Method::GET
            || request.uri().path() != OAUTH_AUTHORIZE
        {
            return None;
        }
        request
            .uri()
            .path_and_query()
            .and_then(|target| oauth_restart_link(target.as_str()))
            .map(|href| restart_conflict(request, &href))
            .or_else(|| retired_navigation(request))
    }

    /// A retired token can recover a local authorization URL only for its own
    /// selector. It never resolves an account, CSRF token or live session.
    async fn retired_native_restart_link(
        &self,
        uri: &Uri,
        headers: &HeaderMap,
    ) -> Result<Option<String>, sqlx::Error> {
        if !login_navigation(uri.path()) || self.native_target.is_some() {
            return Ok(None);
        }
        let Some(attempt) = NativeLoginSelector::from_uri(uri) else {
            return Ok(None);
        };
        let native = named_cookie(headers, &native_cookie_name(attempt))?;
        let main = if self.retired {
            cookie_id(headers)?
        } else {
            None
        };
        if (native.is_none() && main.is_none())
            || !oteryn_gameauth::oauth::Config::from_env().enabled
        {
            return Ok(None);
        }
        let target: Option<String> = sqlx::query_scalar(
            "SELECT attempt->>'target'
             FROM web_retired_session_tokens retired
             JOIN web_sessions active USING (session_id),
                 jsonb_array_elements(active.data->'native_login_attempts') AS attempt
             WHERE (retired.id_hash=$1 OR retired.id_hash=$2) AND attempt->>'id'=$3
               AND active.idle_expires_at>clock_timestamp()
               AND active.absolute_expires_at>clock_timestamp()
             LIMIT 1",
        )
        .bind(native.map(hash))
        .bind(main.map(hash))
        .bind(attempt.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let restart = target.as_deref().and_then(oauth_restart_link);
        if restart.is_some() && self.native_login_target(attempt).await?.is_none() {
            return Ok(restart);
        }
        Ok(None)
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
    let mut session = BrowserSession::new(layer.pool.clone(), layer.config, ip, agent);
    if let Some(id) = cookie_id(request.headers())? {
        let row: Option<(Uuid, String, Option<Uuid>)> = if refresh {
            sqlx::query_as(
                "UPDATE web_sessions SET last_seen_at=now(), updated_at=now(),
                idle_expires_at=LEAST(absolute_expires_at,now()+make_interval(secs=>$2))
             WHERE id_hash=$1 AND idle_expires_at>clock_timestamp()
                AND absolute_expires_at>clock_timestamp()
             RETURNING session_id,csrf_token,account_id",
            )
            .bind(hash(id))
            .bind(f64::from(layer.config.idle_seconds))
            .fetch_optional(&layer.pool)
            .await?
        } else {
            sqlx::query_as(
                "SELECT session_id,csrf_token,account_id FROM web_sessions
                 WHERE id_hash=$1 AND idle_expires_at>clock_timestamp()
                 AND absolute_expires_at>clock_timestamp()",
            )
            .bind(hash(id))
            .fetch_optional(&layer.pool)
            .await?
        };
        if let Some((session_id, csrf, account_id)) = row {
            session.inner.lock().await.record = Some(Record {
                session_id,
                id: id.into(),
                csrf,
                account_id,
            });
        } else if refresh {
            session.retired = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM web_retired_session_tokens retired
                 JOIN web_sessions active USING (session_id)
                 WHERE retired.id_hash=$1 AND active.idle_expires_at>clock_timestamp()
                   AND active.absolute_expires_at>clock_timestamp())",
            )
            .bind(hash(id))
            .fetch_one(&layer.pool)
            .await?;
        }
    }
    if let Some(attempt) = NativeLoginSelector::from_uri(request.uri())
        && let Some(raw) = named_cookie(request.headers(), &native_cookie_name(attempt))?
    {
        let row: Option<(Uuid, String, String)> = sqlx::query_as(
            "SELECT session_id,csrf_token,attempt->>'target' FROM web_sessions,
                 jsonb_array_elements(data->'native_login_attempts') AS attempt
             WHERE id_hash=$1 AND account_id IS NULL AND attempt->>'id'=$2
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(hash(raw))
        .bind(attempt.to_string())
        .fetch_optional(&layer.pool)
        .await?;
        if let Some((session_id, csrf, target)) = row {
            session.native_target = Some((attempt, target));
            let mut inner = session.inner.lock().await;
            if inner.record.as_ref().and_then(|r| r.account_id).is_none() {
                inner.record = Some(Record {
                    session_id,
                    id: raw.to_owned(),
                    csrf,
                    account_id: None,
                });
                session.retired = false;
            }
        }
    }
    Ok(session)
}

/// The query selector never authorizes access without its browser proof.
#[derive(Clone, Copy, Default, serde::Deserialize)]
pub(crate) struct NativeLoginSelector {
    pub native_login: Option<Uuid>,
}

impl NativeLoginSelector {
    fn from_uri(uri: &axum::http::Uri) -> Option<Uuid> {
        let path = uri.path();
        let path = path
            .strip_prefix("/en/")
            .or_else(|| path.strip_prefix("/pl/"))
            .unwrap_or_else(|| path.trim_start_matches('/'));
        if !matches!(
            path,
            "login"
                | "mfa/login"
                | "register"
                | "account/passkeys"
                | "account/passkeys/authenticate/start"
                | "account/passkeys/authenticate/finish"
        ) {
            return None;
        }
        serde_urlencoded::from_str::<Self>(uri.query()?)
            .ok()?
            .native_login
    }
}

fn cookie_id(headers: &HeaderMap) -> Result<Option<&str>, sqlx::Error> {
    named_cookie(headers, COOKIE_NAME)
}

fn named_cookie<'a>(
    headers: &'a HeaderMap,
    cookie_name: &str,
) -> Result<Option<&'a str>, sqlx::Error> {
    let mut identifiers = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|v| v.trim().split_once('='))
        .filter(|(name, _)| *name == cookie_name)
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
