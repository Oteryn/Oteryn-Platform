//! Server-side browser sessions. Raw identifiers are never persisted or logged.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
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
#[derive(Default)]
struct Inner {
    record: Option<Record>,
    cookie: Option<String>,
    native_cookie: Option<String>,
}
/// Request extension shared with the response middleware. Debug omits all bearer material.
#[derive(Clone)]
pub struct BrowserSession {
    pool: PgPool,
    config: SessionConfig,
    ip: Option<IpAddr>,
    agent: String,
    incoming_cookies: HeaderMap,
    presented_hash: Option<Vec<u8>>,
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
            incoming_cookies: HeaderMap::new(),
            presented_hash: None,
            inner: Arc::new(Mutex::new(Inner::default())),
        }
    }
    async fn ensure(&self, inner: &mut Inner) -> Result<(), sqlx::Error> {
        if inner.record.is_some() {
            return Ok(());
        }
        let id = random_token()?;
        let csrf = random_token()?;
        let session_id = sqlx::query_scalar(
            "WITH carried AS (
                DELETE FROM web_session_cookie_history
                WHERE id_hash=$7 AND data IS NOT NULL AND expires_at>clock_timestamp()
                RETURNING data
             )
             INSERT INTO web_sessions
                (id_hash,csrf_token,ip,user_agent_summary,idle_expires_at,absolute_expires_at,data)
             VALUES ($1,$2,$3::text::inet,$4,now()+make_interval(secs=>$5),
                     now()+make_interval(secs=>$6),COALESCE((SELECT data FROM carried),'{}'::jsonb))
             RETURNING session_id",
        )
        .bind(hash(&id))
        .bind(&csrf)
        .bind(self.ip.map(|ip| ip.to_string()))
        .bind(&self.agent)
        .bind(f64::from(self.config.idle_seconds))
        .bind(f64::from(self.config.absolute_seconds))
        .bind(&self.presented_hash)
        .fetch_one(&self.pool)
        .await?;
        inner.cookie = Some(cookie(&id));
        inner.record = Some(Record {
            session_id,
            id,
            csrf,
            account_id: None,
        });
        Ok(())
    }

    /// Revoke the exact request session without sending a cookie that could
    /// overwrite a later sign-in. Optional data is handed to the next form GET
    /// using the old cookie only as a lookup key, never as authorization.
    pub async fn retire(&self, data: Option<serde_json::Value>) -> Result<(), sqlx::Error> {
        let mut inner = self.inner.lock().await;
        inner.cookie = None;
        let Some(record) = inner.record.take() else {
            return Ok(());
        };
        let id_hash = hash(&record.id);
        let browser_hash = self.presented_hash.as_ref().unwrap_or(&id_hash);
        sqlx::query(
            "WITH revoked AS (DELETE FROM web_sessions WHERE id_hash=$1 RETURNING session_id)
             INSERT INTO web_session_cookie_history (id_hash,data,expires_at)
             SELECT $5,$3,clock_timestamp()+make_interval(secs=>$4)
             WHERE $3::jsonb IS NOT NULL AND (EXISTS(SELECT FROM revoked) OR ($5=$1 AND NOT EXISTS(
                 SELECT FROM web_sessions WHERE session_id=$2 AND id_hash<>$1
             )))
             ON CONFLICT (id_hash) DO UPDATE SET successor_id=NULL,data=EXCLUDED.data,expires_at=EXCLUDED.expires_at
             WHERE web_session_cookie_history.successor_id=$2 AND EXISTS(SELECT FROM revoked)",
        )
        .bind(&id_hash)
        .bind(record.session_id)
        .bind(data)
        .bind(f64::from(self.config.idle_seconds.min(self.config.absolute_seconds)))
        .bind(browser_hash)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn retire_with<T: Serialize>(
        &self,
        key: SessionKey<T>,
        value: T,
    ) -> Result<(), sqlx::Error> {
        let mut data = serde_json::Map::new();
        data.insert(
            key.name.to_owned(),
            serde_json::to_value(value).map_err(|error| sqlx::Error::Encode(Box::new(error)))?,
        );
        self.retire(Some(data.into())).await
    }

    async fn superseded(&self) -> Result<bool, sqlx::Error> {
        let Some(presented_hash) = &self.presented_hash else {
            return Ok(false);
        };
        sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT FROM web_session_cookie_history h JOIN web_sessions s ON s.session_id=h.successor_id
                WHERE h.id_hash=$1 AND h.expires_at>clock_timestamp()
                  AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()
             )",
        )
        .bind(presented_hash)
        .fetch_one(&self.pool)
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
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
            .bind(account)
            .execute(&mut *connection)
            .await?;
        oteryn_db::live_browser_session(connection, account, &hash).await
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
    /// Store each validated request. A first visit or step-up uses a separate,
    /// short-lived proof so its response cannot replace the browser session cookie.
    pub(crate) async fn store_native_login(
        &self,
        id: Uuid,
        target: &str,
        step_up: Option<Uuid>,
    ) -> Result<(), sqlx::Error> {
        let mut inner = self.inner.lock().await;
        // A step-up can outlive a concurrent revocation of the authenticated
        // row. Keep its request on a separate guest row and issue only the
        // continuation proof. The browser's authentication cookie is unchanged.
        let mut detached = Inner::default();
        let pending = if step_up.is_some() || inner.record.is_none() {
            &mut detached
        } else {
            &mut inner
        };
        self.ensure(pending).await?;
        let record = pending.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
        let proof = pending.cookie.is_some().then(random_token).transpose()?;
        let attempt = serde_json::json!({
            "id": id, "target": target, "step_up": step_up,
            "proof": proof.as_ref().map(|raw| proof_digest(raw)),
        });
        let changed = sqlx::query(
            "UPDATE web_sessions SET data=data || jsonb_build_object(
                'native_login_attempts', jsonb_path_query_array(
                    jsonb_build_array($3::jsonb || jsonb_build_object(
                        'proof_expires', clock_timestamp() + interval '5 minutes'))
                    || COALESCE(data->'native_login_attempts', '[]'::jsonb), '$[0 to 7]'
                ),
                'native_oauth_return', CASE
                    WHEN $4::uuid IS NULL AND NOT data ? 'native_login_attempts'
                        THEN COALESCE(data->>'native_oauth_return', $2)
                    ELSE data->>'native_oauth_return'
                END,
                'oauth_return', CASE
                    WHEN data->>'oauth_return' IS NOT NULL
                         AND NOT starts_with(data->>'oauth_return', '/oauth/authorize?')
                         AND NOT starts_with(data->>'oauth_return', '/oauth/challenge?')
                        THEN data->'oauth_return'
                    WHEN $4::uuid IS NULL AND NOT data ? 'native_login_attempts'
                         AND (data->>'oauth_return' IS NULL OR data->>'oauth_return'=$2)
                        THEN to_jsonb($2::text)
                    ELSE NULL
                END
             ), updated_at=clock_timestamp()
             WHERE id_hash=$1 AND account_id IS NULL
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(hash(&record.id))
        .bind(target)
        .bind(attempt)
        .bind(step_up)
        .execute(&self.pool)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(sqlx::Error::RowNotFound);
        }
        if let Some(proof) = proof {
            let session_id = record.session_id;
            inner.native_cookie = Some(format!(
                "{}={}.{}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=300",
                native_cookie_name(id),
                session_id,
                proof
            ));
        }
        Ok(())
    }

    async fn native_login(&self, id: Uuid) -> Result<Option<NativeLogin>, sqlx::Error> {
        let token_hash = self.inner.lock().await.record.as_ref().map(|r| hash(&r.id));
        let id_text = id.to_string();
        if let Some(token_hash) = token_hash {
            let attempt = sqlx::query_scalar::<_, sqlx::types::Json<NativeLogin>>(
                "SELECT attempt FROM web_sessions,
                     jsonb_array_elements(data->'native_login_attempts') AS attempt
                 WHERE id_hash=$1 AND attempt->>'id'=$2
                    AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
            )
            .bind(token_hash)
            .bind(&id_text)
            .fetch_optional(&self.pool)
            .await?;
            if let Some(attempt) = attempt {
                return Ok(Some(attempt.0));
            }
        }
        let cookie = native_cookie_name(id);
        let mut values = cookies(&self.incoming_cookies)
            .filter_map(|(name, value)| (name == cookie).then_some(value));
        let Some((session_id, proof)) = values.next().and_then(|value| value.split_once('.'))
        else {
            return Ok(None);
        };
        let Ok(session_id) = Uuid::parse_str(session_id) else {
            return Ok(None);
        };
        if !valid_id(proof) || values.next().is_some() {
            return Ok(None);
        }
        // This proof selects only an authorization request. It never resolves
        // the anonymous row as the browser's session or supplies its CSRF token.
        let attempt = sqlx::query_scalar::<_, sqlx::types::Json<NativeLogin>>(
            "SELECT attempt FROM web_sessions,
                 jsonb_array_elements(data->'native_login_attempts') AS attempt
             WHERE session_id=$1 AND account_id IS NULL AND attempt->>'id'=$2
                 AND attempt->>'proof'=$3
                 AND (attempt->>'proof_expires')::timestamptz>clock_timestamp()
                 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(session_id)
        .bind(id_text)
        .bind(proof_digest(proof))
        .fetch_optional(&self.pool)
        .await?;
        Ok(attempt.map(|attempt| attempt.0))
    }

    /// Bind the selected authorization to the account created by this signup.
    /// The account and its verification email commit with the binding.
    pub(crate) async fn record_native_signup(
        &self,
        conn: &mut sqlx::PgConnection,
        account: Uuid,
        target: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        let Some(target) = target else {
            return Ok(());
        };
        let token_hash = self
            .inner
            .lock()
            .await
            .record
            .as_ref()
            .map(|r| hash(&r.id))
            .ok_or(sqlx::Error::RowNotFound)?;
        let changed = sqlx::query(
            "UPDATE web_sessions SET data=jsonb_set(data, '{native_signups}',
                 jsonb_path_query_array(
                     jsonb_build_array(jsonb_build_object('account',$2::uuid,'target',$3::text))
                     || COALESCE(data->'native_signups', '[]'::jsonb), '$[0 to 7]'))
             WHERE id_hash=$1 AND account_id IS NULL
                AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(token_hash)
        .bind(account)
        .bind(target)
        .execute(conn)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(sqlx::Error::RowNotFound);
        }
        Ok(())
    }

    pub async fn checked_native_login(&self, id: Uuid) -> Result<NativeLogin, StatusCode> {
        self.native_login(id)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .filter(|attempt| oteryn_identity::login::authorize_return(&attempt.target))
            .ok_or(StatusCode::BAD_REQUEST)
    }

    pub async fn take_signed_in_return(&self, prefix: &str) -> Result<Option<String>, sqlx::Error> {
        let inner = self.inner.lock().await;
        let Some(record) = &inner.record else {
            return Ok(None);
        };
        sqlx::query_scalar(
            "WITH pending AS MATERIALIZED (
                SELECT data->>'oauth_return' AS target FROM web_sessions
                WHERE id_hash=$1 AND account_id IS NOT NULL FOR UPDATE
             )
             UPDATE web_sessions SET data=data-'oauth_return', updated_at=clock_timestamp()
             FROM pending WHERE id_hash=$1
                AND starts_with(pending.target, $2)
                AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
             RETURNING pending.target",
        )
        .bind(hash(&record.id))
        .bind(prefix)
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

    /// Clear only compatibility slots that refer to the completed attempt.
    pub async fn clear_native_login_return(&self, target: &str) -> Result<(), sqlx::Error> {
        let inner = self.inner.lock().await;
        let Some(record) = &inner.record else {
            return Ok(());
        };
        sqlx::query(
            "UPDATE web_sessions SET data=data - array_remove(ARRAY[
                CASE WHEN data->>'oauth_return'=$2 THEN 'oauth_return' END,
                CASE WHEN data->>'native_oauth_return'=$2 THEN 'native_oauth_return' END
             ], NULL)
             WHERE id_hash=$1 AND (data->>'oauth_return'=$2 OR data->>'native_oauth_return'=$2)",
        )
        .bind(hash(&record.id))
        .bind(target)
        .execute(&self.pool)
        .await?;
        Ok(())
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

