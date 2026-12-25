//! Server-side browser sessions. Raw identifiers are never persisted or logged.

use axum::{
    Router,
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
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
    configured_pool_sized(database_url, oteryn_db::DEFAULT_MAX_CONNECTIONS)
}

/// [`configured_pool`] with the caller's connection limit.
pub fn configured_pool_sized(
    database_url: &str,
    max_connections: u32,
) -> Result<PgPool, sqlx::Error> {
    let pool = oteryn_db::lazy_pool_sized(database_url, max_connections)?;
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

/// Durations in seconds. Activity never extends the absolute lifetime; session creation,
/// authorized sign-in and the MFA challenge and its completion start a new one.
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
/// A guest row's `data` with a login attempt added: `$2` is its target, `$3` the
/// attempt and `$4` the account of a step-up.
macro_rules! with_login_attempt {
    () => {
        "data || jsonb_build_object(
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
             )"
    };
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
        self.ensure_in(inner, &self.pool).await
    }

    async fn ensure_in(
        &self,
        inner: &mut Inner,
        executor: impl sqlx::PgExecutor<'_>,
    ) -> Result<(), sqlx::Error> {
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
        .fetch_one(executor)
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
        drop(inner);
        let mut tx = self.pool.begin().await?;
        if record.account_id.is_some() {
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        }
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
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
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
    pub async fn existing_csrf_token(&self) -> Option<String> {
        self.inner
            .lock()
            .await
            .record
            .as_ref()
            .map(|record| record.csrf.clone())
    }
    pub(crate) async fn csrf_proof(&self) -> Option<(String, [u8; 32])> {
        self.inner
            .lock()
            .await
            .record
            .as_ref()
            .map(|r| (r.csrf.clone(), Sha256::digest(r.id.as_bytes()).into()))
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
        let attempt = login_attempt(id, target, step_up, proof.as_deref());
        let changed = sqlx::query(concat!(
            "UPDATE web_sessions SET data=",
            with_login_attempt!(),
            ", updated_at=clock_timestamp()
             WHERE id_hash=$1 AND account_id IS NULL
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        ))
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
            inner.native_cookie = Some(native_cookie(id, session_id, &proof));
        }
        Ok(())
    }

    /// [`Self::store_native_login`] for the browser's own sign-in request. A
    /// first visit gets its guest session with the request already in it, so a
    /// refused request leaves no session behind.
    pub(crate) async fn start_native_login(
        &self,
        id: Uuid,
        target: &str,
    ) -> Result<(), sqlx::Error> {
        let mut inner = self.inner.lock().await;
        if inner.record.is_some() {
            drop(inner);
            return self.store_native_login(id, target, None).await;
        }
        let token = random_token()?;
        let csrf = random_token()?;
        let proof = random_token()?;
        let session_id = sqlx::query_scalar(concat!(
            "WITH carried AS (
                DELETE FROM web_session_cookie_history
                WHERE id_hash=$10 AND data IS NOT NULL AND expires_at>clock_timestamp()
                RETURNING data
             ), guest AS (
                SELECT COALESCE((SELECT data FROM carried),'{}'::jsonb) AS data
             )
             INSERT INTO web_sessions
                (id_hash,csrf_token,ip,user_agent_summary,idle_expires_at,absolute_expires_at,data)
             SELECT $1,$5,$6::text::inet,$7,now()+make_interval(secs=>$8),
                    now()+make_interval(secs=>$9),",
            with_login_attempt!(),
            " FROM guest RETURNING session_id",
        ))
        .bind(hash(&token))
        .bind(target)
        .bind(login_attempt(id, target, None, Some(&proof)))
        .bind(None::<Uuid>)
        .bind(&csrf)
        .bind(self.ip.map(|ip| ip.to_string()))
        .bind(&self.agent)
        .bind(f64::from(self.config.idle_seconds))
        .bind(f64::from(self.config.absolute_seconds))
        .bind(&self.presented_hash)
        .fetch_one(&self.pool)
        .await?;
        inner.cookie = Some(cookie(&token));
        inner.native_cookie = Some(native_cookie(id, session_id, &proof));
        inner.record = Some(Record {
            session_id,
            id: token,
            csrf,
            account_id: None,
        });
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
        let id_hash = hash(&record.id);
        let authority_write =
            record.account_id.is_some() && key.name == oteryn_identity::mfa::SESSION_GRANT_KEY;
        let take = sqlx::query_scalar(TAKE_DATA).bind(id_hash).bind(key.name);
        let value: Option<String> = if authority_write {
            drop(inner);
            let mut tx = self.pool.begin().await?;
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
            let value = take.fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            value
        } else {
            take.fetch_optional(&self.pool).await?
        };
        decoded(value)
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
        let id_hash = hash(&record.id);
        let authority_write =
            record.account_id.is_some() && key.name == oteryn_identity::mfa::SESSION_GRANT_KEY;
        let write = sqlx::query("UPDATE web_sessions SET data=jsonb_set(data,ARRAY[$2],$3::text::jsonb), updated_at=now() WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()")
            .bind(id_hash).bind(key.name).bind(value);
        let result = if authority_write {
            drop(inner);
            let mut tx = self.pool.begin().await?;
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
            let result = write.execute(&mut *tx).await?;
            tx.commit().await?;
            result
        } else {
            write.execute(&self.pool).await?
        };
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

fn login_attempt(
    id: Uuid,
    target: &str,
    step_up: Option<Uuid>,
    proof: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": id, "target": target, "step_up": step_up,
        "proof": proof.map(proof_digest),
    })
}

fn native_cookie(id: Uuid, session_id: Uuid, proof: &str) -> String {
    format!(
        "{}={session_id}.{proof}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=300",
        native_cookie_name(id)
    )
}

fn proof_digest(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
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
    let previous_id = record.id.clone();
    let previous_account = record.account_id;
    drop(inner);
    let mut tx = session.pool.begin().await?;
    if let Some(account) = previous_account {
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(account)
            .execute(&mut *tx)
            .await?;
    }
    let mut inner = session.inner.lock().await;
    let record = inner
        .record
        .as_ref()
        .filter(|record| record.id == previous_id && record.account_id == previous_account)
        .ok_or(sqlx::Error::RowNotFound)?;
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
             updated_at=clock_timestamp(),
             idle_expires_at=clock_timestamp()+make_interval(secs=>$6),
             absolute_expires_at=clock_timestamp()+make_interval(secs=>$7)
         WHERE id_hash=$1 AND account_id IS NOT DISTINCT FROM $5
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
    )
    .bind(hash(&record.id))
    .bind(hash(&id))
    .bind(&csrf)
    .bind(sqlx::types::Json(&data))
    .bind(previous_account)
    .bind(f64::from(
        session
            .config
            .idle_seconds
            .min(session.config.absolute_seconds),
    ))
    .bind(f64::from(session.config.absolute_seconds))
    .execute(&mut *tx)
    .await?;
    let session_id = if changed.rows_affected() == 1 {
        record.session_id
    } else if previous_account.is_none() {
        // Email verification can retire the guest row while this login waits
        // for the account. Start a fresh guest only when that row is gone, not
        // when another request rotated it or it expired.
        sqlx::query_scalar(
            "INSERT INTO web_sessions
                 (id_hash,csrf_token,ip,user_agent_summary,idle_expires_at,absolute_expires_at,data)
             SELECT $1,$2,$3::text::inet,$4,now()+make_interval(secs=>$5),
                    now()+make_interval(secs=>$6),
                    jsonb_strip_nulls(jsonb_build_object('oauth_return',$7::jsonb->>'mfa_native_return')) || $7
             WHERE NOT EXISTS (SELECT 1 FROM web_sessions WHERE session_id=$8)
             RETURNING session_id",
        )
        .bind(hash(&id))
        .bind(&csrf)
        .bind(session.ip.map(|ip| ip.to_string()))
        .bind(&session.agent)
        .bind(f64::from(session.config.idle_seconds))
        .bind(f64::from(session.config.absolute_seconds))
        .bind(sqlx::types::Json(data))
        .bind(record.session_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?
    } else {
        return Err(sqlx::Error::RowNotFound);
    };
    inner
        .commit_rotation(
            &session.pool,
            tx,
            CommittedRotation {
                session_id,
                id,
                csrf,
                account: None,
            },
        )
        .await
}