#[derive(serde::Deserialize)]
pub struct NativeLogin {
    pub target: String,
    pub step_up: Option<Uuid>,
}

impl std::fmt::Debug for NativeLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeLogin([redacted])")
    }
}

fn proof_digest(raw: &str) -> String {
    format!("{:x}", Sha256::digest(raw.as_bytes()))
}

/// Replace the cookie, CSRF token and data together when beginning MFA.
pub async fn rotate_for_mfa(
    session: &BrowserSession,
    data: serde_json::Map<String, serde_json::Value>,
    step_up: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    let mut inner = session.inner.lock().await;
    session.ensure(&mut inner).await?;
    let record = inner.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
    if record.account_id.is_some() && record.account_id != step_up {
        return Err(sqlx::Error::RowNotFound);
    }
    let id = random_token()?;
    let csrf = random_token()?;
    let changed = sqlx::query(
        "UPDATE web_sessions SET id_hash=$2,csrf_token=$3,
             data=jsonb_strip_nulls(jsonb_build_object(
                 'native_login_attempts', data->'native_login_attempts',
                 'native_signups', data->'native_signups',
                 'oauth_return', COALESCE(data->>'oauth_return', $4::jsonb->>'mfa_native_return'),
                 'native_oauth_return', data->'native_oauth_return')) || $4,
             account_id=NULL, authorization_generation=NULL, sudo_until=NULL,
             updated_at=clock_timestamp()
         WHERE id_hash=$1 AND account_id IS NOT DISTINCT FROM $5
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
    )
    .bind(hash(&record.id))
    .bind(hash(&id))
    .bind(&csrf)
    .bind(sqlx::types::Json(data))
    .bind(record.account_id)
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
    /// Rotates an anonymous session in place and clears its prior data.
    ResetAnonymous,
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
             sudo_until=NULL, data=(previous.data-'mfa_pending'-'mfa_step_up_pending'-'identity.staff_return'-'mfa_native_return'-'mfa_return'-'mfa_return_source')
                 || jsonb_build_object('mfa_grant',$6::text)
                 || CASE WHEN previous.data->>'mfa_step_up_pending'=$2
                         THEN jsonb_build_object('mfa_step_up_completed',true) ELSE '{}'::jsonb END,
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
    replace_legacy_session: bool,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, sqlx::Error> {
    let mut inner = session.inner.lock().await;
    let Some(record) = &inner.record else {
        return Ok(None);
    };
    if record.account_id.is_some_and(|id| id != verified_account) {
        return Ok(None);
    }
    if record.account_id.is_none() || replace_legacy_session {
        let id = random_token()?;
        let csrf = random_token()?;
        let previous: Option<(Uuid, sqlx::types::Json<serde_json::Map<String, serde_json::Value>>)> =
            sqlx::query_as(
                "WITH revoked AS (
                     DELETE FROM web_sessions WHERE id_hash=$1 AND account_id IS NOT DISTINCT FROM $8
                       AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
                     RETURNING CASE WHEN account_id IS NULL THEN data
                         ELSE jsonb_strip_nulls(jsonb_build_object('referral.code', data->'referral.code')) END AS data,
                         absolute_expires_at
                 ), replacement AS (
                     INSERT INTO web_sessions
                         (id_hash,csrf_token,ip,user_agent_summary,idle_expires_at,absolute_expires_at)
                     SELECT $2,$3,$4::text::inet,$5,now()+make_interval(secs=>$6),now()+make_interval(secs=>$7)
                     WHERE EXISTS (SELECT FROM revoked) OR ($8 IS NOT NULL AND NOT EXISTS (
                         SELECT FROM web_sessions WHERE session_id=$9
                     ) AND NOT EXISTS (
                         SELECT FROM web_session_cookie_history WHERE id_hash=$1
                     ))
                     RETURNING session_id
                 ), history AS (
                     INSERT INTO web_session_cookie_history (id_hash,successor_id,expires_at)
                     SELECT $1,replacement.session_id,COALESCE((SELECT absolute_expires_at FROM revoked),now()+make_interval(secs=>$7))
                     FROM replacement
                     RETURNING successor_id
                 )
                 SELECT history.successor_id,COALESCE((SELECT data FROM revoked),'{}'::jsonb) FROM history",
            )
            .bind(hash(&record.id))
            .bind(hash(&id))
            .bind(&csrf)
            .bind(session.ip.map(|ip| ip.to_string()))
            .bind(&session.agent)
            .bind(f64::from(session.config.idle_seconds))
            .bind(f64::from(session.config.absolute_seconds))
            .bind(record.account_id)
            .bind(record.session_id)
            .fetch_optional(&session.pool)
            .await?;
        let Some((session_id, previous)) = previous else {
            return Ok(None);
        };
        inner.record = Some(Record {
            session_id,
            id: id.clone(),
            csrf,
            account_id: None,
        });
        inner.cookie = Some(cookie(&id));
        return Ok(Some(previous.0));
    }
    let deleted =
        sqlx::query_scalar::<_, sqlx::types::Json<serde_json::Map<String, serde_json::Value>>>(
            "DELETE FROM web_sessions WHERE id_hash=$1 AND account_id=$2
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
         RETURNING jsonb_strip_nulls(jsonb_build_object('referral.code', data->'referral.code'))",
        )
        .bind(hash(&record.id))
        .bind(verified_account)
        .fetch_optional(&session.pool)
        .await?;
    // Verification can already have revoked the session when it activated the
    // account. An existing row with the stable ID means the session survived.
    if deleted.is_none()
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE session_id=$1)",
        )
        .bind(record.session_id)
        .fetch_one(&session.pool)
        .await?
    {
        return Ok(None);
    }
    inner.record = None;
    Ok(Some(deleted.map(|data| data.0).unwrap_or_default()))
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
        sqlx::query("UPDATE web_sessions SET id_hash=$2,csrf_token=$3,account_id=$4,sudo_until=$5,authorization_generation=$6,updated_at=clock_timestamp(),ip=$7::text::inet,user_agent_summary=$8 WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()")
            .bind(hash(&previous_id)).bind(hash(&id)).bind(&csrf).bind(account).bind(sudo).bind(generation).bind(session.ip.map(|ip| ip.to_string())).bind(&session.agent).execute(&mut *tx).await?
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

#[derive(Clone, Copy)]
pub(crate) struct SupersededVerification;

pub(crate) fn session_changed(english: bool) -> Response {
    let notice = if english {
        "Your session changed. Reload this page to continue."
    } else {
        "Sesja się zmieniła. Odśwież stronę, aby kontynuować."
    };
    (
        StatusCode::CONFLICT,
        [(header::CACHE_CONTROL, "private, no-store")],
        notice,
    )
        .into_response()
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
    let form_read = matches!(*request.method(), Method::GET | Method::HEAD);
    match run(&layer, &mut request, refresh).await {
        Ok(session) => {
            if session.presented_hash.is_some() && session.existing_csrf_token().await.is_none() {
                let status = if !refresh {
                    Some(StatusCode::NO_CONTENT)
                } else if form_read {
                    match session.superseded().await {
                        Ok(true) if crate::verify::is_verification_path(request.uri().path()) => {
                            request.extensions_mut().insert(SupersededVerification);
                            None
                        }
                        Ok(true) => Some(StatusCode::CONFLICT),
                        Ok(false) => None,
                        Err(_) => Some(StatusCode::INTERNAL_SERVER_ERROR),
                    }
                } else {
                    None
                };
                if let Some(status) = status {
                    if status == StatusCode::CONFLICT {
                        return session_changed(
                            request.uri().path().starts_with("/en/")
                                || (request.uri().path() == "/oauth/authorize"
                                    && request
                                        .headers()
                                        .get(header::ACCEPT_LANGUAGE)
                                        .and_then(|value| value.to_str().ok())
                                        .and_then(|value| value.split(',').next())
                                        .is_some_and(|value| {
                                            value.trim().split(['-', ';']).next() == Some("en")
                                        })),
                        );
                    }
                    return (status, [(header::CACHE_CONTROL, "private, no-store")])
                        .into_response();
                }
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
            for cookie in [inner.cookie.take(), inner.native_cookie.take()]
                .into_iter()
                .flatten()
                .filter(|_| !failed_authentication)
            {
                if let Ok(value) = HeaderValue::from_str(&cookie) {
                    response.headers_mut().append(header::SET_COOKIE, value);
                }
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
    let mut session = BrowserSession::new(layer.pool.clone(), layer.config, ip, agent);
    for value in request.headers().get_all(header::COOKIE) {
        session
            .incoming_cookies
            .append(header::COOKIE, value.clone());
    }
    if let Some(id) = cookie_id(request.headers())? {
        let id_hash = hash(id);
        let row: Option<(Uuid, String, Option<Uuid>)> = if refresh {
            sqlx::query_as(
                "UPDATE web_sessions SET last_seen_at=now(), updated_at=now(),
                idle_expires_at=LEAST(absolute_expires_at,now()+make_interval(secs=>$2))
             WHERE id_hash=$1 AND idle_expires_at>clock_timestamp()
                AND absolute_expires_at>clock_timestamp()
             RETURNING session_id,csrf_token,account_id",
            )
            .bind(&id_hash)
            .bind(f64::from(layer.config.idle_seconds))
            .fetch_optional(&layer.pool)
            .await?
        } else {
            sqlx::query_as(
                "SELECT session_id,csrf_token,account_id FROM web_sessions
                 WHERE id_hash=$1 AND idle_expires_at>clock_timestamp()
                 AND absolute_expires_at>clock_timestamp()",
            )
            .bind(&id_hash)
            .fetch_optional(&layer.pool)
            .await?
        };
        session.presented_hash = Some(id_hash);
        if let Some((session_id, csrf, account_id)) = row {
            session.inner.lock().await.record = Some(Record {
                session_id,
                id: id.into(),
                csrf,
                account_id,
            });
        }
    }
    Ok(session)
}

fn cookies(headers: &HeaderMap) -> impl Iterator<Item = (&str, &str)> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|v| v.trim().split_once('='))
}

fn cookie_id(headers: &HeaderMap) -> Result<Option<&str>, sqlx::Error> {
    let mut identifiers = cookies(headers)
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
                break;
            }
        }
        loop {
            let deleted = sqlx::query(
                "DELETE FROM web_session_cookie_history WHERE id_hash IN (
                    SELECT id_hash FROM web_session_cookie_history WHERE expires_at<=$1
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