/// Every authentication boundary uses this single function. Logout deletes the row;
/// sudo and reissue replace the identifier and CSRF token atomically without extending
/// lifetime; an authorized sign-in, an MFA challenge and its completion start a new one.
#[derive(Debug, Clone, Copy)]
pub enum PrivilegeChange {
    Login(Uuid),
    AuthorizedLogin(Uuid, i64),
    Logout,
    /// Clears the browser cookie unless the resolved row now has a replacement token.
    LogoutUnlessRotated,
    Sudo(OffsetDateTime),
    /// Replaces the identifier and CSRF token without changing the account or
    /// granting anything. Only this rotation lets a lost cookie recover.
    Reissue,
    /// Like [`Self::Reissue`], for a rotation that a privilege grant follows.
    /// The previous cookie never recovers it.
    ReissueBeforeGrant,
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
impl CommittedRotation {
    /// The CSRF token of the rotated session, for a response that continues
    /// a browser ceremony on it.
    pub fn csrf(&self) -> &str {
        &self.csrf
    }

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

/// The caller acquires the delivery authority writer prefix before the account
/// lock used to validate the MFA factor.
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
             sudo_until=NULL, data=(previous.data-'mfa_pending'-'mfa_step_up_pending'-'identity.staff_return'
                 -'identity.staff_challenge_return'-'identity.shared_staff_challenge_return'
                 -'mfa_native_return'-'mfa_return'-'mfa_return_source')
                 || jsonb_build_object('mfa_grant',$6::text)
                 || CASE WHEN previous.data->>'mfa_step_up_pending'=$2
                         THEN jsonb_build_object('mfa_step_up_completed',true) ELSE '{}'::jsonb END,
             updated_at=clock_timestamp(), ip=$7::text::inet, user_agent_summary=$8,
             idle_expires_at=clock_timestamp()+make_interval(secs=>$9),
             absolute_expires_at=clock_timestamp()+make_interval(secs=>$10)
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
    .bind(f64::from(session.config.idle_seconds.min(session.config.absolute_seconds)))
    .bind(f64::from(session.config.absolute_seconds))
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

/// Sign the request's guest session in on the caller's transaction, removing
/// `clear_keys` from its data. Verification can delete the guest row after the
/// request passed CSRF, so a deleted row is replaced by a fresh authenticated
/// one; a surviving row with another token was rotated by a competing request.
pub async fn rotate_guest_login_in_transaction(
    session: &BrowserSession,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account: Uuid,
    generation: i64,
    clear_keys: &[&str],
) -> Result<CommittedRotation, sqlx::Error> {
    let inner = session.inner.lock().await;
    let record = inner
        .record
        .as_ref()
        .filter(|record| record.account_id.is_none())
        .ok_or(sqlx::Error::RowNotFound)?;
    let id = random_token()?;
    let csrf = random_token()?;
    let changed = sqlx::query(
        "UPDATE web_sessions SET id_hash=$2,csrf_token=$3,account_id=$4,
             authorization_generation=$5,data=data-$6::text[],sudo_until=NULL,
             updated_at=clock_timestamp(),ip=$8::text::inet,user_agent_summary=$9
         WHERE id_hash=$1 AND account_id IS NULL AND csrf_token=$7
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
    )
    .bind(hash(&record.id))
    .bind(hash(&id))
    .bind(&csrf)
    .bind(account)
    .bind(generation)
    .bind(clear_keys)
    .bind(&record.csrf)
    .bind(session.ip.map(|ip| ip.to_string()))
    .bind(&session.agent)
    .execute(&mut **tx)
    .await?;
    let session_id = if changed.rows_affected() == 1 {
        record.session_id
    } else {
        sqlx::query_scalar(
            "INSERT INTO web_sessions
                 (id_hash,csrf_token,account_id,authorization_generation,ip,
                  user_agent_summary,idle_expires_at,absolute_expires_at)
             SELECT $1,$2,$3,$4,$5::text::inet,$6,
                 now()+make_interval(secs=>$7),now()+make_interval(secs=>$8)
             WHERE NOT EXISTS (SELECT 1 FROM web_sessions WHERE session_id=$9)
             RETURNING session_id",
        )
        .bind(hash(&id))
        .bind(&csrf)
        .bind(account)
        .bind(generation)
        .bind(session.ip.map(|ip| ip.to_string()))
        .bind(&session.agent)
        .bind(f64::from(session.config.idle_seconds))
        .bind(f64::from(session.config.absolute_seconds))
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

pub async fn rotate_in_transaction(
    session: &BrowserSession,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    until: impl Into<Option<OffsetDateTime>>,
) -> Result<CommittedRotation, sqlx::Error> {
    let inner = session.inner.lock().await;
    let record = inner.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
    let account = record.account_id.ok_or(sqlx::Error::RowNotFound)?;
    reissue_in_transaction(tx, account, &hash(&record.id), until.into()).await
}

/// Reissue a locked authenticated session and retain its validated session data.
/// The caller acquires the delivery authority writer prefix before account or
/// session locks.
/// A missing sudo deadline clears prior step-up authority.
pub async fn reissue_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account: Uuid,
    previous_hash: &[u8],
    sudo_until: Option<OffsetDateTime>,
) -> Result<CommittedRotation, sqlx::Error> {
    let id = random_token()?;
    let csrf = random_token()?;
    let session_id = sqlx::query_scalar(
        "UPDATE web_sessions SET id_hash=$2,csrf_token=$3,sudo_until=$4,updated_at=clock_timestamp()
         WHERE id_hash=$1 AND account_id=$5 AND idle_expires_at>clock_timestamp()
         AND absolute_expires_at>clock_timestamp() RETURNING session_id",
    )
    .bind(previous_hash)
    .bind(hash(&id))
    .bind(&csrf)
    .bind(sudo_until)
    .bind(account)
    .fetch_one(&mut **tx)
    .await?;
    Ok(CommittedRotation {
        session_id,
        id,
        csrf,
        account: Some(account),
    })
}

pub async fn apply_rotation(session: &BrowserSession, rotation: CommittedRotation) {
    session.inner.lock().await.apply(rotation);
}
/// Deliver the prepared cookie only after commit or confirmation of its exact hash.
pub async fn commit_rotation(
    session: &BrowserSession,
    tx: sqlx::Transaction<'_, sqlx::Postgres>,
    rotation: CommittedRotation,
) -> Result<(), sqlx::Error> {
    session
        .inner
        .lock()
        .await
        .commit_rotation(&session.pool, tx, rotation)
        .await
}

impl Inner {
    async fn commit_rotation(
        &mut self,
        pool: &PgPool,
        tx: sqlx::Transaction<'_, sqlx::Postgres>,
        rotation: CommittedRotation,
    ) -> Result<(), sqlx::Error> {
        if let Err(error) = tx.commit().await {
            let Some(mut connection) = oteryn_db::reconnected(pool, &error).await else {
                return Err(error);
            };
            let confirmed = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE id_hash=$1 AND session_id=$2)",
            )
            .bind(rotation.identity_hash())
            .bind(rotation.session_id)
            .fetch_one(&mut *connection)
            .await;
            if !matches!(confirmed, Ok(true)) {
                return Err(error);
            }
        }
        self.apply(rotation);
        Ok(())
    }

    fn apply(&mut self, rotation: CommittedRotation) {
        self.cookie = Some(cookie(&rotation.id));
        self.record = Some(Record {
            session_id: rotation.session_id,
            id: rotation.id,
            csrf: rotation.csrf,
            account_id: rotation.account,
        });
    }
}

/// Atomically read and remove a continuation of the session `id_hash`, so only
/// one request can use it.
pub async fn take_data<T: DeserializeOwned>(
    connection: &mut sqlx::PgConnection,
    id_hash: &[u8],
    key: SessionKey<T>,
) -> Result<Option<T>, sqlx::Error> {
    let value: Option<String> = sqlx::query_scalar(TAKE_DATA)
        .bind(id_hash)
        .bind(key.name)
        .fetch_optional(connection)
        .await?;
    decoded(value)
}

const TAKE_DATA: &str = "WITH previous AS (
         SELECT data->$2 AS value FROM web_sessions WHERE id_hash=$1
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
           AND jsonb_exists(data,$2) FOR UPDATE
     )
     UPDATE web_sessions SET data=data-$2,updated_at=clock_timestamp()
     FROM previous WHERE id_hash=$1 RETURNING previous.value::text";

fn decoded<T: DeserializeOwned>(value: Option<String>) -> Result<Option<T>, sqlx::Error> {
    value
        .map(|v| serde_json::from_str(&v).map_err(|e| sqlx::Error::Decode(Box::new(e))))
        .transpose()
}

/// Clear only the compatibility slots of the session `id_hash` that refer to
/// the completed attempt.
pub async fn clear_native_login_return(
    connection: &mut sqlx::PgConnection,
    id_hash: &[u8],
    target: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE web_sessions SET data=data - array_remove(ARRAY[
            CASE WHEN data->>'oauth_return'=$2 THEN 'oauth_return' END,
            CASE WHEN data->>'native_oauth_return'=$2 THEN 'native_oauth_return' END
         ], NULL)
         WHERE id_hash=$1 AND (data->>'oauth_return'=$2 OR data->>'native_oauth_return'=$2)",
    )
    .bind(id_hash)
    .bind(target)
    .execute(connection)
    .await?;
    Ok(())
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

    /// Lock this request's anonymous session row and return when it stops
    /// being usable. `None` when the row is signed in, expired or replaced.
    pub async fn anonymous_deadline_in(
        &self,
        connection: &mut sqlx::PgConnection,
    ) -> Result<Option<OffsetDateTime>, sqlx::Error> {
        let Some(hash) = self.identity_hash().await else {
            return Ok(None);
        };
        sqlx::query_scalar(
            "WITH locked AS MATERIALIZED (
                SELECT least(idle_expires_at,absolute_expires_at) AS deadline, account_id
                FROM web_sessions WHERE id_hash=$1 FOR UPDATE
             )
             SELECT deadline FROM locked
             WHERE account_id IS NULL AND deadline>clock_timestamp()",
        )
        .bind(hash)
        .fetch_optional(connection)
        .await
    }

    /// Give a live anonymous session a new identifier, CSRF token and idle
    /// lifetime for a ceremony of `window_seconds`. Its data never outlives the
    /// original absolute deadline. When that deadline still covers the window,
    /// the data and deadline stay and the idle lifetime ends no later than it.
    /// When it does not, a session without sign-in continuation restarts empty
    /// with a full lifetime, and one with continuation is left unchanged so its
    /// ceremony ends with it. `None` when the row is signed in, expired or
    /// replaced. Apply a rotation after the commit.
    pub async fn renew_anonymous_in(
        &self,
        connection: &mut sqlx::PgConnection,
        window_seconds: u32,
    ) -> Result<Option<AnonymousRenewal>, sqlx::Error> {
        let Some(previous) = self.identity_hash().await else {
            return Ok(None);
        };
        let state: Option<(bool, bool)> = sqlx::query_as(
            "SELECT absolute_expires_at>=clock_timestamp()+make_interval(secs=>$2),
                    data ?| array['native_login_attempts','native_signups','oauth_return','native_oauth_return']
             FROM web_sessions
             WHERE id_hash=$1 AND account_id IS NULL
                AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
             FOR UPDATE",
        )
        .bind(&previous)
        .bind(f64::from(window_seconds))
        .fetch_optional(&mut *connection)
        .await?;
        let Some((covered, continuation)) = state else {
            return Ok(None);
        };
        if !covered && continuation {
            return Ok(Some(AnonymousRenewal::Unchanged));
        }
        let id = random_token()?;
        let csrf = random_token()?;
        let row: Option<(Uuid, OffsetDateTime)> = sqlx::query_as(
            "UPDATE web_sessions SET id_hash=$2,csrf_token=$3,updated_at=clock_timestamp(),
                idle_expires_at=CASE WHEN $6 THEN least(clock_timestamp()+make_interval(secs=>$4),absolute_expires_at)
                          ELSE clock_timestamp()+make_interval(secs=>$4) END,
                data=CASE WHEN $6 THEN data ELSE '{}'::jsonb END,
                absolute_expires_at=CASE WHEN $6 THEN absolute_expires_at
                          ELSE clock_timestamp()+make_interval(secs=>$5) END
             WHERE id_hash=$1 AND account_id IS NULL
                AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
             RETURNING session_id,least(idle_expires_at,absolute_expires_at)",
        )
        .bind(previous)
        .bind(hash(&id))
        .bind(&csrf)
        .bind(f64::from(
            self.config.idle_seconds.min(self.config.absolute_seconds),
        ))
        .bind(f64::from(self.config.absolute_seconds))
        .bind(covered)
        .fetch_optional(connection)
        .await?;
        Ok(row.map(|(session_id, deadline)| {
            AnonymousRenewal::Renewed(
                CommittedRotation {
                    session_id,
                    id,
                    csrf,
                    account: None,
                },
                deadline,
            )
        }))
    }
}

/// The result of renewing a live anonymous session for a ceremony.
#[derive(Debug)]
pub enum AnonymousRenewal {
    /// A new identity, to apply after the commit, and when it stops being usable.
    Renewed(CommittedRotation, OffsetDateTime),
    /// Renewal would drop sign-in continuation; the session is unchanged.
    Unchanged,
}
/// Clear request-local identity after the caller has durably revoked its session.
pub async fn clear_revoked_session(session: &BrowserSession) {
    let mut inner = session.inner.lock().await;
    expire_cookie(&mut inner);
}

/// Reset only the browser token that authorized verification. A concurrent
/// sign-in rotates that token, so its session and response cookie take precedence.
pub(crate) async fn logout_for_verification(
    session: &BrowserSession,
    verified_account: Uuid,
    replace_legacy_session: bool,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, sqlx::Error> {
    let inner = session.inner.lock().await;
    let Some(record) = &inner.record else {
        return Ok(None);
    };
    if record.account_id.is_some_and(|id| id != verified_account) {
        return Ok(None);
    }
    let previous_id = record.id.clone();
    let previous_account = record.account_id;
    drop(inner);
    let mut tx = session.pool.begin().await?;
    if previous_account.is_some() {
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
    }
    let mut inner = session.inner.lock().await;
    let Some(record) = inner
        .record
        .as_ref()
        .filter(|record| record.id == previous_id && record.account_id == previous_account)
    else {
        return Ok(None);
    };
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
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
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
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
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
    if matches!(
        change,
        PrivilegeChange::Logout | PrivilegeChange::LogoutUnlessRotated
    ) {
        let mut inner = session.inner.lock().await;
        // Revoke the token this request resolved. Keep its cookie on a storage
        // error so the browser can retry the same revocation.
        if let Some(previous) = &inner.record {
            let previous_hash = hash(&previous.id);
            let previous_session = previous.session_id;
            let previous_account = previous.account_id;
            drop(inner);
            let mut tx = session.pool.begin().await?;
            if let Some(account) = previous_account {
                oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
                sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
                    .bind(account)
                    .execute(&mut *tx)
                    .await?;
            }
            inner = session.inner.lock().await;
            if !inner.record.as_ref().is_some_and(|current| {
                current.session_id == previous_session && hash(&current.id) == previous_hash
            }) {
                return Err(sqlx::Error::RowNotFound);
            }
            let deleted = sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
                .bind(&previous_hash)
                .execute(&mut *tx)
                .await?;
            // A fresh snapshot sees a rotation that committed while DELETE waited.
            if matches!(change, PrivilegeChange::LogoutUnlessRotated)
                && deleted.rows_affected() == 0
            {
                let replaced = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE session_id=$1 AND id_hash<>$2)",
                )
                .bind(previous_session)
                .bind(previous_hash)
                .fetch_one(&mut *tx)
                .await?;
                if replaced {
                    return Err(sqlx::Error::RowNotFound);
                }
            }
            tx.commit().await?;
        }
        inner.record = None;
        inner.cookie = Some(format!(
            "{COOKIE_NAME}=; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"
        ));
        return Ok(());
    }
    let (tx, mut inner, rotation) =
        prepare_rotation(session, change, &serde_json::Map::new(), None).await?;
    inner.commit_rotation(&session.pool, tx, rotation).await
}

type PooledConnection = sqlx::pool::PoolConnection<sqlx::Postgres>;
type OpenTransaction = sqlx::Transaction<'static, sqlx::Postgres>;

/// Sign the session in as [`rotate`] does for [`PrivilegeChange::AuthorizedLogin`]
/// and merge `data` into its session data. The returned transaction still holds
/// the account and session rows. Commit it with the rest of the sign-in, then
/// call [`apply_rotation`]; a rollback leaves the browser's session as it was.
pub async fn begin_sign_in(
    session: &BrowserSession,
    account: Uuid,
    generation: i64,
    data: &serde_json::Map<String, serde_json::Value>,
    connection: Option<PooledConnection>,
) -> Result<(OpenTransaction, CommittedRotation), sqlx::Error> {
    let change = PrivilegeChange::AuthorizedLogin(account, generation);
    let (tx, request_memory, rotation) =
        prepare_rotation(session, change, data, connection).await?;
    drop(request_memory);
    Ok((tx, rotation))
}

/// Every [`rotate`] except sign-out, up to its commit. `data` is merged into the
/// session data of an authorized sign-in.
async fn prepare_rotation<'a>(
    session: &'a BrowserSession,
    change: PrivilegeChange,
    data: &serde_json::Map<String, serde_json::Value>,
    mut connection: Option<PooledConnection>,
) -> Result<
    (
        OpenTransaction,
        tokio::sync::MutexGuard<'a, Inner>,
        CommittedRotation,
    ),
    sqlx::Error,
> {
    let mut inner = session.inner.lock().await;
    if let Some(live) = connection.as_mut() {
        session.ensure_in(&mut inner, &mut **live).await?;
    } else {
        session.ensure(&mut inner).await?;
    }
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
    // Signing in on an anonymous session revokes no authority, so those
    // sign-ins share the ingress fence. Every other change stays exclusive.
    let mut shared =
        matches!(change, PrivilegeChange::AuthorizedLogin(..)) && previous_account.is_none();
    let mut replaced = previous_account;
    let (mut tx, inner) = loop {
        let mut tx = match connection.take() {
            Some(live) => sqlx::Transaction::begin(live, None).await?,
            None => session.pool.begin().await?,
        };
        oteryn_db::mutation_budget(&mut tx).await?;
        let accounts: Vec<Uuid> = replaced.into_iter().chain(account).collect();
        if shared {
            oteryn_db::admin_delivery::lock_anonymous_sign_in(&mut tx).await?;
        } else if !accounts.is_empty() {
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        }
        sqlx::query("SELECT id FROM accounts WHERE id=ANY($1) ORDER BY id FOR UPDATE")
            .bind(&accounts)
            .execute(&mut *tx)
            .await?;
        let inner = session.inner.lock().await;
        if !inner.record.as_ref().is_some_and(|current| {
            current.id == previous_id && current.account_id == previous_account
        }) {
            return Err(sqlx::Error::RowNotFound);
        }
        if !shared {
            break (tx, inner);
        }
        // Request memory was read before the locks. The locked row decides
        // whether this sign-in replaces an account, or binds a referral, which
        // locks a second account.
        let row: Option<(Option<Uuid>, bool)> = sqlx::query_as(
            "SELECT account_id, data ? 'referral.code' FROM web_sessions
             WHERE id_hash=$1 FOR UPDATE",
        )
        .bind(hash(&previous_id))
        .fetch_optional(&mut *tx)
        .await?;
        match row {
            Some((owner, referral)) if owner.is_some() || referral => {
                // Never ask for the exclusive fence while holding the shared one.
                drop(inner);
                tx.rollback().await?;
                replaced = owner;
                shared = false;
            }
            _ => break (tx, inner),
        }
    };
    if matches!(change, PrivilegeChange::Reissue) {
        allow_rotation_recovery(&mut tx).await?;
    }
    let id = random_token()?;
    let csrf = random_token()?;
    let result = if let PrivilegeChange::AuthorizedLogin(_, generation) = change {
        // Lock the old token before sampling the clock. A session that expired
        // while waiting for the lock must not acquire a fresh lifetime.
        sqlx::query(
            "WITH locked AS MATERIALIZED (
                 SELECT id_hash, idle_expires_at, absolute_expires_at
                 FROM web_sessions WHERE id_hash=$1 FOR UPDATE
             ), rotation AS MATERIALIZED (
                 SELECT id_hash, idle_expires_at, absolute_expires_at,
                        clock_timestamp() AS rotated_at FROM locked
             )
             UPDATE web_sessions AS s
             SET id_hash=$2, csrf_token=$3, account_id=$4, sudo_until=$5,
                 data=s.data||$11, authorization_generation=$6, updated_at=rotation.rotated_at,
                 ip=$7::text::inet, user_agent_summary=$8,
                 idle_expires_at=rotation.rotated_at+make_interval(secs=>$9),
                 absolute_expires_at=rotation.rotated_at+make_interval(secs=>$10)
             FROM rotation WHERE s.id_hash=rotation.id_hash
               AND rotation.idle_expires_at>rotation.rotated_at
               AND rotation.absolute_expires_at>rotation.rotated_at",
        )
        .bind(hash(&previous_id))
        .bind(hash(&id))
        .bind(&csrf)
        .bind(account)
        .bind(sudo)
        .bind(generation)
        .bind(session.ip.map(|ip| ip.to_string()))
        .bind(&session.agent)
        .bind(f64::from(
            session
                .config
                .idle_seconds
                .min(session.config.absolute_seconds),
        ))
        .bind(f64::from(session.config.absolute_seconds))
        .bind(sqlx::types::Json(data))
        .execute(&mut *tx)
        .await?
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
        sqlx::query("UPDATE web_sessions SET id_hash=$2, csrf_token=$3, account_id=$4, sudo_until=$5, updated_at=clock_timestamp() WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()")
        .bind(hash(&previous_id)).bind(hash(&id)).bind(&csrf).bind(account).bind(sudo).execute(&mut *tx).await?
    };
    let session_id = if result.rows_affected() == 1 {
        session_id
    } else if matches!(change, PrivilegeChange::ResetAnonymous) {
        // Verification can delete the anonymous row after this request passed
        // CSRF. A surviving stable ID means the row now belongs to another
        // token or has expired, so only a deleted row starts fresh.
        sqlx::query_scalar(
            "INSERT INTO web_sessions
                 (id_hash,csrf_token,ip,user_agent_summary,idle_expires_at,absolute_expires_at)
             SELECT $1,$2,$3::text::inet,$4,now()+make_interval(secs=>$5),now()+make_interval(secs=>$6)
             WHERE NOT EXISTS (SELECT 1 FROM web_sessions WHERE session_id=$7)
             RETURNING session_id",
        )
        .bind(hash(&id))
        .bind(&csrf)
        .bind(session.ip.map(|ip| ip.to_string()))
        .bind(&session.agent)
        .bind(f64::from(session.config.idle_seconds))
        .bind(f64::from(session.config.absolute_seconds))
        .bind(session_id)
        .fetch_one(&mut *tx)
        .await?
    } else {
        return Err(sqlx::Error::RowNotFound);
    };
    Ok((
        tx,
        inner,
        CommittedRotation {
            session_id,
            id,
            csrf,
            account,
        },
    ))
}
fn expire_cookie(inner: &mut Inner) {
    inner.record = None;
    inner.cookie = Some(format!(
        "{COOKIE_NAME}=; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"
    ));
}

fn cookie(id: &str) -> String {
    format!("{COOKIE_NAME}={id}; Secure; HttpOnly; SameSite=Lax; Path=/")
}

/// Monotonic request deadline shared by chrome and bounded session refresh.
#[derive(Clone, Copy, Debug)]
pub struct BrowserMutationDeadline(tokio::time::Instant);

/// Start a browser POST's budget before shared chrome looks up the session.
pub fn with_post_deadline(app: Router, matches_path: fn(&str) -> bool) -> Router {
    app.layer(middleware::from_fn(
        move |mut request: Request, next: Next| async move {
            if request.method() == Method::POST
                && (request
                    .extensions()
                    .get::<MatchedPath>()
                    .is_some_and(|path| matches_path(path.as_str()))
                    || matches_path(request.uri().path()))
            {
                let deadline = *request
                    .extensions_mut()
                    .get_or_insert_with(BrowserMutationDeadline::start);
                request
                    .extensions_mut()
                    .get_or_insert(crate::BoundedBrowserRead(deadline.0));
            }
            next.run(request).await
        },
    ))
}

impl BrowserMutationDeadline {
    pub fn start() -> Self {
        Self(tokio::time::Instant::now() + std::time::Duration::from_secs(3))
    }

    async fn read<T>(
        self,
        read: impl std::future::Future<Output = Result<T, sqlx::Error>>,
    ) -> Result<T, sqlx::Error> {
        self.within(read).await.ok_or(sqlx::Error::PoolTimedOut)?
    }

    pub(crate) async fn within<T>(self, work: impl std::future::Future<Output = T>) -> Option<T> {
        if tokio::time::Instant::now() >= self.0 {
            return None;
        }
        tokio::time::timeout_at(self.0, work).await.ok()
    }

    async fn calibrate(
        self,
        tx: &mut sqlx::PgConnection,
    ) -> Result<SessionMutationDeadline, sqlx::Error> {
        let database_now: OffsetDateTime = self
            .read(sqlx::query_scalar("SELECT clock_timestamp()").fetch_one(tx))
            .await?;
        // Sample the remaining time after the reply. Round-trip latency can only
        // shorten the resulting deadline on PostgreSQL's clock.
        let remaining = self
            .0
            .checked_duration_since(tokio::time::Instant::now())
            .ok_or(sqlx::Error::PoolTimedOut)?;
        Ok(SessionMutationDeadline {
            database: database_now + remaining,
            request: self,
        })
    }
}

/// Same request deadline calibrated once to the database clock at session refresh.
#[derive(Clone, Debug)]
pub struct SessionMutationDeadline {
    database: OffsetDateTime,
    request: BrowserMutationDeadline,
}

impl SessionMutationDeadline {
    /// Bound request body reads without dropping a future that can commit a mutation.
    pub async fn read_request<T>(
        &self,
        read: impl std::future::Future<Output = T>,
    ) -> Result<T, StatusCode> {
        self.request
            .within(read)
            .await
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)
    }

    /// Bound admission work that cannot write, including its pool wait.
    pub async fn read<T>(
        &self,
        read: impl std::future::Future<Output = Result<T, sqlx::Error>>,
    ) -> Result<T, sqlx::Error> {
        self.request.read(read).await
    }

    async fn configure(&self, tx: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
        self.read(async {
            sqlx::query("SELECT set_config('oteryn.mutation_deadline', extract(epoch FROM $1::timestamptz)::text, true)")
                .bind(self.database)
                .execute(&mut *tx)
                .await?;
            oteryn_db::mutation_budget(tx).await?;
            oteryn_db::transaction::arm_timeout(tx, 0).await
        }).await
    }

    /// Acquire a transaction before the request deadline and carry the database budget into it.
    pub async fn begin(
        &self,
        pool: &PgPool,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
        let mut tx = self.read(pool.begin()).await?;
        self.configure(&mut tx).await?;
        Ok(tx)
    }
}

#[derive(Clone, Debug)]
pub struct SessionLayer {
    pub pool: PgPool,
    pub config: SessionConfig,
    pub csrf: crate::csrf::CsrfConfig,
    bounded_refresh: bool,
}
impl SessionLayer {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            config: SessionConfig::from_env(),
            csrf: crate::csrf::CsrfConfig::default(),
            bounded_refresh: false,
        }
    }

    /// Start the mutation budget before refreshing the session for an unsafe method.
    pub fn with_bounded_refresh(mut self) -> Self {
        self.bounded_refresh = true;
        self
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

const RESTART_SESSION_QUERY: &str = "restart_session=1";

fn login_navigation(path: &str) -> bool {
    matches!(
        path,
        "/login" | "/pl/login" | "/en/login" | "/mfa/login" | "/pl/mfa/login" | "/en/mfa/login"
    )
}

fn same_origin_get(request: &Request) -> bool {
    let mut sites = request.headers().get_all("sec-fetch-site").iter();
    request.method() == Method::GET
        && sites.next().is_some_and(|site| site == "same-origin")
        && sites.next().is_none()
}

/// A superseded cookie on a sign-in page keeps the browser's cookie and offers
/// an explicit restart. Only that same-origin GET continues with an empty session.
/// A native sign-in page links back to its own authorization request instead.
fn superseded_login(request: &Request, native_restart: Option<&str>) -> Option<Response> {
    if same_origin_get(request) && request.uri().query() == Some(RESTART_SESSION_QUERY) {
        return None;
    }
    let href = native_restart.map_or_else(|| format!("?{RESTART_SESSION_QUERY}"), str::to_owned);
    let path = request.uri().path();
    let language = crate::surface::path_language(path)
        .unwrap_or_else(|| crate::surface::negotiate(request.headers()));
    let (message, link) = match language {
        crate::Language::En => ("Your session changed.", "Start a new sign-in"),
        crate::Language::Pl => ("Sesja się zmieniła.", "Rozpocznij logowanie od nowa"),
    };
    let lang = language.code();
    let Ok(href) = askama::filters::escape(&href, askama::filters::Html);
    let page = Html(format!(
        "<!doctype html><html lang=\"{lang}\"><head><meta charset=\"utf-8\">\
         <title>{message}</title></head><body><main><h1>{message}</h1>\
         <p><a href=\"{href}\">{link}</a></p></main></body></html>"
    ));
    Some(
        (
            StatusCode::CONFLICT,
            [
                (header::CACHE_CONTROL, "private, no-store"),
                (header::CONTENT_LANGUAGE, lang),
            ],
            page,
        )
            .into_response(),
    )
}

const OAUTH_AUTHORIZE: &str = "/oauth/authorize";

/// The restart link for a stored native authorization request.
fn oauth_restart_link(target: &str) -> Option<String> {
    let query = target.strip_prefix("/oauth/authorize?")?;
    oteryn_identity::login::authorize_return(target)
        .then(|| format!("{OAUTH_AUTHORIZE}?{RESTART_SESSION_QUERY}&{query}"))
}

/// Strip the restart marker from a same-origin authorization GET before the
/// regular OAuth query validation. Returns whether the marker was present.
fn prepare_oauth_restart(request: &mut Request) -> bool {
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
    let Ok(uri) = format!("{OAUTH_AUTHORIZE}?{query}").parse::<axum::http::Uri>() else {
        return false;
    };
    *request.uri_mut() = uri.clone();
    request
        .extensions_mut()
        .insert(axum::extract::OriginalUri(uri));
    true
}

impl BrowserSession {
    /// The authorization request a superseded native sign-in page belongs to.
    /// It is read from the successor of the presented token only, and never
    /// resolves an account, CSRF token or live session for this request.
    async fn superseded_native_restart(
        &self,
        uri: &axum::http::Uri,
    ) -> Result<Option<String>, sqlx::Error> {
        let (Some(presented_hash), Some(attempt)) = (
            &self.presented_hash,
            uri.query()
                .and_then(|query| query.strip_prefix("native_login="))
                .and_then(|id| Uuid::parse_str(id).ok()),
        ) else {
            return Ok(None);
        };
        if !oteryn_gameauth::oauth::Config::from_env().enabled {
            return Ok(None);
        }
        let target: Option<String> = sqlx::query_scalar(
            "SELECT attempt->>'target'
             FROM web_session_cookie_history h
             JOIN web_sessions s ON s.session_id=h.successor_id,
                 jsonb_array_elements(s.data->'native_login_attempts') AS attempt
             WHERE h.id_hash=$1 AND h.expires_at>clock_timestamp() AND attempt->>'id'=$2
               AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()
             LIMIT 1",
        )
        .bind(presented_hash)
        .bind(attempt.to_string())
        .fetch_optional(&self.pool)
        .await?;
        Ok(target.as_deref().and_then(oauth_restart_link))
    }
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
    // Logout and password confirmation are available on the staff host.
    // Use the configured origin matching the request host for those routes.
    if matches!(
        request.uri().path(),
        "/logout"
            | "/en/logout"
            | "/pl/logout"
            | "/account/sudo"
            | "/en/account/sudo"
            | "/pl/account/sudo"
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
        bounded_refresh: layer.bounded_refresh,
    };
    let form_read = matches!(*request.method(), Method::GET | Method::HEAD);
    let oauth_restart = prepare_oauth_restart(&mut request);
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
                        Ok(true) if login_navigation(request.uri().path()) => {
                            let native =
                                match session.superseded_native_restart(request.uri()).await {
                                    Ok(native) => native,
                                    Err(error) => {
                                        return (
                                            failure_status(&error),
                                            [(header::CACHE_CONTROL, "private, no-store")],
                                        )
                                            .into_response();
                                    }
                                };
                            if let Some(conflict) = superseded_login(&request, native.as_deref()) {
                                return conflict;
                            }
                            None
                        }
                        // An explicit same-origin restart of an authorization
                        // request continues with an empty session.
                        Ok(true) if oauth_restart => None,
                        Ok(true) => Some(StatusCode::CONFLICT),
                        Ok(false) => None,
                        Err(error) => Some(failure_status(&error)),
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
            let deadline = request
                .extensions()
                .get::<SessionMutationDeadline>()
                .cloned();
            let verification = crate::csrf::verify(&layer.csrf, &session, &mut request);
            let verified = match deadline {
                Some(deadline) => deadline
                    .read_request(verification)
                    .await
                    .and_then(std::convert::identity),
                None => verification.await,
            };
            if let Err(status) = verified {
                if status == StatusCode::FORBIDDEN
                    && request
                        .extensions()
                        .get::<crate::csrf::LocalizedRefusal>()
                        .is_some()
                {
                    let lang = crate::surface::request_language(&request).code();
                    let fallback = oteryn_ui::Registry::default().chrome(
                        lang,
                        request.uri().path(),
                        oteryn_ui::Account::Anonymous,
                    );
                    let chrome = request
                        .extensions()
                        .get::<oteryn_ui::Chrome>()
                        .unwrap_or(&fallback);
                    return oteryn_ui::error(chrome, status);
                }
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
        Err(error)
            if (layer.bounded_refresh
                || request
                    .extensions()
                    .get::<crate::BoundedBrowserRead>()
                    .is_some())
                && refresh_timed_out(&error) =>
        {
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Err(error) => failure_status(&error).into_response(),
    }
}
/// A request that met a closed database connection may be sent again.
fn failure_status(error: &sqlx::Error) -> StatusCode {
    if oteryn_db::connection_lost(error) {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}
fn refresh_timed_out(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::PoolTimedOut)
        || error
            .as_database_error()
            .and_then(|error| error.code())
            .is_some_and(|code| matches!(code.as_ref(), "55P03" | "57014" | "25P04"))
}

/// Extend the idle lifetime of a presented session.
///
/// With `stamp_only` the statement is its own transaction and its commit does not
/// wait for the disk: a crash can then lose this last-seen stamp and its idle
/// expiry, nothing else. The commit stays durable when the stamp may carry more:
/// the first use of a signed-in session after a rotation ends the recovery of the
/// lost cookie, and a trigger may record referral activity. Every rotation sets
/// `updated_at` past `last_seen_at`; a refresh sets both to the same time.
/// The caller passes `false` when its transaction writes anything besides.
async fn refresh_session<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id_hash: Vec<u8>,
    idle_seconds: i32,
    stamp_only: bool,
) -> Result<Option<(Uuid, String, Option<Uuid>)>, sqlx::Error> {
    let row: Option<(Uuid, String, Option<Uuid>, Option<String>)> = sqlx::query_as(
        "UPDATE web_sessions SET last_seen_at=now(), updated_at=now(),
            idle_expires_at=LEAST(absolute_expires_at,now()+make_interval(secs=>$2))
         WHERE id_hash=$1 AND idle_expires_at>clock_timestamp()
           AND absolute_expires_at>clock_timestamp()
         RETURNING session_id,csrf_token,account_id,
            CASE WHEN $3
                AND (account_id IS NULL
                     OR (old.updated_at<=old.last_seen_at
                         AND current_setting('oteryn.referrals_enabled',true) IS DISTINCT FROM 'true'))
            THEN set_config('synchronous_commit','off',true) END",
    )
    .bind(id_hash)
    .bind(f64::from(idle_seconds))
    .bind(stamp_only)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(session_id, csrf, account, _)| (session_id, csrf, account)))
}

/// Marks rotations in this transaction as granting nothing, so a lost cookie
/// may recover them. Every other rotation is never recoverable.
async fn allow_rotation_recovery(conn: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT set_config('oteryn.rotation_recoverable','on',true)")
        .execute(conn)
        .await?;
    Ok(())
}

/// A browser whose rotated cookie never arrived still presents the previous
/// token. Shortly after a rotation that neither changed the account nor granted
/// new privileges, recover once by reissuing the unused successor under a fresh
/// token. Later reuse of the previous token revokes the successor.
const ROTATION_GRACE_SECONDS: f64 = 60.0;

async fn recover_lost_rotation(
    layer: &SessionLayer,
    presented_hash: &[u8],
    idle_seconds: i32,
    allow_recovery: bool,
) -> Result<Option<(SessionRow, String)>, sqlx::Error> {
    let candidate: Option<(Uuid, bool, bool, Option<Uuid>)> = sqlx::query_as(
        "SELECT h.successor_id,
                h.rotated_at>clock_timestamp()-make_interval(secs=>$2),
                h.recoverable AND h.recovered_at IS NULL,
                s.account_id
         FROM web_session_cookie_history h
         JOIN web_sessions s ON s.session_id=h.successor_id
         WHERE h.id_hash=$1 AND h.rotated_at IS NOT NULL AND h.expires_at>clock_timestamp()
           AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()",
    )
    .bind(presented_hash)
    .bind(ROTATION_GRACE_SECONDS)
    .fetch_optional(&layer.pool)
    .await?;
    let Some((successor, in_window, recoverable, account)) = candidate else {
        return Ok(None);
    };
    if in_window && !(recoverable && allow_recovery) {
        // A concurrent request or a privilege change keeps the conflict response.
        return Ok(None);
    }
    let mut tx = layer.pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    if let Some(account) = account {
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(account)
            .execute(&mut *tx)
            .await?;
    }
    // Lock the successor before its history row, in the order session
    // updates and their triggers take them.
    sqlx::query("SELECT 1 FROM web_sessions WHERE session_id=$1 FOR UPDATE")
        .bind(successor)
        .execute(&mut *tx)
        .await?;
    // Re-evaluate under the row lock: one presentation may recover or revoke.
    let locked: Option<(bool, bool, Vec<u8>)> = sqlx::query_as(
        "SELECT rotated_at>clock_timestamp()-make_interval(secs=>$2),
                recoverable AND recovered_at IS NULL, successor_hash
         FROM web_session_cookie_history
         WHERE id_hash=$1 AND successor_id=$3 AND rotated_at IS NOT NULL
           AND successor_hash IS NOT NULL AND expires_at>clock_timestamp()
         FOR UPDATE",
    )
    .bind(presented_hash)
    .bind(ROTATION_GRACE_SECONDS)
    .bind(successor)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((in_window, recoverable, successor_hash)) = locked else {
        return Ok(None);
    };
    if !in_window {
        sqlx::query("DELETE FROM web_sessions WHERE session_id=$1")
            .bind(successor)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM web_session_cookie_history WHERE id_hash=$1")
            .bind(presented_hash)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(None);
    }
    if !recoverable || !allow_recovery {
        return Ok(None);
    }
    let id = random_token()?;
    let csrf = random_token()?;
    // The successor must still hold the token issued by that rotation, and no
    // request may have presented it since: otherwise the browser has it.
    let recovered: Option<SessionRow> = sqlx::query_as(
        "UPDATE web_sessions s SET id_hash=$3, csrf_token=$4, last_seen_at=now(), updated_at=now(),
             idle_expires_at=LEAST(s.absolute_expires_at,now()+make_interval(secs=>$5))
         FROM web_session_cookie_history h
         WHERE h.id_hash=$1 AND s.session_id=h.successor_id AND s.id_hash=$2
           AND s.last_seen_at<h.rotated_at AND s.account_id IS NOT NULL
           AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()
         RETURNING s.session_id,s.csrf_token,s.account_id",
    )
    .bind(presented_hash)
    .bind(&successor_hash)
    .bind(hash(&id))
    .bind(&csrf)
    .bind(f64::from(idle_seconds))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(recovered) = recovered else {
        return Ok(None);
    };
    sqlx::query(
        "UPDATE web_session_cookie_history SET recovered_at=clock_timestamp() WHERE id_hash=$1",
    )
    .bind(presented_hash)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((recovered, id)))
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
        let (row, deadline) = if refresh && layer.bounded_refresh && !request.method().is_safe() {
            let request_deadline = request
                .extensions()
                .get::<BrowserMutationDeadline>()
                .copied()
                .unwrap_or_else(BrowserMutationDeadline::start);
            let mut tx = request_deadline.read(layer.pool.begin()).await?;
            let deadline = request_deadline.calibrate(&mut tx).await?;
            deadline.configure(&mut tx).await?;
            // Evaluate expiry in the refresh statement after the row lock is acquired.
            sqlx::query("SELECT id_hash FROM web_sessions WHERE id_hash=$1 FOR UPDATE")
                .bind(&id_hash)
                .execute(&mut *tx)
                .await?;
            oteryn_db::mutation_budget(&mut tx).await?;
            let row = refresh_session(&mut *tx, id_hash.clone(), layer.config.idle_seconds, false)
                .await?;
            oteryn_db::mutation_budget(&mut tx).await?;
            if !oteryn_db::transaction::arm_commit(&mut tx, None).await? {
                return Err(sqlx::Error::PoolTimedOut);
            }
            tx.commit().await?;
            (row, Some(deadline))
        } else if refresh {
            let idle_seconds = layer.config.idle_seconds;
            let row =
                if let Some(deadline) = request.extensions().get::<crate::BoundedBrowserRead>() {
                    crate::bounded_browser_query(&layer.pool, *deadline, async |connection| {
                        refresh_session(connection, id_hash.clone(), idle_seconds, true).await
                    })
                    .await?
                } else {
                    refresh_session(&layer.pool, id_hash.clone(), idle_seconds, true).await?
                };
            (row, None)
        } else {
            let bounded = request
                .extensions()
                .get::<crate::BoundedBrowserRead>()
                .copied();
            (
                sqlx::query_as(
                    "SELECT session_id,csrf_token,account_id FROM web_sessions
                 WHERE id_hash=$1 AND idle_expires_at>clock_timestamp()
                 AND absolute_expires_at>clock_timestamp()",
                )
                .bind(&id_hash)
                .fetch_for_browser(layer, bounded)
                .await?,
                None,
            )
        };
        let mut row = row;
        // Recover only on safe methods: a refused unsafe request would consume
        // recovery without delivering the replacement cookie. A late reuse by
        // any method still revokes the successor.
        let safe = matches!(*request.method(), Method::GET | Method::HEAD);
        if row.is_none()
            && refresh
            && let Some((recovered, id)) =
                recover_lost_rotation(layer, &id_hash, layer.config.idle_seconds, safe).await?
        {
            let mut inner = session.inner.lock().await;
            inner.cookie = Some(cookie(&id));
            inner.record = Some(Record {
                session_id: recovered.0,
                id,
                csrf: recovered.1,
                account_id: recovered.2,
            });
        }
        session.presented_hash = Some(id_hash);
        if let Some((session_id, csrf, account_id)) = row.take() {
            session.inner.lock().await.record = Some(Record {
                session_id,
                id: id.into(),
                csrf,
                account_id,
            });
        }
        if let Some(deadline) = deadline {
            request.extensions_mut().insert(deadline);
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

pub(crate) fn cookie_id(headers: &HeaderMap) -> Result<Option<&str>, sqlx::Error> {
    let mut identifiers = cookies(headers)
        .filter(|(name, _)| *name == COOKIE_NAME)
        .map(|(_, value)| value);
    let id = identifiers.next();
    if id.is_some_and(|id| !valid_id(id)) || identifiers.next().is_some() {
        return Err(sqlx::Error::Protocol("invalid session cookie".into()));
    }
    Ok(id)
}

/// Load an existing signed-in session for a preflight check without extending
/// its expiry or setting a cookie. The normal request guard still runs later.
pub async fn signed_in_session(
    layer: &SessionLayer,
    connection: &mut sqlx::PgConnection,
    headers: &axum::http::HeaderMap,
) -> Result<Option<BrowserSession>, sqlx::Error> {
    let Some(id) = cookie_id(headers)? else {
        return Ok(None);
    };
    let row: Option<(Uuid, String, Uuid)> = sqlx::query_as(
        "SELECT s.session_id, s.csrf_token, s.account_id FROM web_sessions s
         JOIN accounts a ON a.id=s.account_id AND a.native_security_generation=s.authorization_generation
         WHERE s.id_hash=$1 AND s.idle_expires_at>clock_timestamp()
         AND s.absolute_expires_at>clock_timestamp()",
    )
    .bind(hash(id))
    .fetch_optional(connection)
    .await?;
    let Some((session_id, csrf, account_id)) = row else {
        return Ok(None);
    };
    let session = BrowserSession::new(layer.pool.clone(), layer.config, None, "");
    session.inner.lock().await.record = Some(Record {
        session_id,
        csrf,
        id: id.into(),
        account_id: Some(account_id),
    });
    Ok(Some(session))
}

/// Existing authenticated session data for a read-only page.
#[derive(Clone)]
pub struct SignedInSession {
    pub account_id: Uuid,
    pub csrf: String,
    passkeys_eligible: bool,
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
    let row: Option<(Uuid, String, String, bool, bool)> = sqlx::query_as(
        "SELECT ws.account_id, ws.csrf_token, COALESCE(a.status, ''), a.email_verified_at IS NOT NULL,
                COALESCE(a.login_mfa_required, true)
         FROM web_sessions ws LEFT JOIN accounts a ON a.id=ws.account_id
         WHERE ws.id_hash=$1 AND ws.account_id IS NOT NULL AND ws.idle_expires_at>clock_timestamp()
           AND ws.absolute_expires_at>clock_timestamp()",
    )
    .bind(hash(id))
    .fetch_optional(&layer.pool)
    .await?;
    Ok(row.map(
        |(account_id, csrf, status, verified, mfa_required)| SignedInSession {
            account_id,
            csrf,
            passkeys_eligible: oteryn_identity::passkeys::account_eligible(
                &status,
                verified,
                mfa_required,
            ),
        },
    ))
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
        Err(error) => failure_status(&error).into_response(),
    }
}

/// Read presentation state without refreshing expiry, creating a session or setting cookies.
pub(crate) async fn chrome_account(
    layer: &SessionLayer,
    request: &mut Request,
) -> (oteryn_ui::Account, Option<Uuid>) {
    let Ok(Some(session)) = read_signed_in(layer, request).await else {
        return (oteryn_ui::Account::Anonymous, None);
    };
    (
        oteryn_ui::Account::SignedIn {
            csrf: session.csrf,
            passkeys_eligible: session.passkeys_eligible,
        },
        Some(session.account_id),
    )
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
            let mut tx = self.pool.begin().await?;
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
            let deleted = sqlx::query(
                "DELETE FROM web_sessions WHERE id_hash IN (
                     SELECT id_hash FROM web_sessions
                     WHERE idle_expires_at<=$1 OR absolute_expires_at<=$1
                     LIMIT 1000 FOR UPDATE SKIP LOCKED
                 )",
            )
            .bind(cutoff)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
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

/// Load presentation state for an admitted landing request in one bounded query.
pub(crate) async fn bounded_chrome_account(
    layer: &SessionLayer,
    request: &mut Request,
    deadline: crate::BoundedBrowserRead,
) -> Result<(oteryn_ui::Account, Option<Uuid>), sqlx::Error> {
    let config = request
        .extensions()
        .get::<SessionConfig>()
        .copied()
        .unwrap_or(layer.config);
    let Ok(Some(id)) = cookie_id(request.headers()) else {
        return Ok((oteryn_ui::Account::Anonymous, None));
    };
    if config.validate().is_err() {
        return Ok((oteryn_ui::Account::Anonymous, None));
    }
    let deadline = request
        .extensions()
        .get::<BrowserMutationDeadline>()
        .map_or_else(
            || {
                deadline
                    .0
                    .min(tokio::time::Instant::now() + std::time::Duration::from_secs(1))
            },
            |mutation| mutation.0,
        );
    let row = crate::browser_query_until(&layer.pool, deadline, async |connection| {
        sqlx::query_as::<_, (Uuid, String, Option<String>, bool, bool)>(
            "SELECT s.account_id, s.csrf_token, a.status, a.email_verified_at IS NOT NULL,
                    COALESCE(a.login_mfa_required, true)
             FROM web_sessions s LEFT JOIN accounts a ON a.id=s.account_id
             WHERE s.id_hash=$1 AND s.account_id IS NOT NULL
               AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()",
        )
        .bind(hash(id))
        .fetch_optional(connection)
        .await
    })
    .await?;
    Ok(match row {
        Some((account, csrf, status, verified, mfa_required)) => (
            oteryn_ui::Account::SignedIn {
                csrf,
                passkeys_eligible: status.is_some_and(|status| {
                    oteryn_identity::passkeys::account_eligible(&status, verified, mfa_required)
                }),
            },
            Some(account),
        ),
        None => (oteryn_ui::Account::Anonymous, None),
    })
}

type SessionRow = (Uuid, String, Option<Uuid>);

trait FetchSession {
    async fn fetch_for_browser(
        self,
        layer: &SessionLayer,
        deadline: Option<crate::BoundedBrowserRead>,
    ) -> Result<Option<SessionRow>, sqlx::Error>;
}

impl FetchSession
    for sqlx::query::QueryAs<'_, sqlx::Postgres, SessionRow, sqlx::postgres::PgArguments>
{
    async fn fetch_for_browser(
        self,
        layer: &SessionLayer,
        deadline: Option<crate::BoundedBrowserRead>,
    ) -> Result<Option<SessionRow>, sqlx::Error> {
        if let Some(deadline) = deadline {
            crate::bounded_browser_query(&layer.pool, deadline, async |connection| {
                self.fetch_optional(connection).await
            })
            .await
        } else {
            self.fetch_optional(&layer.pool).await
        }
    }
}
